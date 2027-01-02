//! The waker and agent-mutating handlers maintain the cached roster after startup.
//! HTTP requests, tool calls and the chat bridge take a snapshot without waiting
//! for change reads or database writes.
use super::{company, Agent, LastDbError, Mutex, Runtime, LEFT, WORKING};
use crate::schemas::{
    SCHEMA_AGENT_DOC, SCHEMA_CARD, SCHEMA_COMM_MESSAGE, SCHEMA_PROJECT, SCHEMA_PROVIDER_CREDIT,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const SCHEMAS: [&str; 5] = [
    SCHEMA_COMM_MESSAGE,
    SCHEMA_AGENT_DOC,
    SCHEMA_CARD,
    SCHEMA_PROJECT,
    SCHEMA_PROVIDER_CREDIT,
];

type Cursor = Option<(String, u64)>;

pub(super) struct Roster {
    all: Arc<Vec<Agent>>,
    present: Arc<Vec<Agent>>,
    index: HashMap<String, usize>,
    cursor: Cursor,
    first_tick: bool,
}

impl Roster {
    fn new(agents: Vec<Agent>, cursor: Cursor) -> Self {
        let present = agents.iter().filter(|a| a.state != LEFT).cloned().collect();
        let index = agents
            .iter()
            .enumerate()
            .map(|(i, a)| (a.id.clone(), i))
            .collect();
        Self {
            all: Arc::new(agents),
            present: Arc::new(present),
            index,
            cursor,
            first_tick: false,
        }
    }

    fn get(&self, id: &str) -> Option<&Agent> {
        self.index.get(id).map(|&i| &self.all[i])
    }

    /// Count helpers under their nearest employee even if an intermediate worker
    /// left. The bound protects the waker from a malformed parent cycle.
    fn employee_of(&self, worker: &Agent) -> String {
        let mut above = worker.parent.as_deref();
        for _ in 0..self.all.len() {
            let Some(a) = above.and_then(|id| self.get(id)) else {
                break;
            };
            if a.is_employee() {
                return a.id.clone();
            }
            above = a.parent.as_deref();
        }
        String::new()
    }
}

impl Runtime {
    async fn roster(&self) -> Result<&Mutex<Roster>, LastDbError> {
        self.roster
            .get_or_try_init(|| async {
                // Capture the head before paging. A racing write can be seen
                // twice, but never skipped. A failed seed remains retryable.
                let head = self
                    .db
                    .changes(0, Some(&SCHEMAS), 0)
                    .await
                    .ok()
                    .map(|r| (r.id, r.head));
                let mut roster = Roster::new(company::list_agents(&self.db).await?, head);
                roster.first_tick = true;
                Ok(Mutex::new(roster))
            })
            .await
    }

    /// Creation order, including history for explicit requests and ancestry.
    pub async fn roster_snapshot(&self) -> Result<Arc<Vec<Agent>>, LastDbError> {
        Ok(self.roster().await?.lock().await.all.clone())
    }

    /// The default sidebar and the number left out of this exact snapshot.
    pub async fn active_roster(&self) -> Result<(Arc<Vec<Agent>>, usize), LastDbError> {
        let roster = self.roster().await?.lock().await;
        Ok((
            roster.present.clone(),
            roster.all.len() - roster.present.len(),
        ))
    }

    pub(super) async fn scheduled_agents(
        &self,
        running: &HashSet<String>,
    ) -> Result<Vec<Agent>, LastDbError> {
        let roster = self.roster().await?.lock().await;
        let mut agents = roster.present.as_ref().clone();
        // A stopped agent with a running turn must still get its cancellation.
        agents.extend(
            running
                .iter()
                .filter_map(|id| roster.get(id))
                .filter(|a| a.state == LEFT)
                .cloned(),
        );
        Ok(agents)
    }

    /// Employees get a place first, then workers of whoever has the fewest
    /// running, so one employee with many workers cannot hold up the others.
    pub(super) async fn take_turns(
        &self,
        agents: &mut [Agent],
        running: &HashSet<String>,
    ) -> Result<(), LastDbError> {
        let roster = self.roster().await?.lock().await;
        let mut ahead: HashMap<String, usize> = HashMap::new();
        let mut place: HashMap<String, usize> = HashMap::new();
        for waits in [false, true] {
            for a in agents.iter().filter(|a| !a.is_employee()) {
                if running.contains(&a.id) == waits || waits && a.state != WORKING {
                    continue;
                }
                let n = ahead.entry(roster.employee_of(a)).or_default();
                *n += 1;
                if waits {
                    place.insert(a.id.clone(), *n);
                }
            }
        }
        drop(roster);
        agents.sort_by_key(|a| (!a.is_employee(), place.get(&a.id).copied().unwrap_or(0)));
        Ok(())
    }

    /// A card or project that something still wrote in the company's database after the boards
    /// moved. What fails is tried again at every tick until it is done.
    async fn adopt_boards(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        if !self.board_strays.swap(false, SeqCst) {
            return;
        }
        if let Err(e) = crate::board_store::adopt(&self.db).await {
            self.board_strays.store(true, SeqCst);
            eprintln!("lastcorp: boards: {}: {}", e.code, e.message);
        }
    }

    fn invalidate_all(&self) {
        self.sidebar.invalidate_boards();
        self.sidebar.invalidate_mail();
        self.chat.note_all();
    }

    /// Keep all database reads outside the publication lock. The full and active
    /// lists become visible together, before the bridge is told to use them.
    async fn replace_agents(
        &self,
        ids: &HashSet<&str>,
        updated: Vec<Agent>,
        cursor: Option<Cursor>,
    ) -> Result<(), LastDbError> {
        let cache = self.roster().await?;
        {
            let mut guard = cache.lock().await;
            let preserve_newer = cursor.is_none();
            let next_cursor = cursor.unwrap_or_else(|| guard.cursor.clone());
            let mut all: Vec<_> = guard
                .all
                .iter()
                .filter(|a| !ids.contains(a.id.as_str()))
                .cloned()
                .collect();
            let mut replacements: HashMap<String, Agent> = HashMap::with_capacity(updated.len());
            for u in updated {
                let candidate = match guard.get(&u.id) {
                    Some(existing) if preserve_newer && existing.updated_at > u.updated_at => {
                        existing.clone()
                    }
                    _ => u,
                };
                match replacements.get(&candidate.id) {
                    Some(prev) if preserve_newer && prev.updated_at > candidate.updated_at => {}
                    _ => {
                        replacements.insert(candidate.id.clone(), candidate);
                    }
                }
            }
            all.extend(replacements.into_values());
            // The initial scan resolves equal creation times in primary key order.
            all.sort_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.id.cmp(&b.id))
            });
            *guard = Roster::new(all, next_cursor);
        }
        self.chat.note_agents();
        Ok(())
    }

    /// Reflect successful agent writes immediately. Keep the cursor so writes
    /// concurrent with these changes are also read on the next tick.
    pub(crate) async fn publish_agents(&self, updated: &[Agent]) -> Result<(), LastDbError> {
        if !updated.is_empty() {
            let ids = updated.iter().map(|a| a.id.as_str()).collect();
            self.replace_agents(&ids, updated.to_vec(), None).await?;
        }
        Ok(())
    }

    pub(super) async fn publish_alarms(&self, updated: &[Agent]) -> Result<(), LastDbError> {
        self.publish_agents(updated).await
    }

    /// Return true when the waker must check every inbox. Advance through a
    /// page only after its agent reads succeed so the next tick can retry it.
    pub(super) async fn read_own_changes(&self) -> Result<bool, LastDbError> {
        self.adopt_boards().await;
        let cache = self.roster().await?;
        let cursor = {
            let mut roster = cache.lock().await;
            if std::mem::take(&mut roster.first_tick) {
                drop(roster);
                self.invalidate_all();
                return Ok(true);
            }
            roster.cursor.clone()
        };
        let after = cursor.as_ref().map_or(0, |(_, seq)| *seq);
        let result = self.db.changes(after, Some(&SCHEMAS), 500).await;
        let reply = match result {
            Ok(reply) if !reply.gap && cursor.as_ref().is_some_and(|(id, _)| id == &reply.id) => {
                reply
            }
            other => {
                self.router.observe_providers(None);
                let head = other.ok().map(|r| (r.id, r.head));
                self.board_strays
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.sidebar.invalidate_boards();
                self.sidebar.invalidate_mail();
                let next = Roster::new(company::list_agents(&self.db).await?, head);
                *cache.lock().await = next;
                self.chat.note_all();
                return Ok(true);
            }
        };
        self.router.observe_providers(Some(&reply));
        let mut ids = HashSet::new();
        let mut reload = false;
        let mut mail = false;
        let mut boards = false;
        for change in &reply.changes {
            let (hash, range) = (change.key.hash.as_deref(), change.key.range.as_deref());
            match change.schema.as_str() {
                SCHEMA_AGENT_DOC if company::may_be_agent_key(hash, range) => {
                    match (
                        hash,
                        range.and_then(|key| key.strip_prefix(company::AGENT_PREFIX)),
                    ) {
                        (Some(company::COMPANY), Some(id)) if !id.is_empty() => {
                            ids.insert(id);
                        }
                        _ => reload = true,
                    }
                }
                SCHEMA_COMM_MESSAGE => mail |= hash.is_none_or(|h| h == company::OWNER),
                SCHEMA_CARD | SCHEMA_PROJECT => boards = true,
                _ => {}
            }
        }
        if mail {
            self.sidebar.invalidate_mail();
        }
        if boards {
            self.board_strays
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.sidebar.invalidate_boards();
        }
        let next_cursor = Some((reply.id, reply.through));
        if reload {
            let next = Roster::new(company::list_agents(&self.db).await?, next_cursor);
            *cache.lock().await = next;
            self.chat.note_agents();
        } else if !ids.is_empty() {
            let updated = company::changed_agents(&self.db, &ids).await?;
            self.replace_agents(&ids, updated, Some(next_cursor))
                .await?;
        } else {
            cache.lock().await.cursor = next_cursor;
        }
        let mut dirty = self.dirty.lock().await;
        for change in &reply.changes {
            let (hash, range) = (change.key.hash.as_deref(), change.key.range.as_deref());
            if change.schema == SCHEMA_COMM_MESSAGE {
                if let Some(hash) = hash {
                    dirty.insert(hash.to_owned());
                    if !change.deleted {
                        self.chat.note_mail(hash, range);
                    }
                } else {
                    self.chat.note_all();
                    return Ok(true);
                }
            } else if change.schema == SCHEMA_AGENT_DOC
                && !change.deleted
                && crate::files::is_entry_key(hash, range)
            {
                self.chat.note_files();
            }
        }
        if reply.through < reply.head && reply.through > after {
            self.wake.notify_one();
        }
        Ok(false)
    }
}
