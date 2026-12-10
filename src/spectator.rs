//! "Over-the-Shoulder" Live Coding Spectator & Mid-Run Course-Correction Nudge.
//!
//! Streams live dirty/untracked/committed file diffs directly from isolated git worktrees
//! while coding workers are editing files, falls back gracefully to `WorkerRun` metadata
//! after worktree cleanup, and injects Founder mid-run guidance without dirtying the git tree.

use crate::company::CompanySupervisor;
use crate::lastdb::{LastDbError, StoredRecord};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_WORKER_RUN, SCHEMA_WORK_ITEM};
use crate::time_util::{now_rfc3339, parse_rfc3339_secs};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};
use tokio::process::Command;

const NUDGE_OWNER_ID: &str = "SPECTATOR_NUDGE";
const NUDGE_MARKER_PREFIX: &str = "[FOUNDER LIVE COURSE-CORRECTION NUDGE]: ";
const DONE_SESSION_SCAN_LIMIT: usize = 12;
const MAX_SPECTATOR_SESSIONS: usize = 16;
const GIT_TIMEOUT_MS: u64 = 2_500;
const MAX_TOTAL_DIFF_CHARS: usize = 24_000;
const UNTRACKED_PREVIEW_MAX_BYTES: u64 = 8 * 1024;
const UNTRACKED_LINECOUNT_MAX_BYTES: u64 = 64 * 1024;
const UNTRACKED_PREVIEW_LINES: usize = 40;
const MAX_UNTRACKED_READS: usize = 24;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpectatorNudgeReq {
    pub guidance: String,
    #[serde(default)]
    pub restart_now: bool,
}

#[derive(Debug, Clone)]
struct LiveFileEntry {
    path: String,
    status: &'static str,
    added: usize,
    deleted: usize,
    raw_hunk: String,
}

#[derive(Debug, Clone)]
struct DiscoveredWorktreeDir {
    name: String,
    path: PathBuf,
    has_git: bool,
    modified: SystemTime,
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn bad_request_err(message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 400,
        code: "invalid_request".to_string(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn not_found_err(item_id: &str) -> LastDbError {
    LastDbError {
        status: 404,
        code: "not_found".to_string(),
        message: format!("work item {} not found", item_id),
        index: None,
        reason: None,
    }
}

fn parse_any_ts_secs(raw: &str) -> Option<u64> {
    let t = raw.trim();
    if let Some(secs) = parse_rfc3339_secs(t) {
        return Some(secs);
    }
    if t.len() > 20 && t.ends_with('Z') && t.as_bytes().get(19) == Some(&b'.') {
        let fixed = format!("{}Z", &t[..19]);
        return parse_rfc3339_secs(&fixed);
    }
    None
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", prefix)
    } else {
        prefix
    }
}

fn is_safe_item_token(item_id: &str) -> bool {
    let t = item_id.trim();
    !t.is_empty() && !t.contains('/') && !t.contains('\\') && !t.contains("..")
}

fn is_safe_relative_path(rel: &str) -> bool {
    if rel.is_empty() {
        return false;
    }
    !Path::new(rel).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

fn candidate_worktree_roots() -> Vec<PathBuf> {
    let primary = crate::config_env::worktree_root();
    let secondary = PathBuf::from(format!(
        "{}/.fkanban/worktrees",
        crate::config_env::home_dir()
    ));
    if primary == secondary {
        vec![primary]
    } else {
        vec![primary, secondary]
    }
}

async fn scan_worktree_roots() -> Vec<DiscoveredWorktreeDir> {
    let mut out = Vec::new();
    for root in candidate_worktree_roots() {
        let Ok(mut rd) = tokio::fs::read_dir(&root).await else {
            continue;
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let path = entry.path();
            if crate::config_env::install_tree_containing(&path).is_some() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let has_git = tokio::fs::metadata(path.join(".git")).await.is_ok();
            let modified = entry
                .metadata()
                .await
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            out.push(DiscoveredWorktreeDir {
                name,
                path,
                has_git,
                modified,
            });
        }
    }
    out
}

async fn resolve_worktree_from_cache(
    item_id: &str,
    recorded_wt: &str,
    discovered: &[DiscoveredWorktreeDir],
) -> (String, Option<PathBuf>) {
    let rec = recorded_wt.trim();
    if !rec.is_empty() {
        let p = PathBuf::from(rec);
        if crate::config_env::install_tree_containing(&p).is_none()
            && tokio::fs::metadata(&p).await.is_ok_and(|m| m.is_dir())
        {
            return (rec.to_string(), Some(p));
        }
    }

    if is_safe_item_token(item_id) {
        let needle = item_id.trim();
        let best = discovered
            .iter()
            .filter(|d| d.name.contains(needle))
            .max_by(|a, b| a.has_git.cmp(&b.has_git).then(a.modified.cmp(&b.modified)));
        if let Some(found) = best {
            return (
                found.path.to_string_lossy().into_owned(),
                Some(found.path.clone()),
            );
        }
    }

    (rec.to_string(), None)
}

async fn resolve_worktree_single(item_id: &str, recorded_wt: &str) -> (String, Option<PathBuf>) {
    let rec = recorded_wt.trim();
    if !rec.is_empty() {
        let p = PathBuf::from(rec);
        if crate::config_env::install_tree_containing(&p).is_none()
            && tokio::fs::metadata(&p).await.is_ok_and(|m| m.is_dir())
        {
            return (rec.to_string(), Some(p));
        }
    }
    let discovered = scan_worktree_roots().await;
    resolve_worktree_from_cache(item_id, recorded_wt, &discovered).await
}

/// Runs a read-only `/usr/bin/git` command inside `wt` with `--no-optional-locks`
/// (so spectator polling never contends with a live coding worker's `.git/index.lock`),
/// a strict 2500ms timeout, and `kill_on_drop(true)`.
async fn run_git_bounded(wt: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("/usr/bin/git");
    cmd.arg("--no-optional-locks")
        .arg("-C")
        .arg(wt)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_millis(GIT_TIMEOUT_MS), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        }
        _ => None,
    }
}

fn clean_git_path(raw: &str) -> String {
    let trimmed = raw.trim_end_matches('\r').trim();
    let target = match trimmed.split_once(" -> ") {
        Some((_, dst)) => dst.trim(),
        None => trimmed,
    };
    target
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(target)
        .to_string()
}

fn parse_porcelain_status(status_out: &str) -> BTreeMap<String, &'static str> {
    let mut map = BTreeMap::new();
    for raw_line in status_out.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let status = match (x, y) {
            ('?', '?') => "untracked",
            ('!', '!') => continue,
            ('D', _) | (_, 'D') => "deleted",
            ('A', _) | (_, 'A') => "added",
            _ => "modified",
        };
        let path = clean_git_path(line.get(3..).unwrap_or(""));
        if !path.is_empty() {
            map.insert(path, status);
        }
    }
    map
}

fn parse_name_status(name_status_out: &str) -> BTreeMap<String, &'static str> {
    let mut map = BTreeMap::new();
    for raw_line in name_status_out.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(2, '\t');
        let code = parts.next().unwrap_or("").trim();
        let path = clean_git_path(parts.next().unwrap_or(""));
        if path.is_empty() {
            continue;
        }
        let status = match code.chars().next().unwrap_or('M') {
            'A' => "added",
            'D' => "deleted",
            _ => "modified",
        };
        map.insert(path, status);
    }
    map
}

fn parse_numstat(numstat_out: &str) -> BTreeMap<String, (usize, usize)> {
    let mut map = BTreeMap::new();
    for raw_line in numstat_out.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let Some(add_s) = parts.next() else { continue };
        let Some(del_s) = parts.next() else { continue };
        let Some(raw_p) = parts.next() else { continue };
        let added = add_s.trim().parse::<usize>().unwrap_or(0);
        let deleted = del_s.trim().parse::<usize>().unwrap_or(0);
        let path = clean_git_path(raw_p);
        if !path.is_empty() {
            map.insert(path, (added, deleted));
        }
    }
    map
}

fn extract_diff_section_path(section: &str) -> Option<String> {
    let mut minus_path: Option<String> = None;
    let mut header_fallback: Option<String> = None;

    for raw_line in section.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.starts_with("@@ ") || line == "@@" {
            break;
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some((_, b_part)) = rest.rsplit_once(" b/") {
                let p = clean_git_path(b_part);
                if !p.is_empty() {
                    header_fallback = Some(p);
                }
            }
        } else if let Some(b_path) = line.strip_prefix("+++ b/") {
            let p = clean_git_path(b_path);
            if !p.is_empty() {
                return Some(p);
            }
        } else if let Some(a_path) = line.strip_prefix("--- a/") {
            let p = clean_git_path(a_path);
            if !p.is_empty() {
                minus_path = Some(p);
            }
        }
    }
    minus_path.or(header_fallback)
}

fn split_unified_diff_by_file(diff_out: &str) -> HashMap<String, String> {
    let mut hunks = HashMap::new();
    let mut current = String::new();

    for raw_line in diff_out.lines() {
        if raw_line.starts_with("diff --git ") && !current.is_empty() {
            if let Some(path) = extract_diff_section_path(&current) {
                hunks.insert(path, std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(raw_line.trim_end_matches('\r'));
    }

    if !current.is_empty() {
        if let Some(path) = extract_diff_section_path(&current) {
            hunks.insert(path, current);
        }
    }

    hunks
}

fn extract_number_before_keyword(line: &str, keyword: &str) -> Option<usize> {
    let idx = line.find(keyword)?;
    line[..idx]
        .split_whitespace()
        .next_back()?
        .trim_matches(',')
        .parse::<usize>()
        .ok()
}

/// Parses `WorkerRun.diff_stat` (`git diff --stat`) when a worktree has already been cleaned up
/// so Spectator continues to render changed file counts, insertions/deletions, and file rows.
fn parse_diff_stat_fallback(diff_stat: &str) -> (Vec<Value>, usize, usize, usize) {
    let trimmed = diff_stat.trim();
    if trimmed.is_empty() {
        return (Vec::new(), 0, 0, 0);
    }

    let mut summary_files = 0usize;
    let mut summary_add = 0usize;
    let mut summary_del = 0usize;
    let mut has_summary_line = false;
    let mut rows: Vec<(String, usize, usize, String)> = Vec::new();

    for raw_line in trimmed.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if (line.contains("file changed") || line.contains("files changed"))
            && !line.contains(" | ")
        {
            has_summary_line = true;
            summary_files = extract_number_before_keyword(line, " file").unwrap_or(0);
            summary_add = extract_number_before_keyword(line, " insertion").unwrap_or(0);
            summary_del = extract_number_before_keyword(line, " deletion").unwrap_or(0);
            continue;
        }
        if let Some((left, right)) = line.split_once(" | ") {
            let path = left.trim().to_string();
            if path.is_empty() {
                continue;
            }
            let r_trim = right.trim();
            let count_tok = r_trim.split_whitespace().next().unwrap_or("0");
            let total_changes = count_tok.parse::<usize>().unwrap_or(0);
            let pluses = r_trim.chars().filter(|c| *c == '+').count();
            let minuses = r_trim.chars().filter(|c| *c == '-').count();
            let glyphs = pluses + minuses;
            let (est_add, est_del) = if glyphs > 0 && total_changes > 0 {
                let add = (total_changes * pluses + glyphs / 2) / glyphs;
                (add, total_changes.saturating_sub(add))
            } else {
                (total_changes, 0)
            };
            let hunk = format!(
                "@@ committed diff stat (isolated worktree cleaned up) @@\n {}",
                line
            );
            rows.push((path, est_add, est_del, hunk));
        }
    }

    let sum_est_add: usize = rows.iter().map(|r| r.1).sum();
    let sum_est_del: usize = rows.iter().map(|r| r.2).sum();
    let total_add = if has_summary_line {
        summary_add
    } else {
        sum_est_add
    };
    let total_del = if has_summary_line {
        summary_del
    } else {
        sum_est_del
    };
    let file_count = if !rows.is_empty() {
        rows.len()
    } else {
        summary_files
    };

    let files: Vec<Value> = rows
        .into_iter()
        .map(|(path, added, deleted, diff_hunk)| {
            json!({
                "path": path,
                "status": "modified",
                "added": added,
                "deleted": deleted,
                "diff_hunk": diff_hunk,
            })
        })
        .collect();

    (files, file_count, total_add, total_del)
}

async fn committed_branch_numstat(
    wt: &Path,
    branch_hint: &str,
) -> BTreeMap<String, (usize, usize)> {
    if let Some(out) = run_git_bounded(
        wt,
        &["diff", "--numstat", "--no-renames", "origin/main...HEAD"],
    )
    .await
    {
        let parsed = parse_numstat(&out);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if !matches!(branch_hint, "" | "main" | "master" | "HEAD") {
        if let Some(out) =
            run_git_bounded(wt, &["diff", "--numstat", "--no-renames", "HEAD~1..HEAD"]).await
        {
            return parse_numstat(&out);
        }
    }
    BTreeMap::new()
}

/// Fast live worktree stats (`changed_file_count`, `added_lines`, `deleted_lines`, `branch_name`)
/// for `list_spectator_sessions`.
async fn compute_live_worktree_counts(
    wt: &Path,
    recorded_branch: &str,
    fallback_diff_stat: &str,
) -> (usize, usize, usize, String) {
    let need_branch = recorded_branch.trim().is_empty();
    let (status_opt, numstat_opt, branch_opt) = tokio::join!(
        run_git_bounded(wt, &["status", "--porcelain", "-uall"]),
        run_git_bounded(wt, &["diff", "--numstat", "--no-renames", "HEAD"]),
        async {
            if need_branch {
                run_git_bounded(wt, &["rev-parse", "--abbrev-ref", "HEAD"]).await
            } else {
                None
            }
        }
    );

    let branch_name = if !recorded_branch.trim().is_empty() {
        recorded_branch.trim().to_string()
    } else {
        branch_opt.as_deref().unwrap_or("").trim().to_string()
    };

    let status_map = status_opt
        .as_deref()
        .map(parse_porcelain_status)
        .unwrap_or_default();
    let numstat_map = numstat_opt
        .as_deref()
        .map(parse_numstat)
        .unwrap_or_default();

    if status_map.is_empty() && numstat_map.is_empty() {
        let committed = committed_branch_numstat(wt, &branch_name).await;
        if !committed.is_empty() {
            let total_add: usize = committed.values().map(|(a, _)| *a).sum();
            let total_del: usize = committed.values().map(|(_, d)| *d).sum();
            return (committed.len(), total_add, total_del, branch_name);
        }
        let (_, fb_count, fb_add, fb_del) = parse_diff_stat_fallback(fallback_diff_stat);
        return (fb_count, fb_add, fb_del, branch_name);
    }

    let mut all_paths: HashSet<String> = status_map.keys().cloned().collect();
    all_paths.extend(numstat_map.keys().cloned());

    let mut total_add: usize = numstat_map.values().map(|(a, _)| *a).sum();
    let total_del: usize = numstat_map.values().map(|(_, d)| *d).sum();

    let mut untracked_reads = 0usize;
    for (path, st) in &status_map {
        if *st != "untracked" || numstat_map.contains_key(path) {
            continue;
        }
        if untracked_reads >= MAX_UNTRACKED_READS || !is_safe_relative_path(path) {
            continue;
        }
        let full = wt.join(path);
        let Ok(meta) = tokio::fs::symlink_metadata(&full).await else {
            continue;
        };
        if !meta.is_file() || meta.len() > UNTRACKED_LINECOUNT_MAX_BYTES {
            continue;
        }
        untracked_reads += 1;
        if let Ok(bytes) = tokio::fs::read(&full).await {
            if !bytes.contains(&0) {
                total_add += String::from_utf8_lossy(&bytes).lines().count();
            }
        }
    }

    (all_paths.len(), total_add, total_del, branch_name)
}

async fn build_untracked_file_preview(wt: &Path, rel_path: &str) -> (usize, String) {
    if !is_safe_relative_path(rel_path) {
        return (0, String::new());
    }
    let full = wt.join(rel_path);
    let Ok(meta) = tokio::fs::symlink_metadata(&full).await else {
        return (0, String::new());
    };
    if !meta.is_file() {
        return (0, String::new());
    }
    let byte_len = meta.len();
    if byte_len < UNTRACKED_PREVIEW_MAX_BYTES {
        let Ok(bytes) = tokio::fs::read(&full).await else {
            return (0, String::new());
        };
        if bytes.contains(&0) {
            return (
                0,
                format!(
                    "--- /dev/null\n+++ b/{} (new untracked binary file · {} bytes)",
                    rel_path, byte_len
                ),
            );
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let line_count = lines.len();
        let shown = line_count.min(UNTRACKED_PREVIEW_LINES);
        let mut preview = format!(
            "--- /dev/null\n+++ b/{} (new untracked file · {} bytes · {} lines)\n@@ -0,0 +1,{} @@",
            rel_path, byte_len, line_count, shown
        );
        for line in lines.iter().take(UNTRACKED_PREVIEW_LINES) {
            preview.push('\n');
            preview.push('+');
            preview.push_str(line);
        }
        if line_count > UNTRACKED_PREVIEW_LINES {
            preview.push_str(&format!(
                "\n... (+{} more lines in {})",
                line_count - UNTRACKED_PREVIEW_LINES,
                rel_path
            ));
        }
        return (line_count, preview);
    }

    let mut line_count = 0usize;
    if byte_len <= UNTRACKED_LINECOUNT_MAX_BYTES {
        if let Ok(bytes) = tokio::fs::read(&full).await {
            if !bytes.contains(&0) {
                line_count = String::from_utf8_lossy(&bytes).lines().count();
            }
        }
    }
    let header = format!(
        "--- /dev/null\n+++ b/{} (new untracked file · {} bytes; preview omitted above 8 KiB)",
        rel_path, byte_len
    );
    (line_count, header)
}

fn truncate_hunk_cleanly(hunk: &str, char_budget: usize) -> String {
    if hunk.is_empty() || char_budget == 0 {
        return String::new();
    }
    let total_chars = hunk.chars().count();
    if total_chars <= char_budget {
        return hunk.to_string();
    }
    const SUFFIX: &str = "\n... [diff truncated]";
    let suffix_chars = SUFFIX.chars().count();
    if char_budget <= suffix_chars + 16 {
        return hunk.chars().take(char_budget).collect();
    }
    let target = char_budget - suffix_chars;
    let mut out = String::new();
    let mut used = 0usize;
    for (idx, line) in hunk.lines().enumerate() {
        let sep = usize::from(idx > 0);
        let line_chars = line.chars().count();
        if used + sep + line_chars > target {
            if used == 0 {
                let partial: String = line.chars().take(target).collect();
                out.push_str(&partial);
            }
            break;
        }
        if sep > 0 {
            out.push('\n');
        }
        out.push_str(line);
        used += sep + line_chars;
    }
    out.push_str(SUFFIX);
    out
}

fn finalize_capped_file_list(entries: Vec<LiveFileEntry>) -> (Vec<Value>, usize, usize) {
    if entries.is_empty() {
        return (Vec::new(), 0, 0);
    }
    let total_add: usize = entries.iter().map(|e| e.added).sum();
    let total_del: usize = entries.iter().map(|e| e.deleted).sum();
    let total_raw_chars: usize = entries.iter().map(|e| e.raw_hunk.chars().count()).sum();
    let non_empty_count = entries.iter().filter(|e| !e.raw_hunk.is_empty()).count();
    let fair_per_file = if total_raw_chars <= MAX_TOTAL_DIFF_CHARS {
        MAX_TOTAL_DIFF_CHARS
    } else {
        (MAX_TOTAL_DIFF_CHARS / non_empty_count.max(1)).max(900)
    };

    let mut remaining = MAX_TOTAL_DIFF_CHARS;
    let mut files = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let left_after = entries.len().saturating_sub(idx + 1);
        let reserve = (left_after * 160).min(remaining / 2);
        let budget = if total_raw_chars <= MAX_TOTAL_DIFF_CHARS {
            remaining
        } else {
            remaining
                .saturating_sub(reserve)
                .min(fair_per_file.max(600))
        };
        let diff_hunk = truncate_hunk_cleanly(&entry.raw_hunk, budget);
        let consumed = diff_hunk.chars().count();
        remaining = remaining.saturating_sub(consumed);
        files.push(json!({
            "path": entry.path,
            "status": entry.status,
            "added": entry.added,
            "deleted": entry.deleted,
            "diff_hunk": diff_hunk,
        }));
    }

    (files, total_add, total_del)
}

async fn inspect_live_worktree_files(
    wt: &Path,
    recorded_branch: &str,
) -> (Vec<Value>, usize, usize, String) {
    let need_branch = recorded_branch.trim().is_empty();
    let (status_opt, numstat_opt, diff_opt, branch_opt) = tokio::join!(
        run_git_bounded(wt, &["status", "--porcelain", "-uall"]),
        run_git_bounded(wt, &["diff", "--numstat", "--no-renames", "HEAD"]),
        run_git_bounded(wt, &["diff", "--no-color", "--no-renames", "-U3", "HEAD"]),
        async {
            if need_branch {
                run_git_bounded(wt, &["rev-parse", "--abbrev-ref", "HEAD"]).await
            } else {
                None
            }
        }
    );

    let branch_name = if !recorded_branch.trim().is_empty() {
        recorded_branch.trim().to_string()
    } else {
        branch_opt.as_deref().unwrap_or("").trim().to_string()
    };

    let mut status_map = status_opt
        .as_deref()
        .map(parse_porcelain_status)
        .unwrap_or_default();
    let mut numstat_map = numstat_opt
        .as_deref()
        .map(parse_numstat)
        .unwrap_or_default();
    let mut diff_hunks = diff_opt
        .as_deref()
        .map(split_unified_diff_by_file)
        .unwrap_or_default();

    // If working tree is clean against HEAD (worker already committed on the branch),
    // inspect committed branch diff against `origin/main` so live view stays populated.
    if status_map.is_empty() && numstat_map.is_empty() && diff_hunks.is_empty() {
        let range_spec = "origin/main...HEAD";
        let args_ns = ["diff", "--name-status", "--no-renames", range_spec];
        let args_num = ["diff", "--numstat", "--no-renames", range_spec];
        let args_diff = ["diff", "--no-color", "--no-renames", "-U3", range_spec];
        let (ns_opt, num_opt, d_opt) = tokio::join!(
            run_git_bounded(wt, &args_ns),
            run_git_bounded(wt, &args_num),
            run_git_bounded(wt, &args_diff),
        );
        status_map = ns_opt.as_deref().map(parse_name_status).unwrap_or_default();
        numstat_map = num_opt.as_deref().map(parse_numstat).unwrap_or_default();
        diff_hunks = d_opt
            .as_deref()
            .map(split_unified_diff_by_file)
            .unwrap_or_default();

        if status_map.is_empty()
            && numstat_map.is_empty()
            && !matches!(branch_name.as_str(), "" | "main" | "master" | "HEAD")
        {
            let fallback_spec = "HEAD~1..HEAD";
            let fb_ns = ["diff", "--name-status", "--no-renames", fallback_spec];
            let fb_num = ["diff", "--numstat", "--no-renames", fallback_spec];
            let fb_diff = ["diff", "--no-color", "--no-renames", "-U3", fallback_spec];
            let (ns2, num2, d2) = tokio::join!(
                run_git_bounded(wt, &fb_ns),
                run_git_bounded(wt, &fb_num),
                run_git_bounded(wt, &fb_diff),
            );
            status_map = ns2.as_deref().map(parse_name_status).unwrap_or_default();
            numstat_map = num2.as_deref().map(parse_numstat).unwrap_or_default();
            diff_hunks = d2
                .as_deref()
                .map(split_unified_diff_by_file)
                .unwrap_or_default();
        }
    }

    let mut ordered_paths: BTreeMap<String, &'static str> = BTreeMap::new();
    for (p, st) in &status_map {
        ordered_paths.insert(p.clone(), *st);
    }
    for p in numstat_map.keys() {
        ordered_paths.entry(p.clone()).or_insert("modified");
    }
    for p in diff_hunks.keys() {
        ordered_paths.entry(p.clone()).or_insert("modified");
    }

    let mut entries = Vec::with_capacity(ordered_paths.len());
    let mut untracked_reads = 0usize;
    for (path, status) in ordered_paths {
        let (mut added, deleted) = numstat_map.get(&path).copied().unwrap_or((0, 0));
        let raw_hunk = if let Some(h) = diff_hunks.remove(&path) {
            h
        } else if status == "untracked" && untracked_reads < MAX_UNTRACKED_READS {
            untracked_reads += 1;
            let (lines, preview) = build_untracked_file_preview(wt, &path).await;
            if added == 0 {
                added = lines;
            }
            preview
        } else {
            String::new()
        };
        entries.push(LiveFileEntry {
            path,
            status,
            added,
            deleted,
            raw_hunk,
        });
    }

    let (files, total_add, total_del) = finalize_capped_file_list(entries);
    (files, total_add, total_del, branch_name)
}

fn extract_active_nudge(doc: Option<&StoredRecord>) -> (Option<String>, Option<String>) {
    let Some(rec) = doc else {
        return (None, None);
    };
    let body = str_field(&rec.record, "body_markdown").trim();
    if body.is_empty() {
        return (None, None);
    }
    let updated_at = str_field(&rec.record, "updated_at").trim();
    (
        Some(body.to_string()),
        if updated_at.is_empty() {
            None
        } else {
            Some(updated_at.to_string())
        },
    )
}

fn append_nudge_once(existing_text: &str, guidance: &str) -> String {
    let note = format!("{}{}", NUDGE_MARKER_PREFIX, guidance);
    let trimmed = existing_text.trim_end();
    if trimmed.ends_with(&note) {
        return trimmed.to_string();
    }
    if trimmed.is_empty() {
        note
    } else {
        format!("{}\n\n{}", trimmed, note)
    }
}

async fn write_gitdir_nudge_note(wt: &Path, item_id: &str, guidance: &str, now: &str) {
    if crate::config_env::install_tree_containing(wt).is_some() {
        return;
    }
    let Some(git_dir_out) = run_git_bounded(wt, &["rev-parse", "--git-dir"]).await else {
        return;
    };
    let raw = git_dir_out.trim();
    if raw.is_empty() {
        return;
    }
    let candidate = PathBuf::from(raw);
    let resolved = if candidate.is_absolute() {
        candidate
    } else {
        wt.join(candidate)
    };
    if crate::config_env::install_tree_containing(&resolved).is_some() {
        return;
    }
    if !tokio::fs::metadata(&resolved)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        return;
    }
    let note_path = resolved.join("lastcorp-founder-nudge.md");
    let content = format!(
        "# Founder Live Worktree Course-Correction\n\n- Work Item: `{}`\n- Recorded At: `{}`\n\n## Guidance\n{}\n",
        item_id, now, guidance
    );
    let _ = tokio::fs::write(note_path, content).await;
}

pub async fn list_spectator_sessions(sup: &CompanySupervisor) -> Result<Value, LastDbError> {
    let (open_res, done_res, discovered_wts) = tokio::join!(
        crate::work_index::open_items(&sup.db),
        crate::work_index::done_items(&sup.db, Some(DONE_SESSION_SCAN_LIMIT)),
        scan_worktree_roots(),
    );
    let open = open_res?;
    let done = done_res?;

    let mut seen_ids = HashSet::new();
    let mut all_items: Vec<StoredRecord> = Vec::with_capacity(open.len() + done.len());
    for item in open.into_iter().chain(done) {
        let id = crate::work_index::item_id(&item).trim().to_string();
        if !id.is_empty() && seen_ids.insert(id) {
            all_items.push(item);
        }
    }

    let id_refs: Vec<&str> = all_items.iter().map(crate::work_index::item_id).collect();
    let runs_by_id = crate::work_index::worker_runs_for(&sup.db, &id_refs).await?;

    struct SessionCandidate {
        bucket: u8,
        activity_secs: u64,
        item_id: String,
        work_item: StoredRecord,
        is_executing: bool,
        wt_str: String,
        wt_path: Option<PathBuf>,
    }

    let mut executing_count = 0usize;
    let mut candidates: Vec<SessionCandidate> = Vec::new();

    for w in all_items {
        let item_id = crate::work_index::item_id(&w).trim().to_string();
        let work_status = str_field(&w.record, "work_status");
        let work_kind = str_field(&w.record, "work_kind");
        let run = runs_by_id.get(&item_id);
        let exec_stage = run
            .map(|r| str_field(&r.record, "exec_stage"))
            .unwrap_or("");
        let recorded_wt = run
            .map(|r| str_field(&r.record, "worktree_path"))
            .unwrap_or("");
        let diff_stat = run.map(|r| str_field(&r.record, "diff_stat")).unwrap_or("");
        let worker_summary = run
            .map(|r| str_field(&r.record, "worker_summary"))
            .unwrap_or("");
        let signal_output = run
            .map(|r| str_field(&r.record, "signal_output"))
            .unwrap_or("");

        let finished = crate::work_index::is_finished(work_status);
        let in_process = crate::worker::is_worker_active_in_process(&item_id);
        let is_executing = !finished
            && (work_status == "executing" || exec_stage == "worktree_coding" || in_process);
        if is_executing {
            executing_count += 1;
        }

        let (wt_str, wt_path) =
            resolve_worktree_from_cache(&item_id, recorded_wt, &discovered_wts).await;
        let has_wt_or_diff =
            wt_path.is_some() || !recorded_wt.trim().is_empty() || !diff_stat.trim().is_empty();

        let bucket = if is_executing {
            0
        } else if matches!(work_status, "pr_open" | "active") {
            1
        } else if has_wt_or_diff {
            2
        } else if work_kind != "hiring_proposal"
            && (matches!(work_status, "agent_paused" | "needs_attention")
                || !worker_summary.trim().is_empty()
                || !signal_output.trim().is_empty())
        {
            3
        } else {
            continue;
        };

        let run_ts = run
            .and_then(|r| parse_any_ts_secs(str_field(&r.record, "updated_at")))
            .unwrap_or(0);
        let wi_ts = parse_any_ts_secs(str_field(&w.record, "updated_at"))
            .or_else(|| parse_any_ts_secs(str_field(&w.record, "created_at")))
            .unwrap_or(0);
        let activity_secs = run_ts.max(wi_ts);

        candidates.push(SessionCandidate {
            bucket,
            activity_secs,
            item_id,
            work_item: w,
            is_executing,
            wt_str,
            wt_path,
        });
    }

    candidates.sort_by(|a, b| {
        a.bucket
            .cmp(&b.bucket)
            .then_with(|| b.activity_secs.cmp(&a.activity_secs))
            .then_with(|| a.item_id.cmp(&b.item_id))
    });
    candidates.truncate(MAX_SPECTATOR_SESSIONS);

    let nudge_keys: Vec<(&str, &str, Option<&str>)> = candidates
        .iter()
        .map(|c| (SCHEMA_AGENT_DOC, NUDGE_OWNER_ID, Some(c.item_id.as_str())))
        .collect();
    let nudge_docs = if nudge_keys.is_empty() {
        Vec::new()
    } else {
        sup.db.read_keys(&nudge_keys).await?
    };

    let mut sessions = Vec::with_capacity(candidates.len());
    for (idx, cand) in candidates.into_iter().enumerate() {
        let wi = &cand.work_item.record;
        let run_rec = runs_by_id.get(&cand.item_id).map(|r| &r.record);
        let title = str_field(wi, "title");
        let owner_agent = str_field(wi, "owner_agent");
        let domain = str_field(wi, "domain");
        let work_status = str_field(wi, "work_status");
        let exec_stage = run_rec.map(|r| str_field(r, "exec_stage")).unwrap_or("");
        let recorded_branch = run_rec.map(|r| str_field(r, "branch_name")).unwrap_or("");
        let diff_stat = run_rec.map(|r| str_field(r, "diff_stat")).unwrap_or("");
        let pr_url = run_rec.map(|r| str_field(r, "pr_url")).unwrap_or("");
        let pr_number = run_rec.map(|r| str_field(r, "pr_number")).unwrap_or("");
        let worker_route = run_rec.map(|r| str_field(r, "worker_route")).unwrap_or("");
        let updated_at = run_rec
            .map(|r| str_field(r, "updated_at"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| str_field(wi, "updated_at"));

        let wt_exists = cand.wt_path.is_some();
        let (changed_file_count, added_lines, deleted_lines, branch_name) =
            if let Some(wt_dir) = &cand.wt_path {
                compute_live_worktree_counts(wt_dir, recorded_branch, diff_stat).await
            } else {
                let (_, fb_count, fb_add, fb_del) = parse_diff_stat_fallback(diff_stat);
                (fb_count, fb_add, fb_del, recorded_branch.to_string())
            };

        let nudge_doc = nudge_docs.get(idx).and_then(Option::as_ref);
        let (active_nudge, active_nudge_updated_at) = extract_active_nudge(nudge_doc);

        sessions.push(json!({
            "item_id": cand.item_id,
            "title": title,
            "owner_agent": owner_agent,
            "domain": domain,
            "work_status": work_status,
            "exec_stage": exec_stage,
            "worktree_path": cand.wt_str,
            "worktree_exists": wt_exists,
            "branch_name": branch_name,
            "changed_file_count": changed_file_count,
            "added_lines": added_lines,
            "deleted_lines": deleted_lines,
            "diff_stat": diff_stat,
            "pr_url": pr_url,
            "pr_number": pr_number,
            "worker_route": worker_route,
            "updated_at": updated_at,
            "is_executing": cand.is_executing,
            "has_nudge": active_nudge.is_some(),
            "active_nudge": active_nudge,
            "active_nudge_updated_at": active_nudge_updated_at,
        }));
    }

    Ok(json!({
        "executing_count": executing_count,
        "sessions": sessions,
    }))
}

pub async fn inspect_spectator_item(
    sup: &CompanySupervisor,
    item_id: &str,
) -> Result<Value, LastDbError> {
    let clean_id = item_id.trim();
    if clean_id.is_empty() {
        return Err(bad_request_err("item_id must not be empty"));
    }

    let keys = [
        (SCHEMA_WORK_ITEM, clean_id, None),
        (SCHEMA_WORKER_RUN, clean_id, None),
        (SCHEMA_AGENT_DOC, NUDGE_OWNER_ID, Some(clean_id)),
    ];
    let fetched = sup.db.read_keys(&keys).await?;
    let Some(work_rec) = fetched.first().and_then(Option::as_ref) else {
        return Err(not_found_err(clean_id));
    };
    let run_rec = fetched.get(1).and_then(Option::as_ref);
    let nudge_rec = fetched.get(2).and_then(Option::as_ref);

    let wi = &work_rec.record;
    let empty_run = json!({});
    let wr = run_rec.map(|r| &r.record).unwrap_or(&empty_run);

    let title = str_field(wi, "title");
    let owner_agent = str_field(wi, "owner_agent");
    let domain = str_field(wi, "domain");
    let work_status = str_field(wi, "work_status");
    let exec_stage = str_field(wr, "exec_stage");
    let recorded_wt = str_field(wr, "worktree_path");
    let recorded_branch = str_field(wr, "branch_name");
    let diff_stat = str_field(wr, "diff_stat");
    let worker_summary = str_field(wr, "worker_summary");
    let signal_output = str_field(wr, "signal_output");
    let pr_url = str_field(wr, "pr_url");
    let pr_number = str_field(wr, "pr_number");
    let worker_route = str_field(wr, "worker_route");
    let last_error = str_field(wr, "last_error");
    let is_executing = !crate::work_index::is_finished(work_status)
        && (work_status == "executing"
            || exec_stage == "worktree_coding"
            || crate::worker::is_worker_active_in_process(clean_id));

    let (active_nudge, active_nudge_updated_at) = extract_active_nudge(nudge_rec);
    let (wt_str, wt_path_opt) = resolve_worktree_single(clean_id, recorded_wt).await;
    let wt_exists = wt_path_opt.is_some();

    let (mut files, mut total_add, mut total_del, branch_name) = if let Some(wt_dir) = &wt_path_opt
    {
        inspect_live_worktree_files(wt_dir, recorded_branch).await
    } else {
        (Vec::new(), 0, 0, recorded_branch.to_string())
    };

    if files.is_empty() && !diff_stat.trim().is_empty() {
        let (fb_files, _, fb_add, fb_del) = parse_diff_stat_fallback(diff_stat);
        files = fb_files;
        total_add = fb_add;
        total_del = fb_del;
    }

    Ok(json!({
        "item_id": clean_id,
        "title": title,
        "owner_agent": owner_agent,
        "domain": domain,
        "work_status": work_status,
        "exec_stage": exec_stage,
        "worktree_path": wt_str,
        "worktree_exists": wt_exists,
        "branch_name": branch_name,
        "changed_file_count": files.len(),
        "added_lines": total_add,
        "deleted_lines": total_del,
        "files": files,
        "diff_stat": diff_stat,
        "worker_summary": worker_summary,
        "signal_output": signal_output,
        "active_nudge": active_nudge,
        "active_nudge_updated_at": active_nudge_updated_at,
        "pr_url": pr_url,
        "pr_number": pr_number,
        "worker_route": worker_route,
        "last_error": last_error,
        "is_executing": is_executing,
    }))
}

pub async fn nudge_spectator_item(
    sup: &CompanySupervisor,
    item_id: &str,
    req: SpectatorNudgeReq,
) -> Result<Value, LastDbError> {
    let clean_id = item_id.trim();
    if clean_id.is_empty() {
        return Err(bad_request_err("item_id must not be empty"));
    }
    let guidance = req.guidance.trim();
    if guidance.is_empty() {
        return Err(bad_request_err("nudge guidance must not be empty"));
    }

    let keys = [
        (SCHEMA_WORK_ITEM, clean_id, None),
        (SCHEMA_WORKER_RUN, clean_id, None),
    ];
    let fetched = sup.db.read_keys(&keys).await?;
    let Some(work_rec) = fetched.first().and_then(Option::as_ref) else {
        return Err(not_found_err(clean_id));
    };
    if crate::agent_tools::is_managed_work(&work_rec.record) {
        return Err(bad_request_err("managed work uses agent runtime controls"));
    }
    let run_rec = fetched.get(1).and_then(Option::as_ref);

    let title = str_field(&work_rec.record, "title").to_string();
    let prev_status = str_field(&work_rec.record, "work_status").to_string();
    let raw_owner = str_field(&work_rec.record, "owner_agent").trim();
    let owner_agent = if raw_owner.is_empty() {
        "CEO".to_string()
    } else {
        raw_owner.to_string()
    };
    let recorded_wt = run_rec
        .map(|r| str_field(&r.record, "worktree_path"))
        .unwrap_or("")
        .to_string();

    let restarted =
        req.restart_now || matches!(prev_status.as_str(), "agent_paused" | "needs_attention");
    let now = now_rfc3339();

    sup.upsert_doc(
        NUDGE_OWNER_ID,
        clean_id,
        &format!("Founder Nudge for {}", clean_id),
        "runbook",
        guidance,
        "FOUNDER",
    )
    .await?;

    sup.db
        .upsert_with(SCHEMA_WORK_ITEM, clean_id, None, |existing| {
            let mut rec = existing
                .map(|e| e.record.clone())
                .unwrap_or_else(|| work_rec.record.clone());
            let prev_sum = str_field(&rec, "summary");
            rec["summary"] = json!(append_nudge_once(prev_sum, guidance));
            if restarted {
                rec["work_status"] = json!("active");
                rec["finished"] = json!(false);
                rec["finished_at"] = Value::Null;
            }
            rec["updated_at"] = json!(now);
            rec
        })
        .await?;

    if run_rec.is_some() || restarted {
        sup.db
            .upsert_with(SCHEMA_WORKER_RUN, clean_id, None, |existing| {
                let mut rec = existing.map(|e| e.record.clone()).unwrap_or_else(|| {
                    json!({
                        "item_id": clean_id,
                        "exec_stage": "queued",
                        "ceo_brief": "",
                        "ceo_route": "",
                        "cto_route": "",
                        "worker_route": "",
                        "worktree_path": "",
                        "branch_name": "",
                        "commit_sha": "",
                        "diff_stat": "",
                        "pr_url": "",
                        "pr_number": "",
                        "signal_output": "",
                        "worker_summary": "",
                        "last_error": "",
                        "updated_at": now,
                    })
                });
                let prev_brief = str_field(&rec, "ceo_brief");
                rec["ceo_brief"] = json!(append_nudge_once(prev_brief, guidance));
                if restarted {
                    rec["exec_stage"] = json!("queued");
                    rec["last_error"] = json!("");
                }
                rec["updated_at"] = json!(now);
                rec
            })
            .await?;
    }

    let (_, wt_path_opt) = resolve_worktree_single(clean_id, &recorded_wt).await;
    if let Some(wt_dir) = &wt_path_opt {
        write_gitdir_nudge_note(wt_dir, clean_id, guidance, &now).await;
    }

    let msg_body = format!(
        "Founder sent a live worktree course-correction nudge for `{}` ({}):\n\n> {}\n\n{}",
        clean_id,
        if title.is_empty() {
            clean_id
        } else {
            title.as_str()
        },
        guidance,
        if restarted {
            "Work item has been re-queued (`active` / `queued`) for immediate execution with this guidance."
        } else {
            "Incorporate this guidance immediately in the current or upcoming execution pass."
        }
    );
    let _ = sup
        .post_message(
            &owner_agent,
            &format!("founder--{}", owner_agent),
            "FOUNDER",
            &owner_agent,
            "chat",
            "Live Worktree Course-Correction",
            &msg_body,
            "unread",
            clean_id,
        )
        .await;

    let summary = if restarted {
        format!(
            "Nudged and re-queued `{}` for `{}`: {}",
            clean_id,
            owner_agent,
            truncate_chars(guidance, 120)
        )
    } else {
        format!(
            "Injected live course-correction nudge into `{}` (`{}`): {}",
            clean_id,
            owner_agent,
            truncate_chars(guidance, 120)
        )
    };

    sup.log_ledger(
        "FOUNDER",
        "SPECTATOR_WORKER_NUDGED",
        clean_id,
        "info",
        &summary,
        json!({
            "item_id": clean_id,
            "owner_agent": owner_agent,
            "restarted": restarted,
            "restart_requested": req.restart_now,
            "previous_status": prev_status,
            "guidance": guidance,
        }),
    )
    .await?;

    if restarted {
        sup.wake_agent(&owner_agent).await;
    }

    Ok(json!({
        "ok": true,
        "item_id": clean_id,
        "restarted": restarted,
        "summary": summary,
    }))
}
