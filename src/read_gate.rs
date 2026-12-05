//! Stage 4 LastDB read gate for `last-corp-rust` self-improvement changes.
//!
//! The rule (2026-11-28, `decision-2026-11-28-last-corp-keeps-no-copy-of-lastdb-records`):
//! last-corp keeps no copy of LastDB records and memoizes no LastDB reads; LastDB's warm set
//! is the only cache. Read by key or by range in batches (`lastdb.rs`), never re-read a whole
//! schema per request, poll or loop iteration when a key or range read would do, and never
//! poll LastDB per browser tab (the dashboard learns about changes from `/api/changes`).
//!
//! This is a source check only. It does not prove the live read rate; `lastdb ops` does.
//! The running binary executes this gate, so a change cannot weaken it before it merges;
//! the gate also rejects any change to itself, to `lastdb.rs`, to `change_watch.rs` and to
//! `work_index.rs`.
//!
//! WorkItem and WorkerRun: only `work_index.rs` and `lastdb.rs` may read them as a whole.
//! Everything else reads WorkItems through `work_index` (`open_items`,
//! `owner_open_items`, `done_items`, `all_items`) or by key, and WorkerRuns by key
//! (`work_index::worker_runs_for`). A whole-schema read must name a schema constant other
//! than those two.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

/// Files that hold the only LastDB read and change-list code; a self-improve change may not
/// edit them.
const PROTECTED: [&str; 4] = [
    "src/lastdb.rs",
    "src/change_watch.rs",
    "src/read_gate.rs",
    "src/work_index.rs",
];
/// Schemas no file outside `PROTECTED` may read as a whole.
const NO_WHOLE_READ: [&str; 2] = ["SCHEMA_WORK_ITEM", "SCHEMA_WORKER_RUN"];
const ALLOWLIST: &str = "lastdb-read-allowlist.txt";
/// How deep under `src/` the scan looks.
const MAX_SCAN_DEPTH: usize = 4;

async fn git(wt: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("/usr/bin/git");
    cmd.arg("-C").arg(wt).args(args);
    cmd.kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(10), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).to_string())
        }
        _ => None,
    }
}

fn parse_allowlist(text: &str) -> HashMap<String, usize> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        if let (Some(p), Some(n)) = (
            parts.next(),
            parts.next().and_then(|n| n.parse::<usize>().ok()),
        ) {
            out.insert(p.to_string(), n);
        }
    }
    out
}

/// `.rs` files under `dir`, at most `MAX_SCAN_DEPTH` levels deep, as paths relative to `wt`.
async fn rust_files(wt: &Path, dir: PathBuf, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    let mut subdirs = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let Ok(ft) = entry.file_type().await else {
            continue;
        };
        if ft.is_dir() {
            subdirs.push(path);
        } else if ft.is_file() && path.extension().map(|e| e == "rs").unwrap_or(false) {
            if let Ok(rel) = path.strip_prefix(wt) {
                out.push(rel.to_string_lossy().to_string());
            }
        }
    }
    for d in subdirs {
        Box::pin(rust_files(wt, d, depth + 1, out)).await;
    }
}

pub async fn lastdb_read_gate(wt: &Path) -> Result<(), String> {
    if !wt.join("src/lastdb.rs").exists() {
        return Ok(());
    }
    let mut problems: Vec<String> = Vec::new();

    // Compare against `origin/main` first (falling back to local `main`) so a lagging local
    // `main` ref on the host checkout never makes upstream commits appear as worker edits.
    let base = match git(wt, &["merge-base", "origin/main", "HEAD"])
        .await
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(sha) => sha,
        None => git(wt, &["merge-base", "main", "HEAD"])
            .await
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "main".to_string()),
    };

    let mut diff_args = vec!["diff", "--name-only", base.as_str(), "--"];
    diff_args.extend(PROTECTED.iter().copied());
    match git(wt, &diff_args).await {
        Some(changed) => {
            for f in changed.lines().map(str::trim).filter(|f| !f.is_empty()) {
                problems.push(format!("{} may not be changed by a self-improve change", f));
            }
        }
        None => problems.push("could not diff the protected LastDB files against main".to_string()),
    }

    let worker_src = tokio::fs::read_to_string(wt.join("src/worker.rs"))
        .await
        .unwrap_or_default();
    if !worker_src.contains(concat!("read_gate::lastdb_read", "_gate(")) {
        problems.push("src/worker.rs no longer runs the Stage 4 LastDB read gate".to_string());
    }

    // The allowlist may only go down: caps come from the base, and a raised count fails.
    let current = parse_allowlist(
        &tokio::fs::read_to_string(wt.join(ALLOWLIST))
            .await
            .unwrap_or_default(),
    );
    let caps = match git(wt, &["show", &format!("{}:{}", base, ALLOWLIST)]).await {
        Some(text) => parse_allowlist(&text),
        None => current.clone(),
    };
    for (file, n) in &current {
        let cap = caps.get(file).copied().unwrap_or(0);
        if *n > cap {
            problems.push(format!(
                "{} raises {} from {} to {}",
                ALLOWLIST, file, cap, n
            ));
        }
    }

    // Built with concat! so this file does not contain the tokens it looks for.
    let forbidden: [&str; 8] = [
        concat!("read", "_batch("),
        concat!("request", "_json("),
        concat!(".list_all", "_keys("),
        concat!(".list_range", "_keys("),
        concat!("\"/v1", "/read\""),
        concat!("\"/v1/x", "/changes\""),
        concat!("\"LastCorporation/", "WorkItem\""),
        concat!("\"LastCorporation/", "WorkerRun\""),
    ];
    let whole_read = concat!("read_all", "_in_schema(");
    let changes_call = concat!(".changes", "(");
    let read_one_call = concat!(".read", "_one(");
    let copy_markers: [&str; 7] = [
        "static ",
        "OnceLock",
        "LazyLock",
        "lazy_static",
        "Mutex<",
        "RwLock<",
        "DashMap",
    ];
    let record_type = concat!("Stored", "Record");

    let mut files = Vec::new();
    rust_files(wt, wt.join("src"), 1, &mut files).await;
    files.sort();
    for rel in files {
        if PROTECTED.contains(&rel.as_str()) {
            continue;
        }
        let Ok(text) = tokio::fs::read_to_string(wt.join(&rel)).await else {
            continue;
        };
        let mut read_one_calls = 0usize;
        for (i, line) in text.lines().enumerate() {
            for tok in forbidden {
                // `schemas.rs` defines the schema name constants.
                if rel == "src/schemas.rs" && tok.starts_with(concat!("\"LastCorporation", "/")) {
                    continue;
                }
                if line.contains(tok) {
                    problems.push(format!("{}:{} calls `{}` directly", rel, i + 1, tok));
                }
            }
            if rel != "src/main.rs" && line.contains(changes_call) {
                problems.push(format!(
                    "{}:{} polls the LastDB changes list; the dashboard uses `/api/changes` page versions",
                    rel,
                    i + 1
                ));
            }
            if line.contains(record_type) && copy_markers.iter().any(|m| line.contains(m)) {
                problems.push(format!(
                    "{}:{} looks like a held copy of LastDB records; read LastDB by key or range instead",
                    rel,
                    i + 1
                ));
            }
            read_one_calls += line.matches(read_one_call).count();
        }
        // Whole-schema reads, with whitespace removed so a line break cannot hide the argument:
        // the argument must be a `SCHEMA_*` constant, and not WorkItem or WorkerRun.
        let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        for (pos, _) in compact.match_indices(whole_read) {
            let arg: String = compact[pos + whole_read.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
                .collect();
            let name = arg.rsplit("::").next().unwrap_or("");
            if !name.starts_with("SCHEMA_") || NO_WHOLE_READ.contains(&name) {
                problems.push(format!(
                    "{} reads `{}` as a whole schema; read WorkItems through `work_index` (open/owner/done ranges) and WorkerRuns by key with `work_index::worker_runs_for`",
                    rel,
                    if arg.is_empty() { "<expression>" } else { arg.as_str() }
                ));
            }
        }
        let cap = caps.get(&rel).copied().unwrap_or(0);
        if read_one_calls > cap {
            problems.push(format!(
                "{} has {} single-record `read_one` calls ({} allows {}); batch keys with `read_keys`",
                rel, read_one_calls, ALLOWLIST, cap
            ));
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Stage 4 LastDB read gate: last-corp keeps no copy of LastDB records; read by key or range in batches, no whole-schema re-reads per request/poll/loop when a key or range read would do, no per-tab LastDB polling. {}",
            problems.join("; ")
        ))
    }
}
