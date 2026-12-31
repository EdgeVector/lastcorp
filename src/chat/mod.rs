//! Owner chat: the conversations between the owner and each agent, as records that the
//! owner's page and a phone both read.
//!
//! Three schemas in the chat database hold them: one roster, one thread record for each side
//! of each conversation, and that side's numbered messages. Every record has one writer. This
//! computer writes the sides `a` (the agent) and `m` (the owner at this computer); a phone
//! writes its own side. Agents still work from their mail, so the bridge keeps the two in
//! step:
//!
//! - mirror: mail from the owner to an agent becomes a side `m` message, and mail from an
//!   agent to the owner a side `a` message, once each;
//! - deliver: a message on a phone's side goes into the agent's inbox as mail from the owner;
//! - the roster, and each agent's status on its side `a` thread, stay current;
//! - the company's newest files are published for a phone, each as one record with the file
//!   attached, with an index record that lists them.
//!
//! The cards and projects are in the same database: see `board_store`. The bridge only tells the
//! page that they changed, and moves mail that a stop left beside them.
//!
//! The bridge runs beside the runtime. An error here is logged and the work is tried again;
//! no agent waits for it.
mod files;
mod mirror;
mod phone;
mod records;
mod roster;
mod talk;

use crate::company::{Agent, LEFT, OWNER};
use crate::lastdb::{LastDbClient, LastDbError};
use crate::shifts::Runtime;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, MutexGuard};
use std::time::Duration;
use tokio::sync::{Mutex, Notify};

/// The newest messages of an inbox that its first mirror reads. This is how far back the
/// history from before the chat records is copied.
const WINDOW: usize = 200;
/// The newest messages of an inbox that a later mirror reads.
const RECENT: usize = 20;
/// Messages in one write. A write is all or nothing, and bodies can be long.
const WRITE_BATCH: usize = 20;
/// Chat messages in one read by key.
const READ_BATCH: u64 = 32;
/// A message can reach its inbox after a newer one of the same thread was mirrored (two
/// senders, two clocks). The search for what is already mirrored goes back this much further.
const LATE_MS: u64 = 600_000;
const TICK: Duration = Duration::from_secs(2);
/// The wait after a pass that failed.
const RETRY: Duration = Duration::from_secs(30);
/// Message ids kept in memory before the set starts again.
const REMEMBERED: usize = 50_000;

pub struct Bridge {
    /// The chat database.
    db: LastDbClient,
    /// It is a database of its own, which also holds the cards and projects.
    boards: bool,
    changed: std::sync::Mutex<Changed>,
    wake: Notify,
    /// Every read-then-write of the bridge holds this, so each record keeps one writer.
    state: Mutex<State>,
    /// The last error line, so that a retry does not print it again.
    logged: std::sync::Mutex<String>,
}

/// What the runtime saw change since the last pass, and what a failed pass left undone.
#[derive(Default)]
struct Changed {
    /// The change list had a gap or could not be read: look at everything.
    all: bool,
    agents: bool,
    /// Written CommMessage keys: inbox and range.
    mail: HashSet<(String, String)>,
    /// Inboxes to read from the newest message.
    inboxes: HashSet<String>,
    /// Phone threads that may hold undelivered messages: agent and side.
    phones: HashSet<(String, String)>,
    /// A file may have been saved.
    files: bool,
}

#[derive(Default)]
struct State {
    /// The agents as last listed, those that left included.
    agents: Option<Arc<Vec<Agent>>>,
    /// Ids of mail that needs no more work: mirrored, or never part of a conversation.
    done: HashSet<String>,
    /// Inboxes whose history was mirrored since this start.
    synced: HashSet<String>,
    roster: Option<Roster>,
    /// What each agent's side `a` thread shows, as last compared.
    status: HashMap<String, Status>,
    /// Where the next read of the chat database's change list starts.
    cursor: Option<u64>,
    /// Mail beside the boards may still have to go to its inbox.
    board_mail: bool,
}

#[derive(PartialEq)]
struct Status {
    state: String,
    summary: String,
    headline: String,
}

#[derive(Default)]
struct Roster {
    stored: bool,
    agents_json: String,
    sides: Vec<String>,
}

impl State {
    fn remember(&mut self, id: String) {
        if self.done.len() >= REMEMBERED {
            self.done.clear();
        }
        self.done.insert(id);
    }
}

impl Bridge {
    pub fn new(db: LastDbClient, boards: bool) -> Self {
        Self {
            db,
            boards,
            changed: Default::default(),
            wake: Notify::new(),
            state: Default::default(),
            logged: Default::default(),
        }
    }

    fn changed(&self) -> MutexGuard<'_, Changed> {
        self.changed.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A CommMessage was written in `inbox`, at `range` when the change names it.
    pub fn note_mail(&self, inbox: &str, range: Option<&str>) {
        let mut changed = self.changed();
        match range {
            Some(range) => changed.mail.insert((inbox.to_string(), range.to_string())),
            None => changed.inboxes.insert(inbox.to_string()),
        };
        drop(changed);
        self.wake.notify_one();
    }

    /// An agent record may have been written.
    pub fn note_agents(&self) {
        self.changed().agents = true;
        self.wake.notify_one();
    }

    /// A file's directory entry was written.
    pub fn note_files(&self) {
        self.changed().files = true;
        self.wake.notify_one();
    }

    /// The runtime lost its place in the change list: every inbox may hold new mail.
    pub fn note_all(&self) {
        self.changed().all = true;
        self.wake.notify_one();
    }

    fn log(&self, what: &str, e: &LastDbError) {
        let line = format!("lastcorp: chat: {what}: {}: {}", e.code, e.message);
        let mut logged = self.logged.lock().unwrap_or_else(|e| e.into_inner());
        if *logged != line {
            eprintln!("{line}");
            *logged = line;
        }
    }

    /// Mirror the newest mail of `inbox` now. The owner's page calls this after a send, so
    /// the message is in the chat records before the page reads them.
    pub async fn mirror(&self, rt: &Runtime, inbox: &str) {
        let mut st = self.state.lock().await;
        if let Err(e) = self.mirror_inbox(rt, &mut st, inbox).await {
            self.log("mirror", &e);
        }
    }

    /// Mirror the history of `inbox` unless that was done since this start. The first pass
    /// leaves out the agents that left; the owner's page asks for one of them here.
    pub async fn backfill(&self, rt: &Runtime, inbox: &str) -> Result<(), LastDbError> {
        let mut st = self.state.lock().await;
        if st.synced.contains(inbox) {
            return Ok(());
        }
        self.mirror_inbox(rt, &mut st, inbox)
            .await
            .inspect_err(|e| self.log("mirror", e))
    }

    async fn pass(&self, rt: &Runtime, changed: &mut Changed) -> Result<(), LastDbError> {
        if changed.all || changed.agents {
            let agents = rt.roster_snapshot().await?;
            let mut st = self.state.lock().await;
            st.agents = Some(agents);
            changed.agents = false;
        }
        // Live responses change in memory without an agent-record notification. Reevaluate on
        // every existing bridge tick; sync_status writes only when the selected values changed.
        {
            let mut st = self.state.lock().await;
            self.sync_status(&rt.live, &mut st).await?;
        }
        if changed.all {
            let mut st = self.state.lock().await;
            st.synced.clear();
            changed.inboxes.insert(OWNER.to_string());
            let present = st
                .agents
                .as_deref()
                .into_iter()
                .flatten()
                .filter(|a| a.state != LEFT);
            changed.inboxes.extend(present.map(|a| a.id.clone()));
        }
        // One thread that fails does not stop the others. What failed stays in `changed`.
        let mut failed = None;
        for inbox in changed.inboxes.iter().cloned().collect::<Vec<_>>() {
            let mut st = self.state.lock().await;
            match self.mirror_inbox(rt, &mut st, &inbox).await {
                Ok(()) => {
                    changed.inboxes.remove(&inbox);
                }
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        if !changed.mail.is_empty() {
            let mut st = self.state.lock().await;
            match self.mirror_keys(rt, &mut st, &changed.mail).await {
                Ok(()) => changed.mail.clear(),
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        {
            let mut st = self.state.lock().await;
            let seen = self.phone_changes(&mut st, changed.all).await?;
            changed.phones.extend(seen.phones);
            changed.all = false;
            if seen.boards {
                rt.sidebar.invalidate_boards();
            }
            st.board_mail |= seen.mail;
            if st.board_mail {
                match crate::board_store::sweep(&rt.db).await {
                    Ok(()) => st.board_mail = false,
                    Err(e) => {
                        failed.get_or_insert(e);
                    }
                }
            }
        }
        for (agent, side) in changed.phones.iter().cloned().collect::<Vec<_>>() {
            let mut st = self.state.lock().await;
            match self.deliver(rt, &mut st, &agent, &side).await {
                Ok(()) => {
                    changed.phones.remove(&(agent, side));
                }
                Err(e) => {
                    failed.get_or_insert(e);
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }
}

/// The bridge's loop: after each change that the runtime reports, and every few seconds for
/// what a phone wrote.
pub async fn run(rt: Arc<Runtime>) {
    let bridge = &rt.chat;
    let mut files = files::Publisher::default();
    loop {
        let mut changed = std::mem::take(&mut *bridge.changed());
        // Read before the pass, which clears `all`.
        let saved = changed.all || changed.files;
        let failed = match bridge.pass(&rt, &mut changed).await {
            Ok(()) => {
                bridge
                    .logged
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                false
            }
            Err(e) => {
                bridge.log("pass", &e);
                // Keep what is not done, with what the runtime reported meanwhile.
                let mut now = bridge.changed();
                now.all |= changed.all;
                now.agents |= changed.agents;
                now.mail.extend(changed.mail);
                now.inboxes.extend(changed.inboxes);
                now.phones.extend(changed.phones);
                true
            }
        };
        // The last step, with its own retry: its failure does not slow mirroring and delivery.
        files.step(bridge, &rt, saved).await;
        if failed {
            tokio::time::sleep(RETRY).await;
        } else {
            tokio::select! {
                _ = bridge.wake.notified() => {}
                _ = tokio::time::sleep(TICK) => {}
            }
        }
    }
}
