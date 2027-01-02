//! The company is its agents. Every agent, its mail and its notes are LastDB records:
//!
//! - an agent: `AgentDoc` hash `company`, range `agent/<id>` (one range read lists the company);
//! - its mail: `CommMessage` hash `<id>` (or `owner`), newest first;
//! - its notes: `AgentDoc` hash `<id>`, range `note/<newest first>`;
//! - the owner's charter for the company: `AgentDoc` hash `company`, range `charter`.
//! - the company's culture (`culture.rs`): the same hash, range `culture`.
//!
//! Every wake-up is a message in the agent's inbox: mail from the owner or another agent, a
//! child's result, one of its own alarms, or a change in data it watches.
use crate::lastdb::mutation;
use crate::lastdb::{LastDbClient, LastDbError, StoredRecord};
use crate::schemas::{SCHEMA_AGENT_DOC, SCHEMA_COMM_MESSAGE};
use crate::time_util::{
    format_rfc3339_millis, format_rfc3339_secs, inv_ts_range_key, now_epoch_ms, now_epoch_secs,
    now_rfc3339, parse_rfc3339_secs,
};
use lastdb_app_client::WriteItem;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

pub const COMPANY: &str = "company";
pub const OWNER: &str = "owner";
/// The most bytes of one message that the owner writes.
pub const OWNER_MAIL_BYTES: usize = 60_000;
pub const CEO: &str = "ceo";
pub(crate) const AGENT_PREFIX: &str = "agent/";
const NOTE_PREFIX: &str = "note/";
const CHARTER: &str = "charter";

pub const WORKING: &str = "working";
pub const RESTING: &str = "resting";
pub const LEFT: &str = "left";

/// The alarm that wakes an employee to look for its next work. Its boss sets it; the agent
/// cannot cancel it.
pub const WAKE: &str = "wake";
pub const DEFAULT_WAKE: &str = "every 4h";
pub const WAKE_QUESTION: &str = "Based on your responsibilities, what can you do next?";

pub const DEFAULT_CHARTER: &str = "This company works for its owner. Every agent reads this charter at the start of each turn.\n\nHouse rules:\n- Do the job you were given. Start helpers when the work needs them, give each a clear job, and stop them when it is done.\n- Keep whoever gave you work informed with short messages. Ask the owner only what only the owner can decide.\n- Work in your own desk. Never push to a repository's default branch; open a pull request.\n- A pull request merges when GitHub reports it mergeable and its required checks are green. CI is the gate.\n- Write a note before an action outside your desk (push, pull request, merge) and after it, so a restart never repeats it.";

/// The agent that should hear from someone whose parent is `start`: the nearest ancestor that
/// has not left, or the owner. A result sent to an agent that left would never be read.
pub fn present_ancestor(agents: &[Agent], start: Option<&str>) -> String {
    let mut cursor = start.map(str::to_string);
    let mut hops = 0;
    while let Some(id) = cursor {
        let Some(a) = agents.iter().find(|a| a.id == id) else {
            break;
        };
        if a.state != LEFT {
            return a.id.clone();
        }
        hops += 1;
        if hops > 64 {
            break;
        }
        cursor = a.parent.clone();
    }
    OWNER.into()
}

pub fn error(status: u16, code: &str, message: impl Into<String>) -> LastDbError {
    LastDbError {
        status,
        code: code.into(),
        message: message.into(),
        index: None,
        reason: None,
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Alarm {
    pub id: String,
    pub what: String,
    /// When it fires next (epoch seconds).
    pub next_at: u64,
    /// Repeats this often; absent for a one-off alarm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_secs: Option<u64>,
    /// The agent's own words for the time, for example `every 1h` or `9am`.
    pub when: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Watch {
    pub id: String,
    /// A LastDB schema LastCorp may read, for example `CommMessage`.
    pub schema: String,
    /// One hash under that schema; absent to watch the whole schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    pub what: String,
}

/// An agent waits for a pull request: see `pulls`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PullWatch {
    pub id: String,
    /// owner/name
    pub repo: String,
    pub number: u64,
    /// `checks`: they passed or one failed. `merged`: it was merged. Closed ends both.
    pub until: String,
    pub what: String,
    /// It was behind its base, or had a conflict, when the wait began.
    #[serde(default)]
    pub behind: bool,
    pub since: u64,
}

/// Each agent's secretary: it decides whether new mail interrupts a running turn or waits
/// for the turn to end. Mail from the owner, urgent mail from the agent's boss (its parent)
/// or from the senders listed here, alarms and watches interrupt immediately; other mail is
/// sorted by the secretary.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Secretary {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interrupt_from: Vec<String>,
    /// The longest a turn may run with mail waiting before the secretary interrupts it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_hold_secs: Option<u64>,
    /// The agent's own words to its secretary: what is worth an interrupt, what can wait.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
}

/// Held mail never waits longer than this unless the agent says otherwise.
pub const DEFAULT_MAX_HOLD_SECS: u64 = 300;
/// A resting agent woken by agent mail waits this long, so a burst arrives in one turn.
pub const SETTLE_SECS: u64 = 3;

impl Secretary {
    /// True when this mail should interrupt `agent`'s running turn now.
    /// True when a fixed rule makes this mail interrupt (no model needed).
    pub fn interrupts(&self, agent: &Agent, mail: &Mail) -> bool {
        mail.from == OWNER
            || matches!(mail.kind.as_str(), "alarm" | "watch")
            || (agent.parent.as_deref() == Some(mail.from.as_str()) && mail.priority == "urgent")
            || (self.interrupt_from.contains(&mail.from) && mail.priority == "urgent")
    }

    pub fn max_hold(&self) -> u64 {
        self.max_hold_secs.unwrap_or(DEFAULT_MAX_HOLD_SECS)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Usage {
    pub turns: u64,
    pub interrupts: u64,
    pub turn_secs: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Agent {
    pub id: String,
    pub name: String,
    /// What the owner's phone lists the agent as, set by whoever hired it; empty when nobody
    /// has named it yet.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub short_name: String,
    #[serde(default)]
    pub parent: Option<String>,
    /// An employee's responsibilities, or a worker's job.
    pub instructions: String,
    pub desk: String,
    pub state: String,
    #[serde(default)]
    pub alarms: Vec<Alarm>,
    #[serde(default)]
    pub watches: Vec<Watch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pulls: Vec<PullWatch>,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub summary: String,
    /// The agent's one sentence for the owner on what it does or last finished.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub headline: String,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub secretary: Secretary,
    /// A permanent member of the company (the CEO, a CTO, a team lead), listed on the owner's
    /// page. Other agents are workers started for one job.
    #[serde(default)]
    pub employee: bool,
    /// The boss gave this employee a break: it has no wake-up and works only on mail.
    #[serde(default)]
    pub on_break: bool,
    /// The card on its employee's board that this worker works on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<String>,
    /// The newest Brain record the first agent was told about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brain_seen: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Agent {
    /// The first agent, which nobody started, is always an employee.
    pub fn is_employee(&self) -> bool {
        self.employee || self.parent.is_none()
    }

    pub fn wake(&self) -> Option<&Alarm> {
        self.alarms.iter().find(|a| a.id == WAKE)
    }

    /// An employee that is not on a break always has a wake-up, so it never goes quiet
    /// because someone forgot to set one.
    pub fn needs_wake(&self) -> bool {
        self.is_employee() && !self.on_break && self.state != LEFT && self.wake().is_none()
    }

    /// Set how often an employee wakes up, or `off` for a break. Setting the same rhythm again
    /// keeps the running countdown, so a boss that reviews it often never postpones it.
    pub fn set_wake(&mut self, when: &str) -> Result<(), LastDbError> {
        if self
            .wake()
            .is_some_and(|w| w.when.eq_ignore_ascii_case(when.trim()))
        {
            return Ok(());
        }
        let off = when.trim().eq_ignore_ascii_case("off");
        let alarm = if off {
            None
        } else {
            let (next_at, every_secs) = parse_when(when)?;
            if every_secs.is_none() {
                return Err(error(
                    400,
                    "wake_invalid",
                    "`wake` repeats: use `every 4h`, `every day 9am` or `off`",
                ));
            }
            Some(Alarm {
                id: WAKE.into(),
                what: WAKE_QUESTION.into(),
                next_at,
                every_secs,
                when: when.trim().into(),
            })
        };
        self.on_break = off;
        self.alarms.retain(|a| a.id != WAKE);
        self.alarms.extend(alarm);
        Ok(())
    }

    pub fn view(&self) -> Value {
        json!({
            "id": self.id, "name": self.name, "short_name": self.short_name, "parent": self.parent,
            "state": self.state,
            "instructions": self.instructions, "desk": self.desk, "alarms": self.alarms,
            "watches": self.watches, "pulls": self.pulls, "result": self.result, "usage": self.usage,
            "summary": self.summary, "headline": self.headline, "last_error": self.last_error, "secretary": self.secretary, "employee": self.is_employee(),
            "on_break": self.on_break, "card": self.card,
            "created_at": self.created_at, "updated_at": self.updated_at,
        })
    }
}

pub(crate) fn doc_record(
    owner: &str,
    slug: &str,
    kind: &str,
    title: &str,
    body: &str,
    by: &str,
) -> Value {
    json!({"owner_id": owner, "doc_slug": slug, "title": title, "doc_kind": kind,
        "body_markdown": body, "updated_by_agent": by, "updated_at": now_rfc3339()})
}

fn agent_from(row: &StoredRecord) -> Result<Agent, LastDbError> {
    let body = row.record["body_markdown"].as_str().unwrap_or("");
    serde_json::from_str(body)
        .map_err(|_| error(500, "agent_invalid", "An agent record is invalid"))
}

pub fn new_agent_id(name: &str) -> String {
    let mut slug = String::new();
    for c in name.trim().to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 32 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    let slug = if slug.is_empty() { "agent" } else { slug };
    format!("{slug}-{}", &Uuid::new_v4().simple().to_string()[..6])
}

/// The desk for a new agent: its own directory under the company's desks.
pub fn desks_root() -> std::path::PathBuf {
    crate::config_env::worktree_root().join("desks")
}

pub async fn read_agent(
    db: &LastDbClient,
    id: &str,
) -> Result<Option<(Agent, String)>, LastDbError> {
    let key = format!("{AGENT_PREFIX}{id}");
    match db.read_one(SCHEMA_AGENT_DOC, COMPANY, Some(&key)).await? {
        Some(row) => Ok(Some((agent_from(&row)?, row.revision))),
        None => Ok(None),
    }
}

/// The node key that created the first agent's record, as the database tells it.
pub async fn first_writer(db: &LastDbClient) -> Result<Option<String>, LastDbError> {
    let key = format!("{AGENT_PREFIX}{CEO}");
    let row = db.read_one(SCHEMA_AGENT_DOC, COMPANY, Some(&key)).await?;
    Ok(row.and_then(|row| row.created_by))
}

/// Whether a written AgentDoc key can be an agent's record. A key without both parts may be.
pub fn may_be_agent_key(hash: Option<&str>, range: Option<&str>) -> bool {
    hash.is_none_or(|h| h == COMPANY) && range.is_none_or(|r| r.starts_with(AGENT_PREFIX))
}

/// Resolve changed keys in one batch, including deletes that may already have been
/// followed by a new record. Missing rows are absent, as in a fresh listing.
pub(crate) async fn changed_agents(
    db: &LastDbClient,
    ids: &std::collections::HashSet<&str>,
) -> Result<Vec<Agent>, LastDbError> {
    let ranges: Vec<_> = ids.iter().map(|id| format!("{AGENT_PREFIX}{id}")).collect();
    let keys: Vec<_> = ranges
        .iter()
        .map(|key| (SCHEMA_AGENT_DOC, COMPANY, Some(key.as_str())))
        .collect();
    let rows = db.read_keys(&keys).await?;
    if rows.len() != keys.len() {
        return Err(error(500, "agent_batch", "Incomplete agent read"));
    }
    Ok(rows
        .iter()
        .flatten()
        .filter_map(|row| agent_from(row).ok())
        .collect())
}

pub async fn list_agents(db: &LastDbClient) -> Result<Vec<Agent>, LastDbError> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = db
            .read_range_page(
                SCHEMA_AGENT_DOC,
                COMPANY,
                Some(AGENT_PREFIX),
                None,
                cursor.as_deref(),
                500,
            )
            .await?;
        for row in &page.records {
            if let Ok(agent) = agent_from(row) {
                out.push(agent);
            }
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    Ok(out)
}

/// The write that creates (no revision) or replaces (at `revision`) one agent record.
pub fn agent_write(agent: &Agent, revision: Option<&str>) -> Result<WriteItem, LastDbError> {
    let key = mutation::key_range(COMPANY, &format!("{AGENT_PREFIX}{}", agent.id));
    let body = serde_json::to_string(agent)
        .map_err(|_| error(500, "agent_encode", "Cannot encode the agent"))?;
    let record = doc_record(
        COMPANY,
        &format!("{AGENT_PREFIX}{}", agent.id),
        "agent",
        &agent.name,
        &body,
        &agent.id,
    );
    Ok(match revision {
        Some(rev) => mutation::replace(SCHEMA_AGENT_DOC, key, mutation::object(record)?, rev),
        None => mutation::create(SCHEMA_AGENT_DOC, key, mutation::object(record)?),
    })
}

/// Create (no revision) or replace (at `revision`) one agent record.
pub async fn write_agent(
    db: &LastDbClient,
    agent: &Agent,
    revision: Option<&str>,
) -> Result<String, LastDbError> {
    Ok(db
        .write_list(vec![agent_write(agent, revision)?])
        .await?
        .into_iter()
        .next()
        .unwrap_or_default())
}

/// Read, change and write one agent, again on a revision conflict.
pub async fn update_agent<F>(
    db: &LastDbClient,
    id: &str,
    mut change: F,
) -> Result<Agent, LastDbError>
where
    F: FnMut(&mut Agent) -> Result<(), LastDbError>,
{
    for _ in 0..6 {
        let (mut agent, revision) = read_agent(db, id)
            .await?
            .ok_or_else(|| error(404, "agent_not_found", format!("No agent {id}")))?;
        change(&mut agent)?;
        agent.updated_at = now_rfc3339();
        match write_agent(db, &agent, Some(&revision)).await {
            Ok(_) => return Ok(agent),
            Err(e) if e.status == 409 => {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err(error(
        409,
        "agent_busy",
        format!("Agent {id} kept changing; try again"),
    ))
}

pub fn new_agent(
    id: &str,
    name: &str,
    parent: Option<&str>,
    instructions: &str,
    desk: &str,
) -> Agent {
    let now = now_rfc3339();
    Agent {
        id: id.into(),
        name: name.into(),
        short_name: String::new(),
        parent: parent.map(str::to_string),
        instructions: instructions.into(),
        desk: desk.into(),
        state: WORKING.into(),
        alarms: Vec::new(),
        watches: Vec::new(),
        pulls: Vec::new(),
        result: None,
        usage: Usage::default(),
        summary: String::new(),
        headline: String::new(),
        last_error: None,
        secretary: Secretary::default(),
        employee: parent.is_none(),
        on_break: false,
        card: None,
        brain_seen: None,
        created_at: now.clone(),
        updated_at: now,
    }
}

/// A fresh company has one agent, the CEO, resting until the owner writes to it.
pub async fn ensure_ceo(db: &LastDbClient) -> Result<Option<Agent>, LastDbError> {
    if read_agent(db, CEO).await?.is_some() {
        return Ok(None);
    }
    let desk = desks_root().join(CEO);
    std::fs::create_dir_all(&desk).map_err(|e| {
        error(
            500,
            "desk_create",
            format!("Cannot create the CEO's desk: {e}"),
        )
    })?;
    let mut ceo = new_agent(
        CEO,
        "CEO",
        None,
        "You are the CEO, the first agent in this company. The owner talks to you. Build and run the company the owner's goal needs. The owner has not told you the goal yet.",
        &desk.display().to_string(),
    );
    ceo.state = RESTING.into();
    match write_agent(db, &ceo, None).await {
        Ok(_) => {}
        Err(e) if e.status == 409 => return Ok(None),
        Err(e) => return Err(e),
    }
    if read_charter(db).await?.is_none() {
        let _ = write_charter(db, DEFAULT_CHARTER, None).await;
    }
    Ok(Some(ceo))
}

pub async fn read_charter(db: &LastDbClient) -> Result<Option<(String, String)>, LastDbError> {
    read_doc(db, CHARTER).await
}

/// One of the owner's documents for the whole company: its text and revision.
pub(crate) async fn read_doc(
    db: &LastDbClient,
    slug: &str,
) -> Result<Option<(String, String)>, LastDbError> {
    Ok(db
        .read_one(SCHEMA_AGENT_DOC, COMPANY, Some(slug))
        .await?
        .map(|row| {
            (
                row.record["body_markdown"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                row.revision,
            )
        }))
}

pub async fn write_charter(
    db: &LastDbClient,
    text: &str,
    revision: Option<&str>,
) -> Result<(), LastDbError> {
    write_doc(db, CHARTER, "Company charter", text, revision).await
}

pub(crate) async fn write_doc(
    db: &LastDbClient,
    slug: &str,
    title: &str,
    text: &str,
    revision: Option<&str>,
) -> Result<(), LastDbError> {
    let key = mutation::key_range(COMPANY, slug);
    let record = doc_record(COMPANY, slug, slug, title, text, OWNER);
    let write = match revision {
        Some(rev) => mutation::replace(SCHEMA_AGENT_DOC, key, mutation::object(record)?, rev),
        None => mutation::create(SCHEMA_AGENT_DOC, key, mutation::object(record)?),
    };
    db.write_list(vec![write]).await?;
    Ok(())
}

pub async fn set_charter(db: &LastDbClient, text: &str) -> Result<(), LastDbError> {
    let revision = read_charter(db).await?.map(|(_, rev)| rev);
    write_charter(db, text, revision.as_deref()).await
}

/// An agent and everyone under it leave. Returns the agents that left.
pub async fn stop_tree(db: &LastDbClient, id: &str, by: &str) -> Result<Vec<String>, LastDbError> {
    let agents = list_agents(db).await?;
    if !agents.iter().any(|a| a.id == id) {
        return Err(error(404, "agent_not_found", format!("No agent {id}")));
    }
    let mut stop = vec![id.to_string()];
    let mut i = 0;
    while i < stop.len() {
        for a in &agents {
            if a.parent.as_deref() == Some(stop[i].as_str()) && !stop.contains(&a.id) {
                stop.push(a.id.clone());
            }
        }
        i += 1;
    }
    let mut stopped = Vec::new();
    for target in stop {
        let by = by.to_string();
        let result = update_agent(db, &target, |a| {
            if a.state != LEFT {
                a.state = LEFT.into();
                a.result = Some(format!("Stopped by {by}"));
                a.alarms.clear();
                a.watches.clear();
                a.pulls.clear();
            }
            Ok(())
        })
        .await;
        if result.is_ok() {
            stopped.push(target);
        }
    }
    crate::work::agents_left(db, &stopped);
    Ok(stopped)
}

// ---------------------------------------------------------------- mail

#[derive(Clone, Debug, Serialize)]
pub struct Mail {
    pub id: String,
    pub inbox: String,
    pub from: String,
    pub kind: String,
    pub subject: String,
    pub body: String,
    pub unread: bool,
    pub sent_at: String,
    /// The sender's priority: `urgent`, `normal` (empty) or `low`. A hint for the secretary.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub priority: String,
    #[serde(skip)]
    pub range: String,
    #[serde(skip)]
    pub revision: String,
    #[serde(skip)]
    pub record: Value,
}

pub(crate) fn mail_from(row: StoredRecord) -> Mail {
    let r = &row.record;
    let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
    Mail {
        id: s("msg_id"),
        inbox: s("inbox_id"),
        from: s("sender_id"),
        kind: s("msg_kind"),
        subject: s("subject"),
        body: s("body"),
        unread: r["msg_status"] == "unread",
        sent_at: s("sent_at"),
        // The retired work item link field carries the sender's priority (`priority:urgent`),
        // so messages keep their schema.
        priority: s("related_work_id")
            .strip_prefix("priority:")
            .unwrap_or("")
            .to_string(),
        range: row.key.range.clone().unwrap_or_default(),
        revision: row.revision.clone(),
        record: row.record,
    }
}

/// Put one message in an inbox (an agent ID or `owner`). Returns the message ID.
pub async fn send(
    db: &LastDbClient,
    from: &str,
    to: &str,
    kind: &str,
    subject: &str,
    body: &str,
) -> Result<String, LastDbError> {
    send_with_priority(db, from, to, kind, subject, body, "").await
}

/// `priority` is `urgent`, `low` or empty (normal).
pub async fn send_with_priority(
    db: &LastDbClient,
    from: &str,
    to: &str,
    kind: &str,
    subject: &str,
    body: &str,
    priority: &str,
) -> Result<String, LastDbError> {
    let (id, write) = mail_write(from, to, kind, subject, body, priority)?;
    db.write_list(vec![write]).await?;
    Ok(id)
}

/// The write that puts one message in an inbox, for a write list that holds more than the
/// message, and the message ID.
pub fn mail_write(
    from: &str,
    to: &str,
    kind: &str,
    subject: &str,
    body: &str,
    priority: &str,
) -> Result<(String, WriteItem), LastDbError> {
    let epoch = now_epoch_ms();
    let short = Uuid::new_v4().simple().to_string();
    let id = format!("m-{}", &short[..16]);
    let range = inv_ts_range_key(epoch, &short[..16]);
    let record = json!({
        "msg_id": id, "thread_id": format!("inbox/{to}"), "inbox_id": to, "sender_id": from,
        "recipient_id": to, "msg_kind": kind, "subject": subject, "body": body,
        "msg_status": "unread",
        "related_work_id": if priority.is_empty() { String::new() } else { format!("priority:{priority}") },
        "created_at": now_rfc3339(),
        "sent_at": format_rfc3339_millis(epoch),
    });
    let write = mutation::create(
        SCHEMA_COMM_MESSAGE,
        mutation::key_range(to, &range),
        mutation::object(record)?,
    );
    Ok((id, write))
}

/// Put a message that the owner wrote on another device in an agent's inbox, with the id and
/// the time it already has. The key comes from `filed_ms` and the id: the caller gives the
/// same `filed_ms` at every try, so a second delivery of the same message is a create
/// conflict and never a second message. False when it was there.
pub async fn deliver_from_owner(
    db: &LastDbClient,
    to: &str,
    id: &str,
    sent_at: &str,
    filed_ms: u64,
    subject: &str,
    body: &str,
) -> Result<bool, LastDbError> {
    let record = json!({
        "msg_id": id, "thread_id": format!("inbox/{to}"), "inbox_id": to, "sender_id": OWNER,
        "recipient_id": to, "msg_kind": "message", "subject": subject, "body": body,
        "msg_status": "unread", "related_work_id": "",
        "created_at": now_rfc3339(),
        "sent_at": sent_at,
    });
    let write = mutation::create(
        SCHEMA_COMM_MESSAGE,
        mutation::key_range(to, &inv_ts_range_key(filed_ms, id)),
        mutation::object(record)?,
    );
    match db.write_list(vec![write]).await {
        Ok(_) => Ok(true),
        Err(e) if e.is_conflict() => Ok(false),
        Err(e) => Err(e),
    }
}

/// The message `id` is in the inbox `to` under the key of `filed_ms`.
pub async fn owner_mail_filed(
    db: &LastDbClient,
    to: &str,
    id: &str,
    filed_ms: u64,
) -> Result<bool, LastDbError> {
    let range = inv_ts_range_key(filed_ms, id);
    Ok(db
        .read_one(SCHEMA_COMM_MESSAGE, to, Some(&range))
        .await?
        .is_some_and(|row| row.record["msg_id"] == id))
}

/// The newest `limit` messages of an inbox, newest first.
pub async fn recent_mail(
    db: &LastDbClient,
    inbox: &str,
    limit: usize,
) -> Result<Vec<Mail>, LastDbError> {
    Ok(db
        .read_range(SCHEMA_COMM_MESSAGE, inbox, None, None, limit)
        .await?
        .into_iter()
        .map(mail_from)
        .collect())
}

/// Unread messages of an inbox, oldest first, at most `limit`. The inbox is read newest first,
/// a page at a time, until a page with nothing unread: read mail is reached. The owner's
/// messages are always among those returned, however many others wait.
pub async fn unread_mail(
    db: &LastDbClient,
    inbox: &str,
    limit: usize,
) -> Result<Vec<Mail>, LastDbError> {
    let mut unread = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = db
            .read_range_page(
                SCHEMA_COMM_MESSAGE,
                inbox,
                None,
                None,
                cursor.as_deref(),
                200,
            )
            .await?;
        let before = unread.len();
        unread.extend(page.records.into_iter().map(mail_from).filter(|m| m.unread));
        match page.next_cursor {
            Some(next) if unread.len() > before => cursor = Some(next),
            _ => break,
        }
    }
    unread.reverse();
    if unread.len() > limit {
        // Both sorts are stable, so each part stays oldest first.
        unread.sort_by_key(|m| m.from != OWNER);
        unread.truncate(limit);
        unread.sort_by(|a, b| a.sent_at.cmp(&b.sent_at));
    }
    Ok(unread)
}

/// Read by the owner's primary key even if new mail has pushed the message off the page.
pub async fn mark_owner_mail_read(
    db: &LastDbClient,
    range: &str,
    id: &str,
) -> Result<bool, LastDbError> {
    let load = || async {
        db.read_one(SCHEMA_COMM_MESSAGE, OWNER, Some(range))
            .await?
            .filter(|row| row.record["msg_id"] == id && row.record["inbox_id"] == OWNER)
            .ok_or_else(|| error(404, "mail_not_found", "Message not found in your inbox"))
    };
    let mut row = load().await?;
    if row.record["msg_status"] != "unread" {
        return Ok(false);
    }
    row.record["msg_status"] = json!("read");
    let write = mutation::replace(
        SCHEMA_COMM_MESSAGE,
        mutation::key_range(OWNER, range),
        mutation::object(row.record)?,
        &row.revision,
    );
    match db.write_list(vec![write]).await {
        Ok(_) => Ok(true),
        // Another tab or "Mark all read" may have won the race.
        Err(e) if e.is_conflict() && load().await?.record["msg_status"] == "read" => Ok(false),
        Err(e) => Err(e),
    }
}

/// Mark messages read, in one write list.
pub async fn mark_read(db: &LastDbClient, mail: &[Mail]) -> Result<(), LastDbError> {
    if mail.is_empty() {
        return Ok(());
    }
    let writes = mail
        .iter()
        .map(|m| {
            let mut record = m.record.clone();
            record["msg_status"] = json!("read");
            Ok(mutation::replace(
                SCHEMA_COMM_MESSAGE,
                mutation::key_range(&m.inbox, &m.range),
                mutation::object(record)?,
                &m.revision,
            ))
        })
        .collect::<Result<_, LastDbError>>()?;
    match db.write_list(writes).await {
        Ok(_) => Ok(()),
        // A message changed meanwhile (it was read elsewhere): mark the rest one by one.
        Err(_) => {
            for m in mail {
                let mut record = m.record.clone();
                record["msg_status"] = json!("read");
                let _ = db
                    .write_list(vec![mutation::replace(
                        SCHEMA_COMM_MESSAGE,
                        mutation::key_range(&m.inbox, &m.range),
                        mutation::object(record)?,
                        &m.revision,
                    )])
                    .await;
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------- notes

#[derive(Clone, Debug, Serialize)]
pub struct Note {
    pub at: String,
    pub text: String,
}

pub async fn add_note(db: &LastDbClient, agent: &str, text: &str) -> Result<(), LastDbError> {
    let epoch = now_epoch_ms();
    let short = Uuid::new_v4().simple().to_string();
    let slug = format!("{NOTE_PREFIX}{}", inv_ts_range_key(epoch, &short[..8]));
    let title: String = text.chars().take(80).collect();
    let record = doc_record(agent, &slug, "note", &title, text, agent);
    db.write_list(vec![mutation::create(
        SCHEMA_AGENT_DOC,
        mutation::key_range(agent, &slug),
        mutation::object(record)?,
    )])
    .await?;
    Ok(())
}

/// The newest `limit` notes, oldest first.
pub async fn recent_notes(
    db: &LastDbClient,
    agent: &str,
    limit: usize,
) -> Result<Vec<Note>, LastDbError> {
    let mut notes: Vec<Note> = db
        .read_range(SCHEMA_AGENT_DOC, agent, Some(NOTE_PREFIX), None, limit)
        .await?
        .into_iter()
        .map(|row| Note {
            at: row.record["updated_at"].as_str().unwrap_or("").to_string(),
            text: row.record["body_markdown"]
                .as_str()
                .unwrap_or("")
                .to_string(),
        })
        .collect();
    notes.reverse();
    Ok(notes)
}

// ---------------------------------------------------------------- time words

fn duration_secs(raw: &str) -> Option<u64> {
    let raw = raw.trim().to_ascii_lowercase();
    let split = raw.find(|c: char| !c.is_ascii_digit())?;
    let (n, unit) = raw.split_at(split);
    let n: u64 = n.parse().ok()?;
    let unit = unit.trim();
    let mult = match unit {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        "w" | "week" | "weeks" => 604_800,
        _ => return None,
    };
    (n > 0).then_some(n * mult)
}

fn local_offset_secs() -> i64 {
    let now = now_epoch_secs() as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: localtime_r writes the whole tm structure for a valid time value.
    let tm = unsafe {
        if libc::localtime_r(&now, tm.as_mut_ptr()).is_null() {
            return 0;
        }
        tm.assume_init()
    };
    tm.tm_gmtoff
}

/// `9am`, `9:30pm`, `21:00` as seconds after local midnight.
fn clock_secs(raw: &str) -> Option<u64> {
    let raw = raw.trim().to_ascii_lowercase();
    let (digits, pm, am) = if let Some(d) = raw.strip_suffix("pm") {
        (d.trim(), true, false)
    } else if let Some(d) = raw.strip_suffix("am") {
        (d.trim(), false, true)
    } else {
        (raw.as_str(), false, false)
    };
    let (h, m) = match digits.split_once(':') {
        Some((h, m)) => (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?),
        None => (digits.parse::<u64>().ok()?, 0),
    };
    if m > 59 {
        return None;
    }
    let h = match (am, pm) {
        (true, _) if h == 12 => 0,
        (_, true) if h < 12 => h + 12,
        (false, false) if !digits.contains(':') => return None,
        _ => h,
    };
    (h < 24).then_some(h * 3600 + m * 60)
}

fn next_clock(secs_after_midnight: u64, now: u64) -> u64 {
    let offset = local_offset_secs();
    let local_now = now as i64 + offset;
    let midnight = local_now - local_now.rem_euclid(86_400);
    let mut at = midnight + secs_after_midnight as i64;
    if at <= local_now {
        at += 86_400;
    }
    (at - offset) as u64
}

/// When an alarm fires first and how often it repeats. Accepts `in 10m`, `10m`, `every 1h`,
/// `every day 9am`, `9am`, `21:30` and RFC 3339 times.
pub fn parse_when(raw: &str) -> Result<(u64, Option<u64>), LastDbError> {
    let now = now_epoch_secs();
    let text = raw.trim();
    let bad = || {
        error(400, "when_invalid", format!("Cannot read the time `{raw}`; use `in 10m`, `every 1h`, `9am`, `every day 9am` or an RFC 3339 time"))
    };
    if let Some(at) = parse_rfc3339_secs(text) {
        return Ok((at.max(now + 1), None));
    }
    let lower = text.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("every ") {
        let rest = rest.trim();
        if let Some(clock) = rest
            .strip_prefix("day ")
            .or_else(|| rest.strip_prefix("day at "))
        {
            let secs = clock_secs(clock).ok_or_else(bad)?;
            return Ok((next_clock(secs, now), Some(86_400)));
        }
        let every = duration_secs(rest).ok_or_else(bad)?;
        return Ok((now + every.max(60), Some(every.max(60))));
    }
    let rest = lower.strip_prefix("in ").unwrap_or(&lower);
    if let Some(d) = duration_secs(rest) {
        return Ok((now + d, None));
    }
    let clock = lower.strip_prefix("at ").unwrap_or(&lower);
    if let Some(secs) = clock_secs(clock) {
        return Ok((next_clock(secs, now), None));
    }
    Err(bad())
}

pub fn when_label(at: u64) -> String {
    format_rfc3339_secs(at)
}
