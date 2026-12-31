//! Employee Board snapshots for the phone's separate chat database.
//!
//! Reader contract: exact key (employee id, `board`) in `lastcorp/ChatBoard`.
//! `board_json` is a JSON object with the same `cards`, `awaited`, and `projects`
//! fields as GET /api/boards/{id}; `updated_at` is an RFC 3339 UTC string.
//! A missing record means no snapshot has been published, not an empty board.
//! Departed employees are removed during reconciliation. Only the Mac publishes
//! authoritative records; phone edits are repaired on a subsequent reconciliation.
//!
//! Publication is dormant until ChatBoard is declared in the app manifest and
//! made available to the chat database and phone share. That integration is held
//! separately; never treat a missing schema as a successful publication.
use super::{Bridge, RETRY};
use crate::company::LEFT;
use crate::lastdb::LastDbError;
use crate::schemas::{self, SCHEMA_CHAT_BOARD};
use crate::shifts::Runtime;
use crate::time_util::{format_rfc3339_secs, now_rfc3339, parse_rfc3339_secs};
use crate::{board, project};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use tokio::time::Instant;

const RANGE: &str = "board";

#[derive(Default)]
pub(super) struct Publisher {
    due: bool,
    started: bool,
    pending: VecDeque<String>,
    retries: HashMap<String, Instant>,
    reconcile_at: Option<Instant>,
    retry_at: Option<Instant>,
    logged: String,
}

impl Publisher {
    pub(super) async fn step(&mut self, bridge: &Bridge, rt: &Runtime, changed: bool) {
        if !bridge.db.is_separate_from(&rt.db)
            || !schemas::all()
                .iter()
                .any(|schema| schema["name"] == "ChatBoard")
        {
            return;
        }
        self.due |=
            changed || !self.started || self.reconcile_at.is_some_and(|at| Instant::now() >= at);
        self.started = true;
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        if self.due {
            match self.enqueue(bridge, rt).await {
                Ok(()) => {
                    self.retry_at = None;
                    self.logged.clear();
                }
                Err(e) => {
                    self.retry_at = Some(Instant::now() + RETRY);
                    self.log_error(&e);
                    return;
                }
            }
        }
        let Some(id) = self.pending.pop_front() else {
            return;
        };
        if self.retries.get(&id).is_some_and(|at| Instant::now() < *at) {
            self.pending.push_back(id);
            return;
        }
        match self.publish_one(bridge, rt, &id).await {
            Ok(()) => {
                self.retries.remove(&id);
            }
            Err(e) => {
                self.retries.insert(id.clone(), Instant::now() + RETRY);
                self.pending.push_back(id);
                self.log_error(&e);
            }
        }
    }

    fn log_error(&mut self, e: &LastDbError) {
        let line = format!("lastcorp: chat: board: {}: {}", e.code, e.message);
        if self.logged != line {
            eprintln!("{line}");
            self.logged = line;
        }
    }

    async fn enqueue(&mut self, bridge: &Bridge, rt: &Runtime) -> Result<(), LastDbError> {
        let agents = rt.roster_snapshot().await?;
        let mut ids: HashSet<String> = agents
            .iter()
            .filter(|a| a.state != LEFT && a.is_employee())
            .map(|a| a.id.clone())
            .collect();
        ids.extend(
            bridge
                .db
                .list_all_keys(SCHEMA_CHAT_BOARD)
                .await?
                .into_iter()
                .filter(|key| key.range.as_deref() == Some(RANGE))
                .map(|key| key.hash),
        );
        let queued: HashSet<String> = self.pending.iter().cloned().collect();
        self.pending.extend(ids.difference(&queued).cloned());
        self.due = false;
        self.reconcile_at = Some(Instant::now() + RETRY);
        Ok(())
    }

    async fn publish_one(
        &mut self,
        bridge: &Bridge,
        rt: &Runtime,
        id: &str,
    ) -> Result<(), LastDbError> {
        // Recheck eligibility at the time of processing, including queued departures.
        let agents = rt.roster_snapshot().await?;
        if !agents
            .iter()
            .any(|a| a.id == id && a.state != LEFT && a.is_employee())
        {
            if let Some(row) = bridge
                .db
                .read_one(SCHEMA_CHAT_BOARD, id, Some(RANGE))
                .await?
            {
                bridge.db.delete_records(SCHEMA_CHAT_BOARD, &[row]).await?;
            }
            return Ok(());
        }
        let (agents, mut cards, projects) = tokio::try_join!(
            rt.roster_snapshot(),
            board::one(&rt.db, id, board::DONE_SHOWN),
            project::one(&rt.db, id, project::DONE_SHOWN),
        )?;
        let done = board::finished_of(&rt.db, &projects).await?;
        let newest: HashSet<String> = cards.iter().map(|c| c.card_id.clone()).collect();
        cards.extend(
            done.iter()
                .filter(|c| !newest.contains(&c.card_id))
                .cloned(),
        );
        let (wait_cards, wait_projects) = board::awaited(&rt.db, &cards).await?;
        let views: Vec<Value> = cards
            .iter()
            .map(|c| board::view_with_wait(c, &agents, &wait_cards, &wait_projects))
            .collect();
        let board_json = json!({"cards": views,
            "awaited": {"cards": wait_cards, "projects": wait_projects},
            "projects": project::views_with_progress(&projects, &done)})
        .to_string();
        let row = bridge
            .db
            .read_one(SCHEMA_CHAT_BOARD, id, Some(RANGE))
            .await?;
        let current = row.as_ref().is_some_and(|r| {
            let updated_at = r.record["updated_at"].as_str().unwrap_or("");
            super::records::text(&r.record, "board_json") == board_json
                && parse_rfc3339_secs(updated_at)
                    .is_some_and(|seconds| format_rfc3339_secs(seconds) == updated_at)
        });
        if !current {
            let record = json!({"board_json": board_json, "updated_at": now_rfc3339()});
            bridge
                .db
                .upsert_with(SCHEMA_CHAT_BOARD, id, Some(RANGE), |_| record.clone())
                .await?;
        }
        Ok(())
    }
}
