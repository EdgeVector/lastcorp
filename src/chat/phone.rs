//! What a phone wrote: find it in the chat database and put it in the agent's inbox.
use super::records::{
    count_of, delivered_of, is_phone_id, message_range, phone_side, text, SIDE_AGENT, SKIPPED_KEY,
};
use super::{Bridge, State, READ_BATCH};
use crate::company::{self, LEFT, OWNER_MAIL_BYTES, RESTING};
use crate::lastdb::LastDbError;
use crate::schemas::{
    SCHEMA_CARD, SCHEMA_CHAT_MESSAGE, SCHEMA_CHAT_THREAD, SCHEMA_COMM_MESSAGE, SCHEMA_PROJECT,
};
use crate::shifts::Runtime;
use crate::time_util::{format_rfc3339_millis, now_epoch_ms, parse_rfc3339_millis};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use lastdb_api::{limits::MAX_INLINE_FILE_BYTES, InlineFileInfo};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// A phone's message that was sent at most this long ago is filed in the inbox under its own
/// time. An older one (the phone was away) would land below the mail that the agent has
/// read, where the agent does not look, so it is filed under the time of its delivery.
const OWN_TIME_MS: u64 = 120_000;
/// The key in `delivered_json` that holds, for each side, the delivery time chosen for one
/// message before that message is put in the inbox. It is no side, so no phone reads it.
const PENDING: &str = "_pending";
/// How many message numbers below `delivered_json[side]` may stay under `_skipped`, so that
/// `delivered_json` remains bounded while covering both the phone and page conversation windows.
const SKIPPED_KEEP: u64 = 512;

/// What changed in the chat database since the last look.
#[derive(Default)]
pub(super) struct Seen {
    /// Phone threads: agent and side.
    pub phones: HashSet<(String, String)>,
    /// A card or project.
    pub boards: bool,
    /// Mail that belongs to a change of a card or project and may still have to be moved.
    pub mail: bool,
}

impl Bridge {
    /// What was written since the last look, from the chat database's change list.
    /// At the first look, after a gap in the list and when `all` is set, every phone thread
    /// that exists: the thread keys are listed, so nothing depends on where the list starts.
    pub(super) async fn phone_changes(
        &self,
        st: &mut State,
        all: bool,
    ) -> Result<Seen, LastDbError> {
        let mut schemas = vec![SCHEMA_CHAT_THREAD, SCHEMA_CHAT_MESSAGE];
        // Without a database of its own the company's change list has these.
        if self.boards {
            schemas.extend([SCHEMA_CARD, SCHEMA_PROJECT, SCHEMA_COMM_MESSAGE]);
        }
        let limit = if st.cursor.is_some() { 500 } else { 1 };
        let reply = self
            .db
            .changes(st.cursor.unwrap_or(0), Some(&schemas), limit)
            .await?;
        let mut seen = Seen::default();
        if all || st.cursor.is_none() || reply.gap {
            // The head was read before the keys, so a write between the two is seen twice
            // and never missed.
            for key in self.db.list_all_keys(SCHEMA_CHAT_THREAD).await? {
                if let Some(side) = key.range.as_deref().and_then(phone_side) {
                    seen.phones.insert((key.hash, side.to_string()));
                }
            }
            st.cursor = Some(reply.head);
            seen.boards = self.boards;
            seen.mail = self.boards;
            return Ok(seen);
        }
        for change in &reply.changes {
            match change.schema.as_str() {
                SCHEMA_CARD | SCHEMA_PROJECT => {
                    seen.boards = true;
                    continue;
                }
                SCHEMA_COMM_MESSAGE => {
                    seen.mail |= !change.deleted;
                    continue;
                }
                _ if change.deleted => continue,
                _ => {}
            }
            if let (Some(agent), Some(side)) = (
                &change.key.hash,
                change.key.range.as_deref().and_then(phone_side),
            ) {
                seen.phones.insert((agent.clone(), side.to_string()));
            }
        }
        st.cursor = Some(reply.through);
        Ok(seen)
    }

    /// Put each valid message of a phone's side that is above `delivered_json[side]` in the
    /// agent's inbox, wake the agent when at least one valid message arrived, and raise
    /// `delivered_json` while recording any invalid messages passed over under `_skipped`.
    ///
    /// Exactly once: the CommMessage key comes from a time and the message's id, and the
    /// write is a create. After a stop between the inbox write and the raise, the same
    /// messages are tried again with the same time, and each create is refused as a conflict.
    /// The time is the message's own while that is recent. Otherwise it is a delivery time,
    /// which is written to `delivered_json` under `_pending` before the inbox write, so a
    /// later try finds it there. A message that was filed under its own time and is not
    /// recent any more at the next try is found by that key first.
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
        let agent_thread = rows.next().flatten();
        let mut delivered = agent_thread
            .as_ref()
            .map_or(0, |r| delivered_of(&r.record, side));
        let mut pending = agent_thread.and_then(|r| pending_of(&r.record, side));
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
        let mut left = record.state == LEFT;
        // The newest delivery time of this pass, so that late messages keep their order.
        let mut filed_last = 0;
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
            let mut new_skipped = Vec::new();
            // A message is in the inbox that the agent has not been woken for.
            let mut waits = false;
            for row in self.db.read_keys(&keys).await? {
                // The thread arrived before this message. The message's own write is a
                // change, which brings the bridge back here.
                let Some(row) = row else { break };
                let n = reached + 1;
                let attached = match row.inline_file.as_ref() {
                    Some(inline) => match decode_inline_file(inline) {
                        Some(file) => Some(file),
                        None => {
                            eprintln!(
                                "lastcorp: chat: message {n} of {side} to {agent} has an invalid inline file; passed over"
                            );
                            new_skipped.push(n);
                            reached = n;
                            continue;
                        }
                    },
                    None => None,
                };
                let Some(mut mail) = phone_mail(&row.record, attached.is_some()) else {
                    eprintln!(
                        "lastcorp: chat: message {n} of {side} to {agent} is not valid; passed over"
                    );
                    new_skipped.push(n);
                    reached = n;
                    continue;
                };
                if let Some(photo) = attached {
                    let name = image_filename(
                        photo.name.as_deref(),
                        &mail.body,
                        photo.media_type.as_deref(),
                    );
                    let doc = crate::files::Document {
                        name: name.clone(),
                        agent: crate::company::OWNER.to_owned(),
                        size: photo.bytes.len(),
                        sha256: format!("{:x}", Sha256::digest(&photo.bytes)),
                    };
                    ensure_image_link(&mut mail, &doc);
                    if mail.body.len() > OWNER_MAIL_BYTES || mail.subject.len() > OWNER_MAIL_BYTES {
                        eprintln!(
                            "lastcorp: chat: message {n} of {side} to {agent} exceeds mail limit; passed over"
                        );
                        new_skipped.push(n);
                        reached = n;
                        continue;
                    }
                    crate::files::save(&rt.db, crate::company::OWNER, &name, &photo.bytes).await?;
                    self.note_files();
                }
                let now = now_epoch_ms();
                let filed_ms = match pending {
                    Some((of, at)) if of == n => at,
                    _ if mail.sent_ms <= now && now - mail.sent_ms <= OWN_TIME_MS => mail.sent_ms,
                    // Put there under its own time before a stop, when that time was recent.
                    _ if company::owner_mail_filed(&rt.db, agent, &mail.id, mail.sent_ms)
                        .await? =>
                    {
                        waits = true;
                        reached = n;
                        continue;
                    }
                    _ => {
                        let at = now.max(filed_last + 1);
                        // This write also raises the number to the messages before this one.
                        if waits {
                            wake(rt, agent, &mut left).await?;
                        }
                        self.mark_delivered(agent, side, reached, Some((n, at)), &new_skipped)
                            .await?;
                        pending = Some((n, at));
                        at
                    }
                };
                filed_last = filed_last.max(filed_ms);
                company::deliver_from_owner(
                    &rt.db,
                    agent,
                    &mail.id,
                    &mail.sent_at,
                    filed_ms,
                    &mail.subject,
                    &mail.body,
                )
                .await?;
                waits = true;
                reached = n;
            }
            if reached == delivered {
                break;
            }
            delivered = reached;
            if waits {
                wake(rt, agent, &mut left).await?;
            }
            self.mark_delivered(agent, side, delivered, None, &new_skipped)
                .await?;
            if delivered < upto {
                break;
            }
        }
        Ok(())
    }

    /// Write `delivered_json[side]`, under `_pending` the delivery time `at` chosen for
    /// message `n` of the side (or nothing when all reached messages are handled), and under
    /// `_skipped` the recent invalid message numbers of the side at or below `delivered`.
    async fn mark_delivered(
        &self,
        agent: &str,
        side: &str,
        delivered: u64,
        pending: Option<(u64, u64)>,
        new_skipped: &[u64],
    ) -> Result<(), LastDbError> {
        self.update_agent_thread(agent, |thread| {
            let mut map = thread
                .get("delivered_json")
                .and_then(Value::as_str)
                .and_then(|stored| serde_json::from_str::<Value>(stored).ok())
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            map[side] = json!(delivered);
            let mut waiting = map[PENDING].as_object().cloned().unwrap_or_default();
            match pending {
                Some((n, at)) => {
                    let entry = json!({"n": n, "at": format_rfc3339_millis(at)});
                    waiting.insert(side.to_string(), entry);
                }
                None => {
                    waiting.remove(side);
                }
            }
            let mut skipped = map[SKIPPED_KEY].as_object().cloned().unwrap_or_default();
            let floor = delivered.saturating_sub(SKIPPED_KEEP);
            let mut nums: Vec<u64> = skipped
                .get(side)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_u64)
                .chain(new_skipped.iter().copied())
                .filter(|&num| num > 0 && num <= delivered && num > floor)
                .collect();
            nums.sort_unstable();
            nums.dedup();
            if nums.is_empty() {
                skipped.remove(side);
            } else {
                skipped.insert(side.to_string(), json!(nums));
            }
            if let Some(fields) = map.as_object_mut() {
                if waiting.is_empty() {
                    fields.remove(PENDING);
                } else {
                    fields.insert(PENDING.into(), Value::Object(waiting));
                }
                if skipped.is_empty() {
                    fields.remove(SKIPPED_KEY);
                } else {
                    fields.insert(SKIPPED_KEY.into(), Value::Object(skipped));
                }
            }
            thread.insert("delivered_json".into(), json!(map.to_string()));
        })
        .await
    }
}

/// The message number and the delivery time that a side `a` thread holds for `side`.
fn pending_of(record: &Value, side: &str) -> Option<(u64, u64)> {
    let map: Value = serde_json::from_str(record["delivered_json"].as_str()?).ok()?;
    let entry = &map[PENDING][side];
    Some((
        entry["n"].as_u64()?,
        parse_rfc3339_millis(entry["at"].as_str()?)?,
    ))
}

/// A valid message is in the agent's inbox. As on the owner's page, that brings an agent
/// that left back to work; then the agent is woken.
async fn wake(rt: &Runtime, agent: &str, left: &mut bool) -> Result<(), LastDbError> {
    if *left {
        company::update_agent(&rt.db, agent, |a| {
            if a.state == LEFT {
                a.state = RESTING.into();
                a.result = None;
            }
            Ok(())
        })
        .await?;
        *left = false;
    }
    rt.nudge(Some(agent));
    Ok(())
}

/// One phone message as mail from the owner.
struct PhoneMail {
    id: String,
    sent_at: String,
    sent_ms: u64,
    subject: String,
    body: String,
}

/// The mail of one phone message. None for a message that cannot be mail (no phone id, no
/// valid time, no text, or more text than the owner's page takes): the caller logs it and
/// passes it over, so that it does not hold back the messages after it.
fn phone_mail(record: &Value, has_inline_file: bool) -> Option<PhoneMail> {
    let (id, sent_at, body, subject) = (
        text(record, "msg_id"),
        text(record, "sent_at"),
        text(record, "body"),
        text(record, "subject"),
    );
    let sent_ms = parse_rfc3339_millis(&sent_at)?;
    if !is_phone_id(&id)
        || (!has_inline_file && body.trim().is_empty())
        || body.len() > OWNER_MAIL_BYTES
        || subject.len() > OWNER_MAIL_BYTES
    {
        return None;
    }
    let subject = if subject.trim().is_empty() {
        body.chars().take(80).collect()
    } else {
        subject
    };
    Some(PhoneMail {
        id,
        sent_at,
        sent_ms,
        subject,
        body,
    })
}

const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif"];

struct DecodedInlineFile {
    name: Option<String>,
    media_type: Option<String>,
    bytes: Vec<u8>,
}

fn decode_inline_file(file: &InlineFileInfo) -> Option<DecodedInlineFile> {
    let bytes = STANDARD.decode(&file.data).ok()?;
    if bytes.is_empty()
        || bytes.len() > MAX_INLINE_FILE_BYTES
        || file.size != bytes.len() as u64
        || format!("{:x}", Sha256::digest(&bytes)) != file.blob_id
    {
        return None;
    }
    Some(DecodedInlineFile {
        name: file.name.clone(),
        media_type: file.media_type.clone(),
        bytes,
    })
}

fn markdown_image_name(body: &str) -> Option<&str> {
    let end = body.find("](/files/")?;
    let before = &body[..end];
    let start = before.rfind('[')?;
    let label = before[start + 1..].trim();
    (!label.is_empty() && !label.contains('\n') && !label.contains('\r')).then_some(label)
}

fn extension_for_media_type(media_type: Option<&str>) -> &'static str {
    match media_type
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "image/avif" => "avif",
        _ => "jpg",
    }
}

fn image_filename(inline_name: Option<&str>, body: &str, media_type: Option<&str>) -> String {
    let raw = inline_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| markdown_image_name(body))
        .unwrap_or("photo.jpg");
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        if matches!(ch, '/' | '\\' | ':' | '[' | ']' | '(' | ')' | '`') {
            cleaned.push('-');
        } else {
            cleaned.push(ch);
        }
    }
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    let (raw_stem, ext) = match trimmed.rsplit_once('.') {
        Some((stem, candidate))
            if IMAGE_EXTENSIONS
                .iter()
                .any(|known| candidate.eq_ignore_ascii_case(known)) =>
        {
            (stem.trim(), candidate.to_ascii_lowercase())
        }
        _ => (trimmed, extension_for_media_type(media_type).to_owned()),
    };
    let mut stem = if raw_stem.is_empty() {
        "photo".to_owned()
    } else {
        raw_stem.to_owned()
    };
    while stem.len() > 180 {
        stem.pop();
    }
    let stem = stem.trim().trim_start_matches('.');
    let stem = if stem.is_empty() { "photo" } else { stem };
    format!("{stem}.{ext}")
}

fn ensure_image_link(mail: &mut PhoneMail, doc: &crate::files::Document) {
    let target = format!("/files/{}", doc.id());
    if !mail.body.contains(&target) {
        let label = doc.name.replace(['[', ']', '(', ')', '\\', '`'], "_");
        let link = format!("![{label}]({target})");
        if mail.body.trim().is_empty() {
            mail.body = link;
        } else {
            mail.body = format!("{}\n\n{link}", mail.body.trim_end());
        }
    }
    if mail.subject.trim().is_empty() {
        mail.subject = mail.body.chars().take(80).collect();
    }
}
