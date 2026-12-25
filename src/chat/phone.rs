//! What a phone wrote: find it in the chat database and put it in the agent's inbox.
use super::records::{
    count_of, delivered_of, is_phone_id, message_range, phone_side, text, SIDE_AGENT,
};
use super::{Bridge, State, READ_BATCH};
use crate::company::{self, LEFT, RESTING};
use crate::lastdb::LastDbError;
use crate::schemas::{SCHEMA_CHAT_MESSAGE, SCHEMA_CHAT_THREAD};
use crate::shifts::Runtime;
use crate::time_util::parse_rfc3339_millis;
use serde_json::{json, Value};
use std::collections::HashSet;

impl Bridge {
    /// The phone threads written since the last look, from the chat database's change list.
    /// At the first look, after a gap in the list and when `all` is set, every phone thread
    /// that exists: the thread keys are listed, so nothing depends on where the list starts.
    pub(super) async fn phone_changes(
        &self,
        st: &mut State,
        all: bool,
    ) -> Result<HashSet<(String, String)>, LastDbError> {
        let schemas = [SCHEMA_CHAT_THREAD, SCHEMA_CHAT_MESSAGE];
        let limit = if st.cursor.is_some() { 500 } else { 1 };
        let reply = self
            .db
            .changes(st.cursor.unwrap_or(0), Some(&schemas), limit)
            .await?;
        let mut phones = HashSet::new();
        if all || st.cursor.is_none() || reply.gap {
            // The head was read before the keys, so a write between the two is seen twice
            // and never missed.
            for key in self.db.list_all_keys(SCHEMA_CHAT_THREAD).await? {
                if let Some(side) = key.range.as_deref().and_then(phone_side) {
                    phones.insert((key.hash, side.to_string()));
                }
            }
            st.cursor = Some(reply.head);
            return Ok(phones);
        }
        for change in reply.changes.iter().filter(|change| !change.deleted) {
            if let (Some(agent), Some(side)) = (
                &change.key.hash,
                change.key.range.as_deref().and_then(phone_side),
            ) {
                phones.insert((agent.clone(), side.to_string()));
            }
        }
        st.cursor = Some(reply.through);
        Ok(phones)
    }

    /// Put each message of a phone's side that is above `delivered_json[side]` in the agent's
    /// inbox, wake the agent, then raise `delivered_json`.
    ///
    /// Exactly once: the CommMessage key comes from the message's own time and id, and the
    /// write is a create. After a stop between the inbox write and the raise, the same
    /// messages are tried again and each create is refused as a conflict.
    pub(super) async fn deliver(
        &self,
        rt: &Runtime,
        st: &mut State,
        agent: &str,
        side: &str,
    ) -> Result<(), LastDbError> {
        let threads = [
            (SCHEMA_CHAT_THREAD, agent, Some(side)),
            (SCHEMA_CHAT_THREAD, agent, Some(SIDE_AGENT)),
        ];
        let mut rows = self.db.read_keys(&threads).await?.into_iter();
        let count = rows.next().flatten().map_or(0, |r| count_of(&r.record));
        let mut delivered = rows
            .next()
            .flatten()
            .map_or(0, |r| delivered_of(&r.record, side));
        if count == 0 {
            return Ok(());
        }
        self.sync_roster(st, Some(side)).await?;
        if delivered >= count {
            return Ok(());
        }
        let Some((record, _)) = company::read_agent(&rt.db, agent).await? else {
            eprintln!("lastcorp: chat: {side} wrote to {agent}, which is not an agent");
            return Ok(());
        };
        if record.state == LEFT {
            // As on the owner's page: a message brings an agent that left back to work.
            company::update_agent(&rt.db, agent, |a| {
                a.state = RESTING.into();
                a.result = None;
                Ok(())
            })
            .await?;
        }
        while delivered < count {
            let upto = count.min(delivered + READ_BATCH);
            let ranges: Vec<String> = (delivered + 1..=upto)
                .map(|n| message_range(side, n))
                .collect();
            let keys: Vec<(&str, &str, Option<&str>)> = ranges
                .iter()
                .map(|range| (SCHEMA_CHAT_MESSAGE, agent, Some(range.as_str())))
                .collect();
            let mut reached = delivered;
            for row in self.db.read_keys(&keys).await? {
                // The thread arrived before this message. The message's own write is a
                // change, which brings the bridge back here.
                let Some(row) = row else { break };
                put_in_inbox(rt, agent, side, &row.record).await?;
                reached += 1;
            }
            if reached == delivered {
                break;
            }
            delivered = reached;
            rt.nudge(Some(agent));
            self.update_agent_thread(agent, |thread| {
                let mut map = thread
                    .get("delivered_json")
                    .and_then(Value::as_str)
                    .and_then(|stored| serde_json::from_str::<Value>(stored).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                map[side] = json!(delivered);
                thread.insert("delivered_json".into(), json!(map.to_string()));
            })
            .await?;
            if delivered < upto {
                break;
            }
        }
        Ok(())
    }
}

/// One phone message as mail from the owner. A message that could not be mail (no phone id,
/// no valid time, no text) is logged and passed over, so that it does not hold back the
/// messages after it.
async fn put_in_inbox(
    rt: &Runtime,
    agent: &str,
    side: &str,
    record: &Value,
) -> Result<(), LastDbError> {
    let (id, sent_at, body) = (
        text(record, "msg_id"),
        text(record, "sent_at"),
        text(record, "body"),
    );
    if !is_phone_id(&id) || parse_rfc3339_millis(&sent_at).is_none() || body.trim().is_empty() {
        let n = text(record, "n");
        eprintln!("lastcorp: chat: message {n} of {side} to {agent} is not valid; passed over");
        return Ok(());
    }
    let subject = match text(record, "subject") {
        subject if subject.trim().is_empty() => body.chars().take(80).collect(),
        subject => subject,
    };
    company::deliver_from_owner(&rt.db, agent, &id, &sent_at, &subject, &body).await?;
    Ok(())
}
