//! Employee Board snapshots for the phone's separate chat database.
//!
//! Reader contract: exact key (employee id, `board`) in `lastcorp/ChatBoard`.
//! `board_json` is a JSON object with the same `cards`, `awaited`, and `projects`
//! fields as GET /api/boards/{id}; `updated_at` is an RFC 3339 UTC string.
//! A missing record means no snapshot has been published, not an empty board.
//! The phone should select current employees from the roster, since old snapshots
//! can remain after an employee leaves. Only the Mac publishes these records.
//!
//! Publication is dormant until ChatBoard is declared in the app manifest and
//! made available to the chat database and phone share. That integration is held
//! separately; never treat a missing schema as a successful publication.
use super::{Bridge, RETRY};
use crate::company::LEFT;
use crate::lastdb::LastDbError;
use crate::schemas::{self, SCHEMA_CHAT_BOARD};
use crate::shifts::Runtime;
use crate::time_util::now_rfc3339;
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
    written: HashMap<String, String>,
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
        self.due |= changed || !self.started;
        self.started = true;
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        match self.publish_one(bridge, rt).await {
            Ok(()) => {
                self.retry_at = None;
                self.logged.clear();
            }
            Err(e) => {
                self.retry_at = Some(Instant::now() + RETRY);
                let line = format!("lastcorp: chat: board: {}: {}", e.code, e.message);
                if self.logged != line {
                    eprintln!("{line}");
                    self.logged = line;
                }
            }
        }
    }

    async fn publish_one(&mut self, bridge: &Bridge, rt: &Runtime) -> Result<(), LastDbError> {
        if self.pending.is_empty() && self.due {
            let agents = rt.roster_snapshot().await?;
            self.pending = agents
                .iter()
                .filter(|a| a.state != LEFT && a.is_employee())
                .map(|a| a.id.clone())
                .collect();
            self.due = false;
        }
        let Some(id) = self.pending.front().cloned() else {
            return Ok(());
        };
        let (agents, mut cards, projects) = tokio::try_join!(
            rt.roster_snapshot(),
            board::one(&rt.db, &id, board::DONE_SHOWN),
            project::one(&rt.db, &id, project::DONE_SHOWN),
        )?;
        let done = board::finished_of(&rt.db, &projects).await?;
        let newest: HashSet<String> = cards.iter().map(|c| c.card_id.clone()).collect();
        cards.extend(
            done.iter()
                .filter(|c| !newest.contains(&c.card_id))
                .cloned(),
        );
        let (wait_cards, wait_projects) = board::awaited(&rt.db, &cards).await?;
        let views: Vec<Value> = cards.iter().map(|c| board::view(c, &agents)).collect();
        let board_json = json!({"cards": views,
            "awaited": {"cards": wait_cards, "projects": wait_projects},
            "projects": project::views_with_progress(&projects, &done)})
        .to_string();
        if !self.written.contains_key(&id) {
            let row = bridge
                .db
                .read_one(SCHEMA_CHAT_BOARD, &id, Some(RANGE))
                .await?;
            if let Some(row) = row {
                self.written
                    .insert(id.clone(), super::records::text(&row.record, "board_json"));
            }
        }
        if self.written.get(&id) != Some(&board_json) {
            let record = json!({"board_json": board_json, "updated_at": now_rfc3339()});
            bridge
                .db
                .upsert_with(SCHEMA_CHAT_BOARD, &id, Some(RANGE), |_| record.clone())
                .await?;
            self.written.insert(id, board_json);
        }
        self.pending.pop_front();
        Ok(())
    }
}
