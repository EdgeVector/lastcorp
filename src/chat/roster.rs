//! The roster, and each agent's state and summary on its side `a` thread.
use super::records::{text, thread_fields, ROSTER_RANGE, SIDE_AGENT};
use super::{Bridge, Roster, State, Status};
use crate::company::{self, Agent, LEFT, WORKING};
use crate::lastdb::mutation::Fields;
use crate::lastdb::LastDbError;
use crate::live::Live;
use crate::schemas::{SCHEMA_CHAT_ROSTER, SCHEMA_CHAT_THREAD};
use crate::time_util::{format_rfc3339_millis, now_epoch_ms, now_rfc3339};
use serde_json::{json, Value};
use std::collections::HashSet;

impl Status {
    /// Set these values on a side `a` thread, with the time they were seen.
    pub(super) fn put(&self, thread: &mut Fields) {
        thread.insert("state".into(), json!(self.state));
        thread.insert("summary".into(), json!(self.summary));
        // Absent until the agent has written one.
        if !self.headline.is_empty() {
            thread.insert("headline".into(), json!(self.headline));
        }
        let seen = format_rfc3339_millis(now_epoch_ms());
        thread.insert("active_at".into(), json!(seen));
    }
}

/// The state word, the summary and the headline that an agent's side `a` thread shows.
pub(super) fn status_of(agent: &Agent) -> Status {
    selected_status(agent, None)
}

fn selected_status(agent: &Agent, live: Option<&Live>) -> Status {
    let persisted = if agent.summary.trim().is_empty() {
        &agent.headline
    } else {
        &agent.summary
    };
    let summary = live
        .filter(|_| agent.state == WORKING)
        .and_then(|live| live.response(&agent.id))
        .unwrap_or_else(|| persisted.clone());
    Status {
        state: agent.state.clone(),
        summary: summary.chars().take(500).collect(),
        headline: agent.headline.chars().take(90).collect(),
    }
}

impl Bridge {
    /// Write the roster when its agents changed or `side` is new on it.
    pub(super) async fn sync_roster(
        &self,
        st: &mut State,
        side: Option<&str>,
    ) -> Result<(), LastDbError> {
        if st.roster.is_none() {
            let row = self
                .db
                .read_one(SCHEMA_CHAT_ROSTER, company::COMPANY, Some(ROSTER_RANGE))
                .await?;
            st.roster = Some(match row {
                Some(row) => Roster {
                    stored: true,
                    agents_json: text(&row.record, "agents_json"),
                    sides: serde_json::from_str(&text(&row.record, "sides_json"))
                        .unwrap_or_default(),
                },
                None => Roster::default(),
            });
        }
        let Some(roster) = &st.roster else {
            return Ok(());
        };
        let agents_json = match &st.agents {
            Some(agents) => {
                // Two agents never show the same short name: the later one goes without.
                let mut taken = HashSet::new();
                let present = agents.iter().filter(|a| a.state != LEFT);
                json!(present
                    .map(|a| {
                        let mut entry =
                            json!({"id": a.id, "name": a.name, "is_employee": a.is_employee()});
                        if !a.short_name.is_empty() && taken.insert(a.short_name.to_lowercase()) {
                            entry["short"] = json!(a.short_name);
                        }
                        entry
                    })
                    .collect::<Vec<_>>())
                .to_string()
            }
            None if roster.stored => roster.agents_json.clone(),
            None => "[]".to_string(),
        };
        let mut sides = roster.sides.clone();
        if let Some(side) = side.filter(|side| !sides.iter().any(|s| s == side)) {
            sides.push(side.to_string());
        }
        if roster.stored && agents_json == roster.agents_json && sides == roster.sides {
            return Ok(());
        }
        let record = json!({"agents_json": agents_json, "sides_json": json!(sides).to_string(),
            "updated_at": now_rfc3339()});
        self.db
            .upsert_with(
                SCHEMA_CHAT_ROSTER,
                company::COMPANY,
                Some(ROSTER_RANGE),
                |_| record.clone(),
            )
            .await?;
        st.roster = Some(Roster {
            stored: true,
            agents_json,
            sides,
        });
        Ok(())
    }

    /// Bring the roster and each agent's status on its side `a` thread up to the listed
    /// agents. Only a value that differs from the stored one is written.
    pub(super) async fn sync_status(&self, live: &Live, st: &mut State) -> Result<(), LastDbError> {
        self.sync_roster(st, None).await?;
        let stale: Vec<(String, Status)> = st
            .agents
            .as_deref()
            .into_iter()
            .flatten()
            .map(|a| (a.id.clone(), selected_status(a, Some(live))))
            .filter(|(id, want)| st.status.get(id) != Some(want))
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        let keys: Vec<(&str, &str, Option<&str>)> = stale
            .iter()
            .map(|(id, _)| (SCHEMA_CHAT_THREAD, id.as_str(), Some(SIDE_AGENT)))
            .collect();
        let rows = self.db.read_keys(&keys).await?;
        for ((id, want), row) in stale.into_iter().zip(rows) {
            let differs = match &row {
                Some(row) => {
                    let stored = Status {
                        state: text(&row.record, "state"),
                        summary: text(&row.record, "summary"),
                        headline: text(&row.record, "headline"),
                    };
                    stored != want
                }
                // An agent that left and never talked with the owner needs no thread.
                None => want.state != LEFT,
            };
            if differs {
                // A thread with no change keeps the time it has.
                self.update_agent_thread(&id, |thread| want.put(thread))
                    .await?;
            }
            st.status.insert(id, want);
        }
        Ok(())
    }

    /// Read, change and write an agent's side `a` thread.
    pub(super) async fn update_agent_thread(
        &self,
        agent: &str,
        change: impl Fn(&mut Fields),
    ) -> Result<(), LastDbError> {
        self.db
            .upsert_with(SCHEMA_CHAT_THREAD, agent, Some(SIDE_AGENT), |stored| {
                let mut thread = thread_fields(stored.map(|r| &r.record), agent, SIDE_AGENT);
                change(&mut thread);
                thread.insert("updated_at".into(), json!(now_rfc3339()));
                Value::Object(thread)
            })
            .await
            .map(|_| ())
    }
}
