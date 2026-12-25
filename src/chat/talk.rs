//! A conversation as the owner's page shows it, read from the chat records.
use super::records::{count_of, delivered_of, message_range, text, SIDE_AGENT, SIDE_MAC};
use super::Bridge;
use crate::company::{Mail, OWNER};
use crate::lastdb::LastDbError;
use crate::schemas::{SCHEMA_CHAT_MESSAGE, SCHEMA_CHAT_THREAD};
use serde_json::{json, Value};

impl Bridge {
    /// The newest `limit` messages between the owner and `agent`, all sides merged by
    /// `sent_at`, oldest first, in the shape of mail.
    ///
    /// The chat records do not say what was read; the mail does. `inbox` is the agent's
    /// newest mail and `owner_inbox` the owner's: an owner message is `unread` while its mail
    /// waits for the agent, or while a phone's message is not in the inbox yet; an agent
    /// message carries the `unread` and the `range` of its mail, which the page needs to mark
    /// it read. A message whose mail is older than those lists counts as read.
    pub async fn talk(
        &self,
        agent: &str,
        inbox: &[Mail],
        owner_inbox: &[Mail],
        limit: usize,
    ) -> Result<Vec<Value>, LastDbError> {
        let mut sides = vec![SIDE_AGENT.to_string()];
        {
            let mut st = self.state.lock().await;
            self.sync_roster(&mut st, None).await?;
            sides.extend(st.roster.iter().flat_map(|r| r.sides.iter().cloned()));
        }
        let keys: Vec<(&str, &str, Option<&str>)> = sides
            .iter()
            .map(|side| (SCHEMA_CHAT_THREAD, agent, Some(side.as_str())))
            .collect();
        let threads = self.db.read_keys(&keys).await?;
        let agent_thread = threads.first().and_then(Option::as_ref);
        let mut wanted: Vec<(&str, u64, String)> = Vec::new();
        for (side, thread) in sides.iter().zip(&threads) {
            let count = thread.as_ref().map_or(0, |r| count_of(&r.record));
            for n in count.saturating_sub(limit as u64) + 1..=count {
                wanted.push((side.as_str(), n, message_range(side, n)));
            }
        }
        let keys: Vec<(&str, &str, Option<&str>)> = wanted
            .iter()
            .map(|(_, _, range)| (SCHEMA_CHAT_MESSAGE, agent, Some(range.as_str())))
            .collect();
        let rows = self.db.read_keys(&keys).await?;
        let mut talk: Vec<(String, Value)> = Vec::new();
        for ((side, n, _), row) in wanted.iter().zip(rows) {
            let Some(row) = row else { continue };
            let id = text(&row.record, "msg_id");
            let sent_at = text(&row.record, "sent_at");
            let from_agent = *side == SIDE_AGENT;
            let mail = if from_agent { owner_inbox } else { inbox };
            let mail = mail.iter().find(|m| m.id == id);
            let waits = !from_agent
                && *side != SIDE_MAC
                && agent_thread.is_none_or(|t| *n > delivered_of(&t.record, side));
            let (from, to) = if from_agent {
                (agent, OWNER)
            } else {
                (OWNER, agent)
            };
            let message = json!({
                "id": id, "inbox": to, "from": from, "side": side,
                "kind": mail.map_or("message", |m| m.kind.as_str()),
                "subject": text(&row.record, "subject"), "body": text(&row.record, "body"),
                "unread": mail.map_or(waits, |m| m.unread), "sent_at": sent_at,
                "range": mail.map_or("", |m| m.range.as_str()),
            });
            talk.push((sent_at, message));
        }
        talk.sort_by(|a, b| a.0.cmp(&b.0));
        let newest = talk.split_off(talk.len().saturating_sub(limit));
        Ok(newest.into_iter().map(|(_, message)| message).collect())
    }
}
