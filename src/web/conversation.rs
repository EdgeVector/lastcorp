//! The Chat tab, independent of the board and the full inspection endpoint.
//! Cursors cover both the company and the (possibly separate) chat database.
use super::{fail, ok, App, TALK};
use crate::company::{self, COMPANY, LEFT, OWNER};
use crate::lastdb::{ChangesReply, LastDbError};
use crate::schemas::{
    SCHEMA_AGENT_DOC, SCHEMA_CHAT_MESSAGE, SCHEMA_CHAT_THREAD, SCHEMA_COMM_MESSAGE,
};
use crate::shifts::Runtime;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
pub(super) struct Params {
    since: Option<String>,
}

pub(super) async fn view(
    State(rt): App,
    Path(id): Path<String>,
    Query(query): Query<Params>,
) -> Response {
    read(&rt, &id, query.since.as_deref())
        .await
        .map(ok)
        .unwrap_or_else(fail)
}

async fn read(rt: &Runtime, id: &str, since: Option<&str>) -> Result<Value, LastDbError> {
    // Take the heads before any records. A racing write may be read twice but cannot
    // disappear between the read and the next poll. A feed failure still allows a read.
    let mut refresh = changes(rt, id, since)
        .await
        .unwrap_or_else(|_| Refresh::all(String::new()));
    if !refresh.agent && !refresh.talk {
        return Ok(json!({"unchanged": true, "token": refresh.token()}));
    }
    let read_agent = async {
        company::read_agent(&rt.db, id)
            .await?
            .filter(|(agent, _)| agent.id == id)
            .map(|(agent, _)| agent)
            .ok_or_else(|| company::error(404, "agent_not_found", format!("No agent {id}")))
    };
    if !refresh.talk {
        let agent = read_agent.await?;
        return Ok(json!({"unchanged": true, "token": refresh.token(), "agent": agent.view()}));
    }
    let (agent, mut sides) = tokio::try_join!(read_agent, rt.chat.sides(id))?;
    // The bridge already mirrors present agents. Only departed agents need on-demand
    // backfill. Reading an active conversation never waits for the bridge writer lock.
    if agent.state == LEFT {
        rt.chat.backfill(rt, id).await?;
        sides = rt.chat.sides(id).await?;
    }
    let (stamp, talk) = rt
        .chat
        .conversation(&rt.db, id, &sides, TALK, refresh.stamp.as_deref())
        .await?;
    refresh.stamp = Some(stamp);
    let mut result = json!({"token": refresh.token(), "agent": agent.view()});
    if let Some(talk) = talk {
        result["talk"] = Value::Array(talk);
    } else {
        result["unchanged"] = json!(true);
    }
    Ok(result)
}

struct Refresh {
    position: String,
    stamp: Option<String>,
    agent: bool,
    talk: bool,
}

impl Refresh {
    fn all(position: String) -> Self {
        Self {
            position,
            stamp: None,
            agent: true,
            talk: true,
        }
    }

    fn token(&self) -> String {
        match &self.stamp {
            Some(stamp) if !self.position.is_empty() => format!("{}.{stamp}", self.position),
            _ => String::new(),
        }
    }
}

fn cursor(since: &str) -> Option<(u64, u64, &str, &str)> {
    let (own, rest) = since.split_once('.')?;
    let (chat, rest) = rest.split_once('.')?;
    let (scope, stamp) = rest.split_once('.')?;
    if stamp.len() != 64 || !stamp.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((own.parse().ok()?, chat.parse().ok()?, scope, stamp))
}

async fn changes(rt: &Runtime, id: &str, since: Option<&str>) -> Result<Refresh, LastDbError> {
    let previous = since.and_then(cursor);
    let (own, chat, scope, stamp) = previous.unwrap_or_default();
    let limit = if previous.is_some() { 500 } else { 0 };
    let db = rt.chat.conversation_db();
    let (first, second);
    let (company, messages) = if db.is_separate_from(&rt.db) {
        (first, second) = tokio::try_join!(
            rt.db
                .changes(own, Some(&[SCHEMA_AGENT_DOC, SCHEMA_COMM_MESSAGE]), limit),
            db.changes(
                chat,
                Some(&[SCHEMA_CHAT_MESSAGE, SCHEMA_CHAT_THREAD]),
                limit
            ),
        )?;
        (&first, &second)
    } else {
        first = rt
            .db
            .changes(
                own,
                Some(&[
                    SCHEMA_AGENT_DOC,
                    SCHEMA_COMM_MESSAGE,
                    SCHEMA_CHAT_MESSAGE,
                    SCHEMA_CHAT_THREAD,
                ]),
                limit,
            )
            .await?;
        (&first, &first)
    };
    let streams = format!("{}.{}.{id}", company.id, messages.id);
    let identity = format!("{:x}", Sha256::digest(streams.as_bytes()));
    let position = format!("{}.{}.{identity}", company.head, messages.head);
    let incomplete = |page: &ChangesReply| page.gap || page.through != page.head;
    if scope != identity || incomplete(company) || incomplete(messages) {
        return Ok(Refresh::all(position));
    }
    let doc = format!("agent/{id}");
    let agent = company.changes.iter().any(|entry| {
        entry.schema == SCHEMA_AGENT_DOC
            && entry.key.hash.as_deref().is_none_or(|hash| hash == COMPANY)
            && entry.key.range.as_deref().is_none_or(|key| key == doc)
    });
    let receipts = company.changes.iter().any(|entry| {
        entry.schema == SCHEMA_COMM_MESSAGE
            && entry
                .key
                .hash
                .as_deref()
                .is_none_or(|hash| hash == id || hash == OWNER)
    });
    let changed = |schema: &str| {
        messages.changes.iter().any(|entry| {
            entry.schema == schema && entry.key.hash.as_deref().is_none_or(|hash| hash == id)
        })
    };
    let bodies = receipts || changed(SCHEMA_CHAT_MESSAGE);
    Ok(Refresh {
        position,
        // A message can arrive after its thread, and a receipt can change without
        // touching a thread. Neither may be hidden by matching counters.
        stamp: (!bodies).then(|| stamp.to_string()),
        agent,
        talk: bodies || changed(SCHEMA_CHAT_THREAD),
    })
}
