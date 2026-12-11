//! Owner commands that rename a legacy (non-managed) agent and a repository it owns.
//!
//! `lastcorp agent rename --from <old> --to <new>` copies the old agent's registry, state and
//! documents to the new id, rewriting every string with the given replacements, then deletes the
//! old records. The ActionLedger keeps its history under the old id. A running `serve` stops the
//! old loop when its registry record is gone (`CompanySupervisor::spawn_agent_task`) and starts the
//! new one at its next roster refresh (`CompanySupervisor::start_all_loops`).
//!
//! Running the command again after it finished deletes any old record that a cycle which was in
//! flight during the rename wrote back.
//!
//! `lastcorp agent rename-repo --from <owner/old> --to <owner/new>` rewrites the repository in
//! every legacy agent's owned repositories and domain ownership.

use crate::company::CompanySupervisor;
use crate::lastdb::mutation;
use crate::lastdb::{LastDbError, StoredRecord};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_AGENT_REGISTRY, SCHEMA_AGENT_STATE};
use crate::time_util::now_rfc3339;
use lastdb_app_client::WriteItem;
use serde_json::{json, Value};

/// Agents whose cycles are chosen by id in `run_single_agent_cycle`; renaming them would
/// silently turn them into generic guardians.
const BUILT_IN_AGENTS: &[&str] = &["CEO", "CTO", "COO", "LastCorpDogfooder"];
/// Upper bound on the documents one agent may hold; the range read is one page.
const MAX_DOCS: usize = 1000;
/// Approximate bytes per write batch, well under one request's limit.
const BATCH_BYTES: usize = 256 * 1024;

fn error(code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status: 400,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn flags(args: &[String], name: &str) -> Vec<String> {
    args.iter()
        .enumerate()
        .filter(|(_, a)| a.as_str() == name)
        .filter_map(|(i, _)| args.get(i + 1).cloned())
        .collect()
}

fn valid_agent_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Text replacements, in order, that never touch a protected identifier.
struct Rewrite {
    pairs: Vec<(String, String)>,
    /// A token (ASCII letters, digits, `-`, `_`) that starts with one of these prefixes is
    /// copied unchanged: papercut slugs and work ids are permanent references.
    keeps: Vec<String>,
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

impl Rewrite {
    fn replace_all(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (from, to) in &self.pairs {
            out = out.replace(from.as_str(), to.as_str());
        }
        out
    }

    fn text(&self, s: &str) -> String {
        if self.keeps.is_empty() {
            return self.replace_all(s);
        }
        let mut out = String::with_capacity(s.len());
        let mut plain_start = 0usize;
        let mut i = 0usize;
        while i < s.len() {
            let at_token_start = !s[..i].chars().next_back().is_some_and(is_token_char);
            if at_token_start && self.keeps.iter().any(|k| s[i..].starts_with(k.as_str())) {
                let end = s[i..]
                    .char_indices()
                    .find(|(_, c)| !is_token_char(*c))
                    .map(|(j, _)| i + j)
                    .unwrap_or(s.len());
                out.push_str(&self.replace_all(&s[plain_start..i]));
                out.push_str(&s[i..end]);
                plain_start = end;
                i = end;
                continue;
            }
            i += s[i..].chars().next().map_or(1, char::len_utf8);
        }
        out.push_str(&self.replace_all(&s[plain_start..]));
        out
    }

    /// Apply to every string of a JSON value.
    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(s) => Value::String(self.text(s)),
            Value::Array(items) => Value::Array(items.iter().map(|v| self.value(v)).collect()),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), self.value(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

fn doc_range(row: &StoredRecord) -> Result<String, LastDbError> {
    row.key
        .range
        .clone()
        .ok_or_else(|| error("bad_record", "an AgentDoc record has no range key"))
}

/// Split writes into batches of bounded size, keeping their order.
fn batches(writes: Vec<(usize, WriteItem)>) -> Vec<Vec<WriteItem>> {
    let mut out: Vec<Vec<WriteItem>> = Vec::new();
    let mut size = 0usize;
    for (bytes, write) in writes {
        if out.is_empty() || size + bytes > BATCH_BYTES {
            out.push(Vec::new());
            size = 0;
        }
        size += bytes;
        out.last_mut().expect("batch exists").push(write);
    }
    out
}

fn size_of(value: &Value) -> usize {
    serde_json::to_string(value).map(|s| s.len()).unwrap_or(0)
}

async fn delete_old(
    sup: &CompanySupervisor,
    from: &str,
    registry: Option<&StoredRecord>,
    state: Option<&StoredRecord>,
    docs: &[StoredRecord],
) -> Result<usize, LastDbError> {
    let mut deletes = Vec::new();
    for row in docs {
        deletes.push((
            64,
            mutation::delete(
                SCHEMA_AGENT_DOC,
                mutation::key_range(from, &doc_range(row)?),
                &row.revision,
            ),
        ));
    }
    if let Some(row) = state {
        deletes.push((
            64,
            mutation::delete(SCHEMA_AGENT_STATE, mutation::key(from), &row.revision),
        ));
    }
    // The registry goes last: its absence is what stops the old loop.
    if let Some(row) = registry {
        deletes.push((
            64,
            mutation::delete(SCHEMA_AGENT_REGISTRY, mutation::key(from), &row.revision),
        ));
    }
    let count = deletes.len();
    for batch in batches(deletes) {
        sup.db.write_list(batch).await?;
    }
    Ok(count)
}

pub async fn rename(sup: &CompanySupervisor, args: &[String]) -> Result<Value, LastDbError> {
    let usage = "lastcorp agent rename --from <old-id> --to <new-id> [--title <title>] [--mission <text>] [--replace <old=new>]... [--keep <id-prefix>]...";
    let from = flag(args, "--from").ok_or_else(|| error("usage", usage))?;
    let to = flag(args, "--to").ok_or_else(|| error("usage", usage))?;
    if !valid_agent_id(&from) || !valid_agent_id(&to) || from == to {
        return Err(error(
            "usage",
            "--from and --to must be different ASCII letter-and-digit agent ids",
        ));
    }
    if BUILT_IN_AGENTS.contains(&from.as_str()) || BUILT_IN_AGENTS.contains(&to.as_str()) {
        return Err(error("usage", "built-in agents cannot be renamed"));
    }
    let mut pairs = vec![(from.clone(), to.clone())];
    for raw in flags(args, "--replace") {
        let Some((old, new)) = raw.split_once('=') else {
            return Err(error("usage", "--replace takes <old=new>"));
        };
        if old.is_empty() {
            return Err(error("usage", "--replace needs non-empty old text"));
        }
        pairs.push((old.to_string(), new.to_string()));
    }

    let keeps: Vec<String> = flags(args, "--keep")
        .into_iter()
        .filter(|k| !k.is_empty())
        .collect();
    let replacements = pairs.len();
    let rw = Rewrite { pairs, keeps };

    let keys = [
        (SCHEMA_AGENT_REGISTRY, from.as_str(), None),
        (SCHEMA_AGENT_STATE, from.as_str(), None),
        (SCHEMA_AGENT_REGISTRY, to.as_str(), None),
        (SCHEMA_AGENT_STATE, to.as_str(), None),
    ];
    let found = sup.db.read_keys(&keys).await?;
    let (old_reg, old_state, new_reg, new_state) = (
        found[0].as_ref(),
        found[1].as_ref(),
        found[2].as_ref(),
        found[3].as_ref(),
    );
    if found
        .iter()
        .flatten()
        .any(|row| crate::agent_tools::is_managed_agent(&row.record))
    {
        return Err(error(
            "managed_agent",
            "managed agents are owned by the agent runtime and cannot be renamed here",
        ));
    }
    let old_docs = sup
        .db
        .read_range(SCHEMA_AGENT_DOC, &from, None, None, MAX_DOCS)
        .await?;
    if old_docs.len() >= MAX_DOCS {
        return Err(error(
            "too_many_docs",
            "the old agent holds too many documents",
        ));
    }

    // A finished rename (the old registry is gone and the new one exists): delete what an
    // in-flight cycle wrote back under the old id.
    if old_reg.is_none() {
        if new_reg.is_none() {
            return Err(error("not_found", format!("agent {from} not found")));
        }
        let deleted = delete_old(sup, &from, None, old_state, &old_docs).await?;
        return Ok(
            json!({ "ok": true, "from": from, "to": to, "cleanup": true, "deleted": deleted }),
        );
    }
    let old_reg = old_reg.expect("checked above");
    if new_reg.is_some() || new_state.is_some() {
        return Err(error(
            "exists",
            format!("agent {to} already exists; choose another id"),
        ));
    }
    // Documents already under the new id must be copies from an interrupted run of this
    // rename (same range as an old document); they are replaced, anything else refuses.
    let new_docs_existing = sup
        .db
        .read_range(SCHEMA_AGENT_DOC, &to, None, None, MAX_DOCS)
        .await?;
    let old_ranges = old_docs
        .iter()
        .map(doc_range)
        .collect::<Result<Vec<_>, _>>()?;
    let mut copied = std::collections::HashMap::new();
    for row in &new_docs_existing {
        let range = doc_range(row)?;
        if !old_ranges.contains(&range) {
            return Err(error(
                "exists",
                format!("agent {to} already has other documents; choose another id"),
            ));
        }
        copied.insert(range, row.revision.clone());
    }

    let now = now_rfc3339();
    let title = flag(args, "--title");
    let mission = flag(args, "--mission");

    // 1. Copy the documents (a create refuses an existing key; an interrupted copy is replaced).
    let mut doc_writes = Vec::new();
    for row in &old_docs {
        let range = doc_range(row)?;
        let mut record = rw.value(&row.record);
        record["owner_id"] = json!(to);
        record["updated_at"] = json!(now);
        let key = mutation::key_range(&to, &range);
        let write = match copied.get(&range) {
            Some(revision) => mutation::replace(
                SCHEMA_AGENT_DOC,
                key,
                mutation::object(record.clone())?,
                revision,
            ),
            None => mutation::create(SCHEMA_AGENT_DOC, key, mutation::object(record.clone())?),
        };
        doc_writes.push((size_of(&record), write));
    }
    for batch in batches(doc_writes) {
        sup.db.write_list(batch).await?;
    }

    // 2. Create the new registry and state in one batch.
    let mut registry = rw.value(&old_reg.record);
    registry["AgentID"] = json!(to);
    if let Some(t) = &title {
        registry["Role"] = json!(t);
    }
    let mut state = old_state
        .map(|row| rw.value(&row.record))
        .unwrap_or_else(|| json!({}));
    state["agent_id"] = json!(to);
    if let Some(t) = &title {
        state["title"] = json!(t);
    }
    if let Some(m) = &mission {
        state["mission"] = json!(m);
    }
    state["last_signal_summary"] = json!(format!("Renamed from {from} at {now}"));
    sup.db
        .write_list(vec![
            mutation::create(
                SCHEMA_AGENT_REGISTRY,
                mutation::key(&to),
                mutation::object(registry)?,
            ),
            mutation::create(
                SCHEMA_AGENT_STATE,
                mutation::key(&to),
                mutation::object(state)?,
            ),
        ])
        .await?;

    // 3. Delete the old records; the registry last.
    let deleted = delete_old(sup, &from, Some(old_reg), old_state, &old_docs).await?;

    let _ = sup
        .log_ledger(
            "FOUNDER",
            "AGENT_RENAMED",
            &to,
            "approved",
            &format!("Renamed agent {from} to {to}"),
            json!({ "from": from, "to": to, "docs": old_docs.len(), "replacements": replacements }),
        )
        .await;

    Ok(json!({
        "ok": true,
        "from": from,
        "to": to,
        "docs_copied": old_docs.len(),
        "old_records_deleted": deleted,
        "next": "A running serve stops the old loop at its next cycle and starts the new agent at its next roster refresh. Run the same command again after a few minutes to delete anything an in-flight cycle wrote back."
    }))
}

pub async fn rename_repo(sup: &CompanySupervisor, args: &[String]) -> Result<Value, LastDbError> {
    let usage = "lastcorp agent rename-repo --from <owner/old> --to <owner/new>";
    let from = flag(args, "--from").ok_or_else(|| error("usage", usage))?;
    let to = flag(args, "--to").ok_or_else(|| error("usage", usage))?;
    let ok = |r: &str| r.contains('/') && !r.contains(char::is_whitespace) && !r.contains('*');
    if !ok(&from) || !ok(&to) || from == to {
        return Err(error(
            "usage",
            "--from and --to must be different owner/name repositories",
        ));
    }

    let (states, registries) = tokio::try_join!(
        sup.db.read_all_in_schema(SCHEMA_AGENT_STATE),
        sup.db.read_all_in_schema(SCHEMA_AGENT_REGISTRY),
    )?;
    let mut writes = Vec::new();
    let mut changed = Vec::new();
    for row in &states {
        if crate::agent_tools::is_managed_agent(&row.record) {
            continue;
        }
        let Some(raw) = row.record.get("owned_repos_json").and_then(Value::as_str) else {
            continue;
        };
        let repos: Vec<String> = serde_json::from_str(raw).unwrap_or_default();
        if !repos.iter().any(|r| r == &from) {
            continue;
        }
        let mut next: Vec<String> = Vec::new();
        for r in repos {
            let r = if r == from { to.clone() } else { r };
            if !next.contains(&r) {
                next.push(r);
            }
        }
        let mut record = row.record.clone();
        record["owned_repos_json"] = json!(serde_json::to_string(&next).unwrap_or_default());
        changed.push(row.key.hash.clone());
        writes.push((
            size_of(&record),
            mutation::replace(
                SCHEMA_AGENT_STATE,
                mutation::key(&row.key.hash),
                mutation::object(record)?,
                &row.revision,
            ),
        ));
    }
    for row in &registries {
        if crate::agent_tools::is_managed_agent(&row.record) {
            continue;
        }
        let Some(domains) = row.record.get("DomainOwnership").and_then(Value::as_array) else {
            continue;
        };
        if !domains.iter().any(|d| d.as_str() == Some(from.as_str())) {
            continue;
        }
        let mut record = row.record.clone();
        record["DomainOwnership"] = Value::Array(
            domains
                .iter()
                .map(|d| {
                    if d.as_str() == Some(from.as_str()) {
                        json!(to)
                    } else {
                        d.clone()
                    }
                })
                .collect(),
        );
        if !changed.contains(&row.key.hash) {
            changed.push(row.key.hash.clone());
        }
        writes.push((
            size_of(&record),
            mutation::replace(
                SCHEMA_AGENT_REGISTRY,
                mutation::key(&row.key.hash),
                mutation::object(record)?,
                &row.revision,
            ),
        ));
    }
    let count = writes.len();
    for batch in batches(writes) {
        sup.db.write_list(batch).await?;
    }
    if count > 0 {
        let _ = sup
            .log_ledger(
                "FOUNDER",
                "REPO_RENAMED",
                &to,
                "approved",
                &format!(
                    "Renamed owned repository {from} to {to} for {} agent(s)",
                    changed.len()
                ),
                json!({ "from": from, "to": to, "agents": changed }),
            )
            .await;
    }
    Ok(json!({ "ok": true, "from": from, "to": to, "agents": changed, "records_written": count }))
}
