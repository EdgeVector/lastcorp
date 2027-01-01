//! The keys and fields of the three chat schemas.
use crate::lastdb::mutation::{self, Fields};
use crate::schemas::SCHEMA_CHAT_THREAD;
use lastdb_app_client::WriteItem;
use serde_json::{json, Value};

/// The agent's side of a conversation.
pub const SIDE_AGENT: &str = "a";
/// The owner's side at this computer.
pub const SIDE_MAC: &str = "m";
/// The start of the id of a message written on a phone. A CommMessage with such an id came
/// from the chat records and is never mirrored back.
pub const PHONE_ID_PREFIX: &str = "mp-";
pub const ROSTER_RANGE: &str = "roster";

/// The range of message `n` of a side.
pub fn message_range(side: &str, n: u64) -> String {
    format!("{side}#{n:08}")
}

/// The start of a phone's side.
const PHONE_SIDE_PREFIX: &str = "p-";

/// The side in the range of a thread or message key, when it is a phone's.
pub fn phone_side(range: &str) -> Option<&str> {
    let side = range.split('#').next().unwrap_or("");
    side.starts_with(PHONE_SIDE_PREFIX).then_some(side)
}

/// A phone's message id: the prefix and then lowercase letters, digits and hyphens, so that
/// it can be part of a CommMessage key.
pub fn is_phone_id(id: &str) -> bool {
    id.len() <= 64
        && id.strip_prefix(PHONE_ID_PREFIX).is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// The message id in a CommMessage range, as `send` and the phone delivery write the key.
/// Only a guess that saves a read: the record's own `msg_id` decides.
pub fn id_in_mail_range(range: &str) -> Option<String> {
    let (_, suffix) = range.split_once('#')?;
    Some(if suffix.starts_with(PHONE_ID_PREFIX) {
        suffix.to_string()
    } else {
        format!("m-{suffix}")
    })
}

pub fn text(record: &Value, field: &str) -> String {
    record[field].as_str().unwrap_or("").to_string()
}

/// The `count` of a thread record.
pub fn count_of(record: &Value) -> u64 {
    record["count"]
        .as_str()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// The key in `delivered_json` that lists, for each side, recent message numbers at or below
/// `delivered_json[side]` that were not valid mail and were passed over.
pub const SKIPPED_KEY: &str = "_skipped";

/// The highest message number of `side` that the bridge has processed (placed in the agent's
/// inbox, or passed over and listed under `_skipped`), from a side `a` thread.
pub fn delivered_of(record: &Value, side: &str) -> u64 {
    record["delivered_json"]
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|map| map[side].as_u64())
        .unwrap_or(0)
}

/// The recent message numbers of `side` that were passed over as invalid mail, sorted and
/// deduplicated, from a side `a` thread.
pub fn skipped_of(record: &Value, side: &str) -> Vec<u64> {
    let Some(raw) = record["delivered_json"].as_str() else {
        return Vec::new();
    };
    let Ok(map) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(list) = map[SKIPPED_KEY][side].as_array() else {
        return Vec::new();
    };
    let mut nums: Vec<u64> = list
        .iter()
        .filter_map(|v| v.as_u64().filter(|&n| n > 0))
        .collect();
    nums.sort_unstable();
    nums.dedup();
    nums
}

/// A thread that has no message yet.
pub fn blank_thread(agent: &str, side: &str) -> Fields {
    let mut fields = Fields::new();
    for (field, value) in [("agent_id", agent), ("side", side), ("count", "0")] {
        fields.insert(field.into(), json!(value));
    }
    for field in [
        "last_at",
        "last_preview",
        "state",
        "summary",
        "delivered_json",
        "updated_at",
    ] {
        fields.insert(field.into(), json!(""));
    }
    fields
}

/// The fields of a stored thread, or of a blank one.
pub fn thread_fields(record: Option<&Value>, agent: &str, side: &str) -> Fields {
    match record {
        Some(Value::Object(fields)) => fields.clone(),
        _ => blank_thread(agent, side),
    }
}

/// Count one more message in a thread. `last_at` and `last_preview` follow the newest
/// message by time, which is not always the one written last.
pub fn count_message(thread: &mut Fields, n: u64, sent_at: &str, body: &str) {
    thread.insert("count".into(), json!(n.to_string()));
    let last_at = thread.get("last_at").and_then(Value::as_str).unwrap_or("");
    if sent_at >= last_at {
        thread.insert("last_at".into(), json!(sent_at));
        let preview: String = body.chars().take(140).collect();
        thread.insert("last_preview".into(), json!(preview));
    }
}

pub fn message(
    agent: &str,
    side: &str,
    n: u64,
    id: &str,
    subject: &str,
    body: &str,
    sent_at: &str,
) -> Value {
    json!({"agent_id": agent, "side": side, "n": n.to_string(), "msg_id": id,
        "subject": subject, "body": body, "sent_at": sent_at})
}

/// Create (no revision) or replace (at `revision`) one thread record.
pub fn thread_write(agent: &str, side: &str, fields: Fields, revision: Option<&str>) -> WriteItem {
    let key = mutation::key_range(agent, side);
    match revision {
        Some(revision) => mutation::replace(SCHEMA_CHAT_THREAD, key, fields, revision),
        None => mutation::create(SCHEMA_CHAT_THREAD, key, fields),
    }
}
