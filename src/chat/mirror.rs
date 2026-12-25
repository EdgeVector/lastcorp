//! Mirror: mail between the owner and an agent, written once into the chat records.
use super::records::{
    self, count_message, count_of, message_range, text, thread_fields, thread_write,
    PHONE_ID_PREFIX, SIDE_AGENT, SIDE_MAC,
};
use super::roster::status_of;
use super::{Bridge, State, LATE_MS, READ_BATCH, RECENT, WINDOW, WRITE_BATCH};
use crate::company::{self, Agent, Mail, OWNER};
use crate::lastdb::mutation::{self, Fields};
use crate::lastdb::LastDbError;
use crate::schemas::{SCHEMA_CHAT_MESSAGE, SCHEMA_CHAT_THREAD, SCHEMA_COMM_MESSAGE};
use crate::shifts::Runtime;
use crate::time_util::{format_rfc3339_millis, now_rfc3339, parse_rfc3339_millis};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Where a mail message belongs in the chat records.
enum Place {
    Thread(String, &'static str),
    /// Not between the owner and an agent, or already a chat message.
    Never,
    /// The sender is not a known agent yet.
    Unknown,
}

fn place(agents: Option<&[Agent]>, m: &Mail) -> Place {
    if m.id.is_empty() || parse_rfc3339_millis(&m.sent_at).is_none() {
        return Place::Never;
    }
    if m.inbox == OWNER {
        if m.from == OWNER {
            return Place::Never;
        }
        return match agents {
            Some(agents) if agents.iter().any(|a| a.id == m.from) => {
                Place::Thread(m.from.clone(), SIDE_AGENT)
            }
            _ => Place::Unknown,
        };
    }
    if m.from == OWNER && !m.id.starts_with(PHONE_ID_PREFIX) {
        Place::Thread(m.inbox.clone(), SIDE_MAC)
    } else {
        Place::Never
    }
}

impl Bridge {
    /// Mirror the newest mail of one inbox: its history the first time, a few messages later.
    pub(super) async fn mirror_inbox(
        &self,
        rt: &Runtime,
        st: &mut State,
        inbox: &str,
    ) -> Result<(), LastDbError> {
        let limit = if st.synced.contains(inbox) {
            RECENT
        } else {
            WINDOW
        };
        let mail = company::recent_mail(&rt.db, inbox, limit).await?;
        self.mirror_mail(st, mail).await?;
        st.synced.insert(inbox.to_string());
        Ok(())
    }

    /// Mirror the mail at these written keys. A change of a message that needs no more work
    /// (it was marked read, for example) costs no read.
    pub(super) async fn mirror_keys(
        &self,
        rt: &Runtime,
        st: &mut State,
        keys: &HashSet<(String, String)>,
    ) -> Result<(), LastDbError> {
        // History first. A message that is appended before the history of its inbox would
        // make that history older than what the chat holds, and `append` leaves such mail out.
        let unsynced: BTreeSet<&str> = keys
            .iter()
            .map(|(inbox, _)| inbox.as_str())
            .filter(|inbox| !st.synced.contains(*inbox))
            .collect();
        // An inbox whose history fails does not hold up the others: its keys wait for the
        // retry, and the first error is the answer.
        let mut failed = None;
        for inbox in unsynced {
            if let Err(e) = self.mirror_inbox(rt, st, inbox).await {
                failed.get_or_insert(e);
            }
        }
        let wanted: Vec<(&str, &str, Option<&str>)> = keys
            .iter()
            .filter(|(inbox, range)| {
                st.synced.contains(inbox)
                    && records::id_in_mail_range(range)
                        .is_none_or(|id| !id.starts_with(PHONE_ID_PREFIX) && !st.done.contains(&id))
            })
            .map(|(inbox, range)| (SCHEMA_COMM_MESSAGE, inbox.as_str(), Some(range.as_str())))
            .collect();
        if !wanted.is_empty() {
            let rows = rt.db.read_keys(&wanted).await?;
            let mail = rows.into_iter().flatten().map(company::mail_from).collect();
            if let Err(e) = self.mirror_mail(st, mail).await {
                failed.get_or_insert(e);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    async fn mirror_mail(&self, st: &mut State, mail: Vec<Mail>) -> Result<(), LastDbError> {
        let mut threads: BTreeMap<(String, &'static str), Vec<Mail>> = BTreeMap::new();
        for m in mail {
            if st.done.contains(&m.id) {
                continue;
            }
            match place(st.agents.as_deref(), &m) {
                Place::Thread(agent, side) => threads.entry((agent, side)).or_default().push(m),
                Place::Never => st.remember(m.id),
                Place::Unknown => {}
            }
        }
        // One thread that fails does not stop the others. The first error is the answer, so
        // the caller keeps the work and tries again.
        let mut failed = None;
        for ((agent, side), mut mail) in threads {
            mail.sort_by(|a, b| (&a.sent_at, &a.id).cmp(&(&b.sent_at, &b.id)));
            if let Err(e) = self.append(st, &agent, side, mail).await {
                failed.get_or_insert(e);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Write the mail that is not yet on this side of the agent's conversation, oldest first.
    ///
    /// Exactly once: the bridge is the only writer of the side and holds its lock; it reads
    /// the side's stored messages back to before the oldest candidate and leaves out every
    /// `msg_id` found there; and the new messages and the thread's new `count` go in one
    /// write, which is all or nothing.
    ///
    /// This is the only place that adds messages to a side, and it keeps the order that
    /// `written_since` needs: mail sent more than `LATE_MS` before the side's `last_at` is
    /// history older than what the chat holds, and is not mirrored. An empty side has no
    /// `last_at`, so its first history goes in whole, oldest first.
    async fn append(
        &self,
        st: &mut State,
        agent: &str,
        side: &'static str,
        mail: Vec<Mail>,
    ) -> Result<(), LastDbError> {
        let first = self.load_thread(st, agent, side).await?;
        let horizon = first
            .0
            .get("last_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_millis)
            .map_or(0, |last_at| last_at.saturating_sub(LATE_MS));
        // `place` let in only mail with a time. The mail is sorted, so what stays is too.
        let (mail, history): (Vec<Mail>, Vec<Mail>) = mail
            .into_iter()
            .partition(|m| parse_rfc3339_millis(&m.sent_at).is_some_and(|at| at >= horizon));
        for m in history {
            st.remember(m.id);
        }
        let Some(oldest) = mail.first().and_then(|m| parse_rfc3339_millis(&m.sent_at)) else {
            return Ok(());
        };
        let floor = format_rfc3339_millis(oldest.saturating_sub(LATE_MS));
        let written = self.written_since(agent, side, first.2, &floor).await?;
        let (old, fresh): (Vec<Mail>, Vec<Mail>) =
            mail.into_iter().partition(|m| written.contains(&m.id));
        for m in old {
            st.remember(m.id);
        }
        // The thread is read again before each later batch, for its new revision.
        let mut loaded = Some(first);
        for batch in fresh.chunks(WRITE_BATCH) {
            let (mut thread, revision, count) = match loaded.take() {
                Some(loaded) => loaded,
                None => self.load_thread(st, agent, side).await?,
            };
            let mut writes = Vec::with_capacity(batch.len() + 1);
            for (m, n) in batch.iter().zip(count + 1..) {
                let record =
                    records::message(agent, side, n, &m.id, &m.subject, &m.body, &m.sent_at);
                writes.push(mutation::create(
                    SCHEMA_CHAT_MESSAGE,
                    mutation::key_range(agent, &message_range(side, n)),
                    mutation::object(record)?,
                ));
                count_message(&mut thread, n, &m.sent_at, &m.body);
            }
            if side == SIDE_AGENT {
                thread.insert("updated_at".into(), json!(now_rfc3339()));
            }
            writes.push(thread_write(agent, side, thread, revision.as_deref()));
            self.db.write_list(writes).await?;
            for m in batch {
                st.remember(m.id.clone());
            }
        }
        if side == SIDE_MAC {
            self.sync_roster(st, Some(SIDE_MAC)).await?;
        }
        Ok(())
    }

    /// A side's thread as stored: its fields, its revision and its count. A message already
    /// at `count + 1` was written just before a stop; it is adopted, as the write order asks.
    async fn load_thread(
        &self,
        st: &State,
        agent: &str,
        side: &str,
    ) -> Result<(Fields, Option<String>, u64), LastDbError> {
        let row = self
            .db
            .read_one(SCHEMA_CHAT_THREAD, agent, Some(side))
            .await?;
        let mut count = row.as_ref().map_or(0, |r| count_of(&r.record));
        let mut thread = thread_fields(row.as_ref().map(|r| &r.record), agent, side);
        let mut revision = row.map(|r| r.revision);
        if revision.is_none() && side == SIDE_AGENT {
            // A new side `a` thread starts with the agent's state.
            if let Some(a) = st.agents.iter().flatten().find(|a| a.id == agent) {
                let (state, summary) = status_of(a);
                thread.insert("state".into(), json!(state));
                thread.insert("summary".into(), json!(summary));
            }
        }
        let mut adopted = false;
        while let Some(next) = self
            .db
            .read_one(
                SCHEMA_CHAT_MESSAGE,
                agent,
                Some(&message_range(side, count + 1)),
            )
            .await?
        {
            count += 1;
            let (sent_at, body) = (text(&next.record, "sent_at"), text(&next.record, "body"));
            count_message(&mut thread, count, &sent_at, &body);
            adopted = true;
        }
        if adopted {
            let write = thread_write(agent, side, thread.clone(), revision.as_deref());
            revision = self.db.write_list(vec![write]).await?.into_iter().next();
        }
        Ok((thread, revision, count))
    }

    /// The `msg_id` of every message of a side from its newest back to the first batch whose
    /// messages were all sent before `floor`.
    ///
    /// That finds every stored message sent at `floor + LATE_MS` or later because of the
    /// order that `append` keeps: a message is never more than `LATE_MS` older than a message
    /// stored before it. So everything below a batch that is wholly older than `floor` is
    /// older than `floor + LATE_MS`. A database written before `append` kept that order can
    /// hold a single old message among newer ones; it does not fill a batch, so the search
    /// goes on past it.
    async fn written_since(
        &self,
        agent: &str,
        side: &str,
        count: u64,
        floor: &str,
    ) -> Result<HashSet<String>, LastDbError> {
        let mut ids = HashSet::new();
        let mut n = count;
        while n > 0 {
            let from = n.saturating_sub(READ_BATCH - 1).max(1);
            let ranges: Vec<String> = (from..=n).map(|i| message_range(side, i)).collect();
            let keys: Vec<(&str, &str, Option<&str>)> = ranges
                .iter()
                .map(|range| (SCHEMA_CHAT_MESSAGE, agent, Some(range.as_str())))
                .collect();
            let (mut read, mut newer) = (false, false);
            for row in self.db.read_keys(&keys).await?.into_iter().flatten() {
                read = true;
                newer |= text(&row.record, "sent_at").as_str() >= floor;
                ids.insert(text(&row.record, "msg_id"));
            }
            if read && !newer {
                break;
            }
            n = from - 1;
        }
        Ok(ids)
    }
}
