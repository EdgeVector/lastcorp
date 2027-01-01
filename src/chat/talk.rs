//! A conversation as the owner's page shows it, read from the chat records.
use super::records::{
    count_of, delivered_of, is_phone_id, message_range, phone_side, skipped_of, text, SIDE_AGENT,
    SIDE_MAC,
};
use super::{Bridge, WINDOW};
use crate::company::{self, Mail, OWNER};
use crate::lastdb::{LastDbClient, LastDbError};
use crate::schemas::{SCHEMA_CHAT_MESSAGE, SCHEMA_CHAT_THREAD, SCHEMA_COMM_MESSAGE};
use crate::time_util::{inv_ts_range_key, parse_rfc3339_millis};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

/// Only the message and delivery counters affect the conversation. Live status and
/// summary edits also update the thread, but must not reload the message bodies.
#[derive(serde::Serialize)]
pub(crate) struct Side {
    name: String,
    count: u64,
    delivered: u64,
    skipped: Vec<u64>,
}

struct Message {
    side: String,
    id: String,
    sent_at: String,
    record: Value,
    waits: bool,
    skipped: bool,
}

impl Message {
    fn inbox<'a>(&self, agent: &'a str) -> &'a str {
        if self.side == SIDE_AGENT {
            OWNER
        } else {
            agent
        }
    }

    // The inverse of company::mail_write and the normal delivery key in deliver_from_owner.
    // Delayed phones can have a different filing time. Never acknowledge a guessed key.
    fn mail_range(&self) -> Option<String> {
        let suffix = if is_phone_id(&self.id) {
            self.id.as_str()
        } else {
            self.id.strip_prefix("m-")?
        };
        Some(inv_ts_range_key(
            parse_rfc3339_millis(&self.sent_at)?,
            suffix,
        ))
    }

    fn view(&self, agent: &str, mail: Option<&Mail>) -> Value {
        let from = if self.side == SIDE_AGENT {
            agent
        } else {
            OWNER
        };
        json!({
            "id": self.id, "inbox": self.inbox(agent), "from": from, "side": self.side,
            "kind": mail.map_or("message", |m| m.kind.as_str()),
            "subject": self.record["subject"].as_str().unwrap_or_default(),
            "body": self.record["body"].as_str().unwrap_or_default(),
            "unread": mail.map_or(self.waits, |m| m.unread), "sent_at": self.sent_at,
            "range": mail.map_or("", |m| m.range.as_str()),
        })
    }
}

impl Bridge {
    pub(crate) fn conversation_db(&self) -> &LastDbClient {
        &self.db
    }

    /// Newest messages and their receipts, without either inbox on the normal path.
    pub(crate) async fn conversation(
        &self,
        db: &LastDbClient,
        agent: &str,
        sides: &[Side],
        limit: usize,
        previous: Option<&str>,
    ) -> Result<(String, Option<Vec<Value>>), LastDbError> {
        let stamp = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(sides).expect("thread counters"))
        );
        if previous == Some(stamp.as_str()) {
            return Ok((stamp, None));
        }
        let messages = self.messages(agent, sides, limit).await?;
        let ranges: Vec<_> = messages.iter().map(Message::mail_range).collect();
        let keys: Vec<_> = messages
            .iter()
            .zip(&ranges)
            .filter_map(|(m, range)| {
                Some((SCHEMA_COMM_MESSAGE, m.inbox(agent), Some(range.as_deref()?)))
            })
            .collect();
        let mut receipts = db.read_keys(&keys).await?.into_iter();
        let mut matching = Vec::with_capacity(messages.len());
        let mut delayed = false;
        for (m, range) in messages.iter().zip(ranges) {
            let mail = range
                .and_then(|_| receipts.next().flatten())
                .filter(|row| {
                    row.record["msg_id"] == m.id && row.record["inbox_id"] == m.inbox(agent)
                })
                .map(company::mail_from);
            delayed |= mail.is_none() && !m.waits && !m.skipped && phone_side(&m.side).is_some();
            matching.push(mail);
        }
        // An offline phone may be filed at delivery time, not the time it was sent.
        // Only that case needs the legacy window from this one agent's inbox.
        let mut fallback = HashMap::new();
        if delayed {
            for m in company::recent_mail(db, agent, WINDOW).await? {
                fallback.insert(m.id.clone(), m);
            }
        }
        let talk = messages
            .iter()
            .zip(&matching)
            .map(|(m, mail)| {
                let receipt = mail.as_ref().or_else(|| {
                    if phone_side(&m.side).is_some() {
                        fallback.get(&m.id)
                    } else {
                        None
                    }
                });
                m.view(agent, receipt)
            })
            .collect();
        Ok((stamp, Some(talk)))
    }

    /// The full inspection endpoint already loaded both mail windows.
    pub async fn talk(
        &self,
        agent: &str,
        inbox: &[Mail],
        owner_inbox: &[Mail],
        limit: usize,
    ) -> Result<Vec<Value>, LastDbError> {
        let mail: HashMap<_, _> = inbox
            .iter()
            .chain(owner_inbox)
            .map(|m| ((m.inbox.as_str(), m.id.as_str()), m))
            .collect();
        let sides = self.sides(agent).await?;
        Ok(self
            .messages(agent, &sides, limit)
            .await?
            .iter()
            .map(|m| m.view(agent, mail.get(&(m.inbox(agent), m.id.as_str())).copied()))
            .collect())
    }

    /// The thread partition contains only this agent's sides. The owner page does not
    /// have to wait for the writer to finish mirroring other inboxes or updating the roster.
    pub(crate) async fn sides(&self, agent: &str) -> Result<Vec<Side>, LastDbError> {
        let mut threads = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .db
                .read_range_page(
                    SCHEMA_CHAT_THREAD,
                    agent,
                    None,
                    None,
                    cursor.as_deref(),
                    500,
                )
                .await?;
            threads.extend(page.records);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let agent_thread = threads
            .iter()
            .find(|t| t.key.range.as_deref() == Some(SIDE_AGENT));
        let mut sides = Vec::new();
        for thread in &threads {
            let Some(side) = thread.key.range.as_deref() else {
                continue;
            };
            if side != SIDE_AGENT && side != SIDE_MAC && phone_side(side).is_none() {
                continue;
            }
            sides.push(Side {
                name: side.to_owned(),
                count: count_of(&thread.record),
                delivered: agent_thread.map_or(0, |t| delivered_of(&t.record, side)),
                skipped: agent_thread.map_or_else(Vec::new, |t| skipped_of(&t.record, side)),
            });
        }
        Ok(sides)
    }

    async fn messages(
        &self,
        agent: &str,
        sides: &[Side],
        limit: usize,
    ) -> Result<Vec<Message>, LastDbError> {
        let mut wanted = Vec::new();
        for side in sides {
            let is_phone = phone_side(&side.name).is_some();
            for n in side.count.saturating_sub(limit as u64) + 1..=side.count {
                let skipped = is_phone && side.skipped.binary_search(&n).is_ok();
                let waits = is_phone && n > side.delivered;
                wanted.push((
                    side.name.as_str(),
                    waits,
                    skipped,
                    message_range(&side.name, n),
                ));
            }
        }
        let keys: Vec<_> = wanted
            .iter()
            .map(|(_, _, _, range)| (SCHEMA_CHAT_MESSAGE, agent, Some(range.as_str())))
            .collect();
        let rows = self.db.read_keys(&keys).await?;
        let mut talk = Vec::new();
        for ((side, waits, skipped, _), row) in wanted.into_iter().zip(rows) {
            let Some(row) = row else { continue };
            talk.push(Message {
                side: side.to_owned(),
                id: text(&row.record, "msg_id"),
                sent_at: text(&row.record, "sent_at"),
                record: row.record,
                waits,
                skipped,
            });
        }
        talk.sort_by(|a, b| a.sent_at.cmp(&b.sent_at));
        Ok(talk.split_off(talk.len().saturating_sub(limit)))
    }
}
