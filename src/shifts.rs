//! The company runtime, inside `lastcorp serve`.
//!
//! - The waker turns due alarms and watched data changes into inbox messages.
//! - An agent that is working, or resting with unread mail, gets a turn: one provider run with
//!   its instructions, notes and new mail.
//! - New mail for an agent in a turn interrupts it: the turn stops and a new one starts with all
//!   unread mail. Mail is marked read only when a turn finishes.
//! - A turn ends the agent's shift when the agent called `rest` or `leave`; otherwise it keeps
//!   working and gets the next turn.
//! - Agents call their tools through one local socket; a token names the agent for one turn.
use crate::agent_role::AgentRole;
use crate::company::{self, error, Agent, Alarm, Mail, LEFT, RESTING, WORKING};
use crate::lastdb::{LastDbClient, LastDbError};
use crate::router::AgentRouter as Router;
use crate::time_util::{now_epoch_secs, parse_rfc3339_secs};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Mutex, Notify, Semaphore};

mod roster;

const MAX_WIRE_BYTES: u64 = 64 * 1024;
const MAX_REPLY_BYTES: usize = 256 * 1024;
const WIRE_IO_TIMEOUT: Duration = Duration::from_secs(10);
const TOOL_REPLY_TIMEOUT: Duration = Duration::from_secs(900);
const TICK: Duration = Duration::from_secs(2);
/// Turns in a row that end with neither `rest` nor `leave` and no new mail before the agent
/// is rested and its parent told. This stops a confused agent from spinning; it is not a budget.
const MAX_IDLE_CONTINUES: u32 = 12;
const MAX_STAGED_FILES_PER_TURN: usize = 16;
const MAX_STAGED_BYTES_PER_TURN: usize = 64 * 1024 * 1024;
const MAX_STAGE_CANDIDATES_PER_TURN: usize = 32;

struct StagedAttachment {
    rel_path: String,
    media_type: &'static str,
    size: usize,
    is_image: bool,
}

fn extract_file_ids(text: &str) -> Vec<String> {
    const PREFIX: &str = "/files/";
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = text;
    while let Some(pos) = rest.find(PREFIX) {
        let after = &rest[pos + PREFIX.len()..];
        let valid_hex = after.as_bytes().get(..64).is_some_and(|c| {
            c.iter()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        }) && after
            .as_bytes()
            .get(64)
            .is_none_or(|b| !b.is_ascii_hexdigit());
        if valid_hex {
            let id = &after[..64];
            if seen.insert(id) {
                ids.push(id.to_string());
            }
            rest = &after[64..];
        } else {
            rest = after;
        }
    }
    ids
}

struct Turn {
    cancel: watch::Sender<bool>,
    batch: HashSet<String>,
    /// This turn answers the owner: only the owner or the agent's boss interrupts it.
    for_owner: bool,
    interrupted: bool,
    stopped: bool,
    /// The agent called `leave` in this turn: let the turn finish.
    left_itself: bool,
    token: Option<String>,
    tool_succeeded: bool,
    /// Mail the secretary holds until this turn ends, and since when (epoch seconds).
    held: usize,
    held_since: Option<u64>,
    /// Unread mail the agent read itself with the `mail` tool during this turn: it counts as
    /// delivered, so it is marked read with the turn's own mail and not delivered again.
    seen: Vec<company::Mail>,
}

#[derive(Deserialize)]
struct WireRequest {
    token: String,
    request: ToolRequest,
}

#[derive(Deserialize)]
struct ToolRequest {
    #[serde(default)]
    operation: String,
    #[serde(default)]
    arguments: Value,
}

/// Turns of one agent that could not run, one after the other.
#[derive(Clone, Serialize)]
pub struct Failure {
    pub times: u32,
    pub since: u64,
    pub at: u64,
    pub retry_at: u64,
    pub why: String,
    /// The mail the failed turn had: a message that is not in it is new.
    #[serde(skip)]
    tried: HashSet<String>,
}

/// Failures in a row before the owner hears about it.
const TELL_OWNER_AFTER: u32 = 3;

pub struct Runtime {
    pub db: LastDbClient,
    /// The owner's conversations as chat records, beside the mail.
    pub chat: crate::chat::Bridge,
    /// The phones that hold the chat database, and the code that connects a new one.
    pub phones: crate::phone::Phones,
    pub router: Arc<Router>,
    socket: PathBuf,
    tool_bin: String,
    turns: Mutex<HashMap<String, Turn>>,
    dirty: Mutex<HashSet<String>>,
    continues: Mutex<HashMap<String, u32>>,
    wake: Notify,
    slots: Arc<Semaphore>,
    /// How many of `slots` workers may take; the others are for employees.
    for_workers: usize,
    /// One more slot, only for an agent with new mail from the owner when the others are taken.
    owner_slot: Arc<Semaphore>,
    /// Agents that would start a turn now but found every slot taken.
    waiting: Mutex<HashSet<String>>,
    roster: tokio::sync::OnceCell<Mutex<roster::Roster>>,
    roster_write: Mutex<()>,
    pub sidebar: crate::web::sidebar::Badges,
    /// The old place of the boards may hold a card or project: see `board_store::adopt`.
    board_strays: std::sync::atomic::AtomicBool,
    watch_cursor: Mutex<Option<u64>>,
    /// The secretary's verdict on each unread message it has sorted, by message id.
    verdicts: Mutex<HashMap<String, crate::secretary::Decision>>,
    /// Questions to the owner that were looked up and not sent yet.
    pub lookups: crate::ask::Lookups,
    pub own_writes: crate::news::OwnWrites,
    pub told_brain: crate::news::Told,
    /// Agents that wrote to the owner since their last completed turn.
    told_owner: Mutex<HashSet<String>>,
    /// Agents that read mail from the owner and have not written back yet.
    owes_owner: Mutex<HashSet<String>>,
    /// Messages the secretary model is reading now.
    asking: Mutex<HashSet<String>>,
    /// What each agent does right now, for the owner's page.
    pub live: Arc<crate::live::Live>,
    /// Agents whose last turn could not run.
    failures: Mutex<HashMap<String, Failure>>,
    /// The owner was told about the failures that go on now.
    told_failure: std::sync::atomic::AtomicBool,
    /// The secretary's recent decisions for each agent, newest last.
    decisions: Mutex<HashMap<String, std::collections::VecDeque<crate::secretary::Decision>>>,
    listen_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

// The private directory and its socket are removed only if they still have the
// identities created by this process. Same-user replacement between inspection
// and unlink is not atomic; SIGKILL and crashes can also leave these behind.
struct SocketDir {
    dir: PathBuf,
    dir_id: Option<(u64, u64)>,
    socket_created: bool,
    socket_id: Option<(u64, u64)>,
}

// Close the listener before removing its pathname, including when its task is
// cancelled by runtime shutdown.
struct OwnedListener {
    listener: Option<UnixListener>,
    _dir: SocketDir,
}

impl Drop for OwnedListener {
    fn drop(&mut self) {
        drop(self.listener.take());
    }
}

fn file_id(metadata: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        let Some(dir_id) = self.dir_id else {
            eprintln!(
                "lastcorp serve: cannot establish ownership of socket directory {}; leaving it in place",
                self.dir.display()
            );
            return;
        };
        let dir = match std::fs::symlink_metadata(&self.dir) {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                eprintln!(
                    "lastcorp serve: cannot inspect socket directory {}: {e}",
                    self.dir.display()
                );
                return;
            }
        };
        if !dir.is_dir() || file_id(&dir) != dir_id {
            eprintln!(
                "lastcorp serve: socket directory {} changed; leaving it in place",
                self.dir.display()
            );
            return;
        }
        let socket = self.dir.join("control.sock");
        if self.socket_created && self.socket_id.is_none() {
            eprintln!(
                "lastcorp serve: cannot establish ownership of socket {}; leaving it in place",
                socket.display()
            );
            return;
        }
        if let Some(id) = self.socket_id {
            use std::os::unix::fs::FileTypeExt;
            match std::fs::symlink_metadata(&socket) {
                Ok(meta) if meta.file_type().is_socket() && file_id(&meta) == id => {
                    if let Err(e) = std::fs::remove_file(&socket) {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            eprintln!(
                                "lastcorp serve: cannot remove socket {}: {e}",
                                socket.display()
                            );
                            return;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => {
                    eprintln!(
                        "lastcorp serve: cannot verify socket {}; leaving it in place",
                        socket.display()
                    );
                    return;
                }
            }
        }
        if let Err(e) = std::fs::remove_dir(&self.dir) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "lastcorp serve: cannot remove socket directory {}: {e}",
                    self.dir.display()
                );
            }
        }
    }
}

/// Agents that work at the same time. `LASTCORP_MAX_ACTIVE` lowers it.
pub const MAX_ACTIVE: usize = 12;

/// Places that workers leave free, so that employees can always run their boards.
const FOR_EMPLOYEES: usize = 3;

pub fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

pub(crate) fn tool_guide() -> String {
    format!(
        "{}\nFor send to the owner, include \"needs_answer\": false. Questions to the owner use ask_owner.",
        crate::tools::GUIDE
    )
}

/// LastDB `POST /app/v6/write` commits per request without cancellation rollback or
/// multi-process lease fencing, so startup idempotently repairs a missing CEO desk or
/// missing initial charter via conditional create before binding the control socket.
async fn recover_company_startup(db: &LastDbClient) -> Result<(), LastDbError> {
    let (ceo, _) = match company::read_agent(db, company::CEO).await? {
        Some(found) => found,
        None => {
            company::ensure_ceo(db).await?;
            company::read_agent(db, company::CEO)
                .await?
                .ok_or_else(|| {
                    error(
                        500,
                        "ceo_missing",
                        "CEO record is missing after startup initialization",
                    )
                })?
        }
    };
    let desk = if ceo.desk.trim().is_empty() {
        company::desks_root().join(company::CEO)
    } else {
        PathBuf::from(&ceo.desk)
    };
    std::fs::create_dir_all(&desk).map_err(|e| {
        error(
            500,
            "desk_create",
            format!("Cannot create the CEO's desk: {e}"),
        )
    })?;
    if company::read_charter(db).await?.is_none() {
        match company::write_charter(db, company::DEFAULT_CHARTER, None).await {
            Ok(()) => {}
            Err(e) if e.is_conflict() || e.status == 409 => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Runtime {
    pub async fn start(
        db: LastDbClient,
        router: Arc<Router>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Arc<Self>, LastDbError> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        // Database initialization can block or complete after cancellation. Do it
        // before creating the control socket so it cannot strand a listener.
        company::ensure_ceo(&db).await?;
        recover_company_startup(&db).await?;
        // /tmp, not TMPDIR: an app sandbox TMPDIR is too long for a socket path.
        let dir = std::path::Path::new("/tmp").join(format!(
            "lc-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| error(500, "runtime_socket", e.to_string()))?;
        let mut socket_dir = SocketDir {
            dir: dir.canonicalize().unwrap_or(dir),
            dir_id: None,
            socket_created: false,
            socket_id: None,
        };
        socket_dir.dir_id = Some(file_id(
            &std::fs::symlink_metadata(&socket_dir.dir)
                .map_err(|e| error(500, "runtime_socket", e.to_string()))?,
        ));
        let socket = socket_dir.dir.join("control.sock");
        let listener =
            UnixListener::bind(&socket).map_err(|e| error(500, "runtime_socket", e.to_string()))?;
        socket_dir.socket_created = true;
        socket_dir.socket_id = Some(file_id(
            &std::fs::symlink_metadata(&socket)
                .map_err(|e| error(500, "runtime_socket", e.to_string()))?,
        ));
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| error(500, "runtime_socket", e.to_string()))?;
        let tool_bin = crate::provider_host::startup_executable()
            .map_err(|e| error(500, "runtime_binary", e))?
            .display()
            .to_string();
        let places =
            (env_number("LASTCORP_MAX_ACTIVE", MAX_ACTIVE as u64) as usize).min(MAX_ACTIVE);
        let runtime = Arc::new(Self {
            chat: crate::chat::Bridge::new(db.chat(), db.chat().is_separate_from(&db)),
            phones: crate::phone::Phones::new(db.chat(), &db),
            db,
            router,
            socket,
            tool_bin,
            turns: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashSet::new()),
            continues: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            slots: Arc::new(Semaphore::new(places)),
            for_workers: places.saturating_sub(FOR_EMPLOYEES).max(1),
            owner_slot: Arc::new(Semaphore::new(1)),
            waiting: Mutex::new(HashSet::new()),
            roster: Default::default(),
            roster_write: Mutex::new(()),
            sidebar: Default::default(),
            board_strays: true.into(),
            watch_cursor: Mutex::new(None),
            verdicts: Mutex::new(HashMap::new()),
            lookups: Default::default(),
            own_writes: Default::default(),
            told_brain: Default::default(),
            told_owner: Default::default(),
            owes_owner: Default::default(),
            asking: Mutex::new(HashSet::new()),
            decisions: Mutex::new(HashMap::new()),
            listen_task: Mutex::new(None),
            live: Default::default(),
            failures: Default::default(),
            told_failure: Default::default(),
        });
        let listen = runtime.clone();
        let listener = OwnedListener {
            listener: Some(listener),
            _dir: socket_dir,
        };
        let listen_handle = tokio::spawn(async move { listen.listen(listener, shutdown).await });
        *runtime.listen_task.lock().await = Some(listen_handle);
        let waker = runtime.clone();
        tokio::spawn(async move { waker.run().await });
        tokio::spawn(crate::news::run(runtime.clone()));
        tokio::spawn(crate::pulls::run(runtime.clone()));
        tokio::spawn(crate::chat::run(runtime.clone()));
        let phones = runtime.phones.clone();
        tokio::spawn(async move { phones.recover().await });
        Ok(runtime)
    }

    /// Something changed (an owner message, a stop): check now instead of at the next tick.
    pub fn nudge(&self, inbox: Option<&str>) {
        if let Some(inbox) = inbox {
            if let Ok(mut dirty) = self.dirty.try_lock() {
                dirty.insert(inbox.to_string());
            }
        }
        self.wake.notify_one();
    }

    /// The agent wrote to the owner.
    pub async fn wrote_owner(&self, id: &str) {
        self.told_owner.lock().await.insert(id.to_string());
    }

    /// The agent left by its own `leave` call; its turn finishes normally.
    /// The agent read this mail itself during its turn.
    pub async fn saw(&self, id: &str, mail: &[company::Mail]) {
        if let Some(turn) = self.turns.lock().await.get_mut(id) {
            for m in mail.iter().filter(|m| m.unread) {
                if turn.batch.insert(m.id.clone()) {
                    turn.seen.push(m.clone());
                }
            }
        }
    }

    pub async fn left_itself(&self, id: &str) {
        if let Some(turn) = self.turns.lock().await.get_mut(id) {
            turn.left_itself = true;
        }
    }

    pub async fn active(&self) -> HashSet<String> {
        self.turns.lock().await.keys().cloned().collect()
    }

    /// The agents that wait for a free slot.
    pub async fn waiting(&self) -> HashSet<String> {
        self.waiting.lock().await.clone()
    }

    /// How many messages each agent's secretary holds until its running turn ends.
    pub async fn held(&self) -> std::collections::HashMap<String, usize> {
        self.turns
            .lock()
            .await
            .iter()
            .filter(|(_, t)| t.held > 0)
            .map(|(id, t)| (id.clone(), t.held))
            .collect()
    }

    /// The secretary's recent decisions for one agent, newest first.
    pub async fn decisions(&self, id: &str) -> Vec<crate::secretary::Decision> {
        self.decisions
            .lock()
            .await
            .get(id)
            .map(|d| d.iter().rev().cloned().collect())
            .unwrap_or_default()
    }

    async fn decide(&self, d: crate::secretary::Decision) {
        let mut log = self.decisions.lock().await;
        let list = log.entry(d.inbox.clone()).or_default();
        list.push_back(d.clone());
        while list.len() > 30 {
            list.pop_front();
        }
        drop(log);
        self.verdicts.lock().await.insert(d.msg_id.clone(), d);
    }

    /// One fast-model call sorts this held mail into interrupt, high, normal or low.
    async fn ask_secretary(self: Arc<Self>, agent: Agent, mail: Vec<company::Mail>) {
        use crate::secretary;
        let prompt = secretary::prompt(&agent, &mail);
        let (_tx, rx) = watch::channel(false);
        let desk = PathBuf::from(&agent.desk)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(&agent.desk));
        // The provider host needs the whole bridge. The run token is one the runtime never
        // issued, so every tool call is refused: the secretary only reads and answers.
        let env = vec![
            (
                "LASTCORP_CONTROL_SOCKET".to_string(),
                self.socket.display().to_string(),
            ),
            (
                "LASTCORP_RUN_TOKEN".to_string(),
                format!("secretary-{}", uuid::Uuid::new_v4().simple()),
            ),
            (
                "LASTCORP_RUN_ID".to_string(),
                uuid::Uuid::new_v4().to_string(),
            ),
            ("LASTCORP_GIT_DIRS_JSON".to_string(), "[]".to_string()),
            ("LASTCORP_TOOL_BIN".to_string(), self.tool_bin.clone()),
        ];
        let started = Instant::now();
        let reply = self
            .router
            .dispatch_operational(
                &format!("{}/secretary", agent.id),
                AgentRole::Worker,
                &prompt,
                &desk.display().to_string(),
                &env,
                rx,
                120_000,
                "fast",
                None,
            )
            .await;
        let ms = started.elapsed().as_millis();
        let (parsed, failure) = match &reply {
            Ok(r) if r.outcome == "ok" => (secretary::parse(&r.reply, &mail), None),
            Ok(r) => (Vec::new(), Some(r.outcome.clone())),
            Err(e) => (
                Vec::new(),
                Some(format!(
                    "{}: {}",
                    e.code,
                    e.message.chars().take(120).collect::<String>()
                )),
            ),
        };
        let mut interrupt = false;
        for m in &mail {
            let d = match parsed.iter().find(|(id, _, _)| id == &m.id) {
                Some((_, verdict, why)) => {
                    secretary::Decision::new(m, verdict, &format!("{why} ({ms} ms)"), "model")
                }
                None => secretary::Decision::new(
                    m,
                    "normal",
                    &format!(
                        "the model gave no answer ({}); it waits",
                        failure.as_deref().unwrap_or("unreadable reply")
                    ),
                    "fallback",
                ),
            };
            interrupt |= d.verdict == secretary::INTERRUPT;
            self.decide(d).await;
        }
        let mut asking = self.asking.lock().await;
        for m in &mail {
            asking.remove(&m.id);
        }
        drop(asking);
        if interrupt {
            self.dirty.lock().await.insert(agent.id.clone());
            self.wake.notify_one();
        }
    }

    async fn run(self: Arc<Self>) {
        loop {
            if let Err(e) = self.tick().await {
                eprintln!("lastcorp: waker: {}: {}", e.code, e.message);
            }
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(TICK) => {}
            }
        }
    }

    async fn tick(self: &Arc<Self>) -> Result<(), LastDbError> {
        let everyone = self.read_own_changes().await?;
        let active = self.active().await;
        let mut agents = self.scheduled_agents(&active).await?;
        let alarms = self.fire_alarms(&mut agents).await;
        self.publish_alarms(&alarms).await?;
        self.deliver_watches(&agents).await;
        {
            // An agent that left does not fail any more. The owner hears about failures again
            // only after all of them ended.
            let mut failures = self.failures.lock().await;
            failures.retain(|id, _| agents.iter().any(|a| a.id == *id && a.state != LEFT));
            if failures.is_empty() {
                self.told_failure
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dirty: HashSet<String> = std::mem::take(&mut *self.dirty.lock().await);
        let mut retry = HashSet::new();
        let mut waiting = HashSet::new();
        let active = self.active().await;
        self.take_turns(&mut agents, &active).await?;
        let mut workers = agents
            .iter()
            .filter(|a| !a.is_employee() && active.contains(&a.id))
            .count();
        for agent in agents {
            let check = everyone || dirty.contains(&agent.id);
            let mut turns = self.turns.lock().await;
            // Only this loop starts turns. A turn can finish during the read,
            // in which case its completion already requests another tick.
            let unread = if check
                && turns.get(&agent.id).is_some_and(|turn| {
                    !turn.interrupted && (agent.state != LEFT || turn.left_itself)
                }) {
                drop(turns);
                let mail = company::unread_mail(&self.db, &agent.id, 50).await;
                turns = self.turns.lock().await;
                if !turns.contains_key(&agent.id) {
                    continue;
                }
                match mail {
                    Ok(mail) => mail,
                    Err(_) => {
                        retry.insert(agent.id.clone());
                        continue;
                    }
                }
            } else {
                Vec::new()
            };
            if let Some(turn) = turns.get_mut(&agent.id) {
                if agent.state == LEFT && !turn.left_itself {
                    turn.stopped = true;
                    let _ = turn.cancel.send(true);
                } else if !turn.interrupted {
                    // The secretary: mail from the owner, the boss, an alarm or a watch
                    // interrupts now; the rest waits for the turn to end, at most max_hold.
                    // A turn that answers the owner is for the owner: other mail waits for its end.
                    let for_owner = turn.for_owner;
                    let may_interrupt = |m: &company::Mail| {
                        !for_owner
                            || m.from == company::OWNER
                            || agent.parent.as_deref() == Some(m.from.as_str())
                    };
                    let mut interrupt = false;
                    if check {
                        let new: Vec<&company::Mail> = unread
                            .iter()
                            .filter(|m| !turn.batch.contains(&m.id))
                            .collect();
                        // Rules first; then the secretary model's verdicts; mail it has not
                        // read yet goes to it in one call and waits meanwhile.
                        let mut unsorted = Vec::new();
                        {
                            let verdicts = self.verdicts.lock().await;
                            let mut asking = self.asking.lock().await;
                            for m in &new {
                                if let Some(d) = verdicts.get(&m.id) {
                                    interrupt |= d.verdict == crate::secretary::INTERRUPT
                                        && may_interrupt(m);
                                } else if let Some(why) = crate::secretary::rule(&agent, m) {
                                    interrupt |= may_interrupt(m);
                                    unsorted.push(((*m).clone(), Some(why)));
                                } else if asking.insert(m.id.clone()) {
                                    unsorted.push(((*m).clone(), None));
                                }
                            }
                        }
                        let mut ask = Vec::new();
                        for (m, why) in unsorted {
                            match why {
                                Some(why) => {
                                    let (verdict, why) = if may_interrupt(&m) {
                                        (crate::secretary::INTERRUPT, why)
                                    } else {
                                        ("high", "it waits: this turn answers the owner")
                                    };
                                    self.decide(crate::secretary::Decision::new(
                                        &m, verdict, why, "rule",
                                    ))
                                    .await
                                }
                                None => ask.push(m),
                            }
                        }
                        if !ask.is_empty() {
                            tokio::spawn(self.clone().ask_secretary(agent.clone(), ask));
                        }
                        if !interrupt && !new.is_empty() {
                            turn.held = new.len();
                            turn.held_since.get_or_insert(now_epoch_secs());
                        } else {
                            turn.held = 0;
                            turn.held_since = None;
                        }
                    }
                    if let Some(since) = turn.held_since {
                        if !for_owner
                            && now_epoch_secs().saturating_sub(since) >= agent.secretary.max_hold()
                        {
                            interrupt = true;
                        }
                    }
                    if interrupt {
                        turn.interrupted = true;
                        let _ = turn.cancel.send(true);
                    }
                }
                continue;
            }
            drop(turns);
            let wants = match agent.state.as_str() {
                WORKING => true,
                RESTING if check => {
                    let unread = company::unread_mail(&self.db, &agent.id, 50)
                        .await
                        .unwrap_or_default();
                    // After a turn that could not run, only its retry or a newer message from the
                    // owner starts the next one. Unread mail alone would start it at once, forever.
                    let failed = self.failures.lock().await.get(&agent.id).cloned();
                    if failed.is_some_and(|f| {
                        now_epoch_secs() < f.retry_at
                            && !unread
                                .iter()
                                .any(|m| m.from == company::OWNER && !f.tried.contains(&m.id))
                    }) {
                        continue;
                    }
                    match unread.last() {
                        None => false,
                        // Agent mail lets a burst settle first, so it lands in one turn.
                        Some(newest)
                            if !unread.iter().any(|m| agent.secretary.interrupts(&agent, m))
                                && now_epoch_secs().saturating_sub(
                                    parse_rfc3339_secs(&newest.sent_at).unwrap_or(0),
                                ) < company::SETTLE_SECS =>
                        {
                            retry.insert(agent.id.clone());
                            false
                        }
                        Some(_) => true,
                    }
                }
                _ => false,
            };
            if !wants {
                continue;
            }
            let mut permit = (agent.is_employee() || workers < self.for_workers)
                .then(|| self.slots.clone().try_acquire_owned().ok())
                .flatten();
            // The owner never waits for the company's own work.
            if permit.is_none() && self.owner_slot.available_permits() > 0 {
                let unread = company::unread_mail(&self.db, &agent.id, 50)
                    .await
                    .unwrap_or_default();
                if unread.iter().any(|m| m.from == company::OWNER) {
                    permit = self.owner_slot.clone().try_acquire_owned().ok();
                }
            }
            match permit {
                Some(permit) => {
                    workers += usize::from(!agent.is_employee());
                    let runtime = self.clone();
                    let id = agent.id.clone();
                    // Register before the turn starts so the next tick never starts a second one.
                    let (tx, _) = watch::channel(false);
                    self.turns.lock().await.insert(
                        id.clone(),
                        Turn {
                            cancel: tx,
                            batch: HashSet::new(),
                            for_owner: false,
                            interrupted: false,
                            stopped: false,
                            left_itself: false,
                            token: None,
                            tool_succeeded: false,
                            held: 0,
                            held_since: None,
                            seen: Vec::new(),
                        },
                    );
                    tokio::spawn(async move {
                        runtime.turn(id, permit).await;
                    });
                }
                None => {
                    waiting.insert(agent.id.clone());
                    retry.insert(agent.id.clone());
                }
            }
        }
        *self.waiting.lock().await = waiting;
        if !retry.is_empty() {
            self.dirty.lock().await.extend(retry);
        }
        Ok(())
    }

    async fn fire_alarms(&self, agents: &mut [Agent]) -> Vec<Agent> {
        let mut changed = Vec::new();
        let now = now_epoch_secs();
        let active = self.active().await;
        for agent in agents.iter_mut().filter(|a| a.state != LEFT) {
            let due: Vec<Alarm> = agent
                .alarms
                .iter()
                .filter(|a| a.next_at <= now)
                .cloned()
                .collect();
            if due.is_empty() {
                continue;
            }
            // A wake-up asks a resting employee to look for work. It never interrupts a running
            // turn; it waits a few minutes, so a daily one is not lost for a day.
            let busy = agent.state == WORKING || active.contains(&agent.id);
            let ids: HashSet<String> = due.iter().map(|a| a.id.clone()).collect();
            let updated = company::update_agent(&self.db, &agent.id, |a| {
                a.alarms.retain_mut(|alarm| {
                    if !ids.contains(&alarm.id) {
                        return true;
                    }
                    match alarm.every_secs {
                        Some(every) if alarm.id == company::WAKE => {
                            // From its own words, so a postponed wake-up keeps its time of day.
                            alarm.next_at = match company::parse_when(&alarm.when) {
                                Ok((next, _)) if !busy => next,
                                _ => now + every.min(300),
                            };
                            true
                        }
                        Some(every) => {
                            while alarm.next_at <= now {
                                alarm.next_at += every;
                            }
                            true
                        }
                        None => false,
                    }
                });
                Ok(())
            })
            .await;
            if let Ok(updated) = updated {
                changed.push(updated.clone());
                *agent = updated;
                for alarm in due {
                    if alarm.id == company::WAKE && busy {
                        continue;
                    }
                    // The mail that waits starts the agent again. One more message for every
                    // attempt would bury it.
                    if alarm.id == "retry"
                        && !company::unread_mail(&self.db, &agent.id, 1)
                            .await
                            .unwrap_or_default()
                            .is_empty()
                    {
                        continue;
                    }
                    let body = format!(
                        "Your alarm `{}` ({}) went off: {}",
                        alarm.id, alarm.when, alarm.what
                    );
                    let _ =
                        company::send(&self.db, "alarm", &agent.id, "alarm", &alarm.what, &body)
                            .await;
                }
                self.dirty.lock().await.insert(agent.id.clone());
            }
        }
        changed
    }

    async fn deliver_watches(&self, agents: &[Agent]) {
        let watching: Vec<&Agent> = agents
            .iter()
            .filter(|a| a.state != LEFT && !a.watches.is_empty())
            .collect();
        let mut cursor = self.watch_cursor.lock().await;
        if watching.is_empty() {
            *cursor = None;
            return;
        }
        let mut schemas: Vec<&str> = watching
            .iter()
            .flat_map(|a| a.watches.iter().map(|w| w.schema.as_str()))
            .collect();
        schemas.sort();
        schemas.dedup();
        let after = match *cursor {
            Some(after) => after,
            None => {
                // Start watching from now.
                if let Ok(reply) = self.db.changes(0, Some(&schemas), 1).await {
                    *cursor = Some(reply.head);
                }
                return;
            }
        };
        let Ok(reply) = self.db.changes(after, Some(&schemas), 500).await else {
            return;
        };
        *cursor = Some(reply.through.max(after));
        if reply.changes.is_empty() {
            return;
        }
        for agent in watching {
            let mut lines = Vec::new();
            for change in &reply.changes {
                for w in &agent.watches {
                    let hash = change.key.hash.as_deref().unwrap_or("");
                    if w.schema == change.schema && w.hash.as_deref().is_none_or(|h| h == hash) {
                        let range = change
                            .key
                            .range
                            .as_deref()
                            .map(|r| format!(" / {r}"))
                            .unwrap_or_default();
                        let verb = if change.deleted { "deleted" } else { "written" };
                        lines.push(format!(
                            "- watch `{}` ({}): {} {hash}{range} {verb}",
                            w.id, w.what, change.schema
                        ));
                    }
                }
            }
            if lines.is_empty() {
                continue;
            }
            lines.truncate(100);
            let body = format!("Data you watch changed:\n{}\nRead the records with the `app` tool if you need them.", lines.join("\n"));
            let _ = company::send(
                &self.db,
                "watch",
                &agent.id,
                "watch",
                "Watched data changed",
                &body,
            )
            .await;
            self.dirty.lock().await.insert(agent.id.clone());
        }
    }

    async fn end_turn(&self, id: &str) -> Option<Turn> {
        self.turns.lock().await.remove(id)
    }

    async fn turn(self: Arc<Self>, id: String, _permit: tokio::sync::OwnedSemaphorePermit) {
        let result = self.clone().turn_inner(&id).await;
        let ended = self.end_turn(&id).await;
        self.live.end(&id);
        if let Err(e) = result {
            eprintln!("lastcorp: turn for {id}: {}: {}", e.code, e.message);
            let _ = company::update_agent(&self.db, &id, |a| {
                a.last_error = Some(format!("{}: {}", e.code, e.message));
                Ok(())
            })
            .await;
        }
        drop(ended);
        self.dirty.lock().await.insert(id);
        self.wake.notify_one();
    }

    async fn turn_inner(self: Arc<Self>, id: &str) -> Result<(), LastDbError> {
        let Some((agent, _)) = company::read_agent(&self.db, id).await? else {
            return Ok(());
        };
        if agent.state == LEFT {
            return Ok(());
        }
        let unread = company::unread_mail(&self.db, id, 50).await?;
        if agent.state == RESTING && unread.is_empty() {
            return Ok(());
        }
        // A turn that starts replaces any earlier failure: clear its message and its retry alarm.
        let stale = agent.last_error.is_some()
            || agent.needs_wake()
            || agent.alarms.iter().any(|al| al.id == "retry");
        let agent = if agent.state != WORKING || stale {
            company::update_agent(&self.db, id, |a| {
                a.state = WORKING.into();
                a.last_error = None;
                a.alarms.retain(|al| al.id != "retry");
                if a.needs_wake() {
                    a.set_wake(company::DEFAULT_WAKE)?;
                }
                Ok(())
            })
            .await?
        } else {
            agent
        };
        let (tx, rx) = watch::channel(false);
        let token = uuid::Uuid::new_v4().to_string();
        {
            let mut turns = self.turns.lock().await;
            let turn = turns.entry(id.to_string()).or_insert(Turn {
                cancel: tx.clone(),
                batch: HashSet::new(),
                for_owner: false,
                interrupted: false,
                stopped: false,
                left_itself: false,
                token: None,
                tool_succeeded: false,
                held: 0,
                held_since: None,
                seen: Vec::new(),
            });
            turn.token = Some(token.clone());
            turn.cancel = tx;
            turn.interrupted = false;
            turn.held = 0;
            turn.held_since = None;
            turn.seen.clear();
            turn.batch = unread.iter().map(|m| m.id.clone()).collect();
            turn.for_owner = unread.iter().any(|m| m.from == company::OWNER);
            self.live.start(id, turn.batch.len());
        }
        let report: crate::live::Report = {
            let (live, id) = (self.live.clone(), id.to_string());
            Arc::new(move |step| live.step(&id, step))
        };
        std::fs::create_dir_all(&agent.desk).map_err(|e| error(500, "desk", e.to_string()))?;
        let staged = self.stage_unread_files(&agent, &unread).await;
        let prompt = self.prompt(&agent, &unread, &staged).await;
        let desk = PathBuf::from(&agent.desk)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from(&agent.desk));
        let env = vec![
            (
                "LASTCORP_CONTROL_SOCKET".to_string(),
                self.socket.display().to_string(),
            ),
            ("LASTCORP_RUN_TOKEN".to_string(), token),
            (
                "LASTCORP_RUN_ID".to_string(),
                uuid::Uuid::new_v4().to_string(),
            ),
            ("LASTCORP_GIT_DIRS_JSON".to_string(), "[]".to_string()),
            ("LASTCORP_TOOL_BIN".to_string(), self.tool_bin.clone()),
        ];
        let started = Instant::now();
        let before = crate::files::snapshot(std::path::Path::new(&agent.desk));
        let timeout_ms = env_number("LASTCORP_TURN_TIMEOUT_SECS", 1800) * 1000;
        let result = self
            .router
            .dispatch_operational(
                id,
                AgentRole::Worker,
                &prompt,
                &desk.display().to_string(),
                &env,
                rx,
                timeout_ms,
                self.tier(&agent).await,
                Some(report),
            )
            .await;
        let secs = started.elapsed().as_secs();
        let (interrupted, stopped, tool_succeeded) = {
            let mut turns = self.turns.lock().await;
            turns
                .get_mut(id)
                .map(|t| {
                    t.token = None;
                    (t.interrupted, t.stopped, t.tool_succeeded)
                })
                .unwrap_or_default()
        };
        if result.is_ok() {
            self.failures.lock().await.remove(id);
        }
        match result {
            Ok(reply) if reply.outcome == "cancelled" => {
                if stopped {
                    return Ok(());
                }
                let _ = company::update_agent(&self.db, id, |a| {
                    a.usage.turns += 1;
                    a.usage.turn_secs += secs;
                    if interrupted {
                        a.usage.interrupts += 1;
                    }
                    Ok(())
                })
                .await;
                if interrupted {
                    let _ = company::add_note(&self.db, id, "[runtime] New mail interrupted this turn. The next turn shows the old and the new mail; check these notes for what you already did.").await;
                }
                self.continues.lock().await.remove(id);
                Ok(())
            }
            Ok(reply) => {
                let seen = self
                    .turns
                    .lock()
                    .await
                    .get(id)
                    .map(|t| t.seen.clone())
                    .unwrap_or_default();
                let delivered: Vec<company::Mail> = unread.iter().cloned().chain(seen).collect();
                company::mark_read(&self.db, &delivered).await?;
                let mut verdicts = self.verdicts.lock().await;
                for m in &delivered {
                    verdicts.remove(&m.id);
                }
                drop(verdicts);
                let summary: String = reply.reply.trim().chars().take(2000).collect();
                // Never replay a completed turn on a file error. Keep the failure visible.
                let publication = match before {
                    Ok(snapshot) => {
                        crate::files::report(
                            &self.db,
                            id,
                            std::path::Path::new(&agent.desk),
                            &summary,
                            Some(&snapshot),
                        )
                        .await
                    }
                    Err(e) => Err(e),
                };
                let summary = publication.unwrap_or_else(|e| {
                    format!("{summary}\nFile publication failed: {}", e.message)
                });
                if crate::agent_cli::was_cut_short(&reply.reply) {
                    // The mail counts as read, because a replay could repeat a side effect and
                    // stop at the same place. So the next turn must know what was cut.
                    let ids: Vec<&str> = unread.iter().map(|m| m.id.as_str()).collect();
                    let mail = match ids.len() {
                        0 => String::new(),
                        _ => format!(
                            " The mail of that turn is marked read; read it again with `mail`: {}.",
                            ids.join(", ")
                        ),
                    };
                    let _ = company::add_note(&self.db, id, &format!("[runtime] The model program stopped this turn before its end: it asked for an action that nobody can approve, such as a command outside the sandbox or a file outside your desk. That step did not run and will never be approved. Do not ask for it again; do the work without it, or say what you could not do.{mail}")).await;
                }
                // A provider can return prose even when every command was refused.
                // Acknowledge this batch once, retain the reply for diagnosis and
                // wait for new mail. Replaying a turn could repeat a side effect.
                let blocked = !tool_succeeded && !stopped && !interrupted;
                let reason = "No company tool succeeded during this turn. Check the agent's summary and verify any effects before resuming.";
                let agent = company::update_agent(&self.db, id, |a| {
                    a.usage.turns += 1;
                    a.usage.turn_secs += secs;
                    if blocked || !summary.is_empty() {
                        a.summary = summary.clone();
                    }
                    if blocked && a.state == WORKING {
                        a.last_error = Some(reason.into());
                        a.state = RESTING.into();
                    } else {
                        a.last_error = None;
                    }
                    Ok(())
                })
                .await?;
                let _ = self.publish_agents(std::slice::from_ref(&agent)).await;
                if blocked && agent.last_error.is_some() {
                    self.continues.lock().await.remove(id);
                    let to = company::present_ancestor(
                        &self.roster_snapshot().await?,
                        agent.parent.as_deref(),
                    );
                    // Owner notices identify the agent to reply to. Parent agents still see runtime mail.
                    return company::send(
                        &self.db,
                        if to == company::OWNER { id } else { "runtime" },
                        &to,
                        "notice",
                        &format!("{} needs attention", agent.name),
                        &format!("{reason}\n\n{}", agent.summary),
                    )
                    .await
                    .map(|_| ());
                }
                self.answer_owner(&agent, &delivered).await?;
                let mut continues = self.continues.lock().await;
                if agent.state == WORKING && unread.is_empty() {
                    let n = continues.entry(id.to_string()).or_insert(0);
                    *n += 1;
                    if *n >= MAX_IDLE_CONTINUES {
                        continues.remove(id);
                        drop(continues);
                        let agent = company::update_agent(&self.db, id, |a| {
                            a.state = RESTING.into();
                            Ok(())
                        })
                        .await?;
                        let _ = self.publish_agents(std::slice::from_ref(&agent)).await;
                        let to = company::present_ancestor(
                            &self.roster_snapshot().await?,
                            agent.parent.as_deref(),
                        );
                        let body = format!("{} ({}) worked several turns in a row with no new mail and did not rest. It rests now until {}. Its last words:\n\n{}", agent.name, agent.id, if agent.wake().is_some() { "a message or its next wake-up" } else { "a message arrives" }, agent.summary);
                        company::send(
                            &self.db,
                            if to == company::OWNER { id } else { "runtime" },
                            &to,
                            "notice",
                            &format!("{} rests", agent.name),
                            &body,
                        )
                        .await?;
                    }
                } else {
                    continues.remove(id);
                }
                Ok(())
            }
            Err(e) if e.code == "operational_provider_unavailable" => {
                let wake = e
                    .reason
                    .as_deref()
                    .and_then(|r| serde_json::from_str::<Value>(r).ok())
                    .and_then(|v| {
                        v["wake_at"]
                            .as_str()
                            .or(v["Cooldown"]["wake_at"].as_str())
                            .and_then(parse_rfc3339_secs)
                    })
                    .unwrap_or(now_epoch_secs() + 60)
                    .max(now_epoch_secs() + 30);
                self.rest_until(
                    id,
                    wake,
                    &format!("The model provider is unavailable: {}", e.message),
                )
                .await
            }
            Err(e) => {
                let note = format!("{}: {}", e.code, e.message);
                let times = self.failures.lock().await.get(id).map_or(0, |f| f.times);
                let wait = (120 * (u64::from(times) + 1)).min(600);
                self.rest_until(id, now_epoch_secs() + wait, &note).await
            }
        }
    }

    async fn rest_until(&self, id: &str, at: u64, why: &str) -> Result<(), LastDbError> {
        let why = why.to_string();
        company::update_agent(&self.db, id, |a| {
            a.last_error = Some(why.clone());
            if a.state == WORKING {
                a.state = RESTING.into();
            }
            a.alarms.retain(|al| al.id != "retry");
            a.alarms.push(Alarm {
                id: "retry".into(),
                what: format!("Try again after: {why}"),
                next_at: at,
                every_secs: None,
                when: company::when_label(at),
            });
            Ok(())
        })
        .await?;
        let now = now_epoch_secs();
        let tried = self
            .turns
            .lock()
            .await
            .get(id)
            .map(|t| t.batch.clone())
            .unwrap_or_default();
        let times = {
            let mut failures = self.failures.lock().await;
            let f = failures.entry(id.to_string()).or_insert(Failure {
                times: 0,
                since: now,
                at: now,
                retry_at: at,
                why: String::new(),
                tried: HashSet::new(),
            });
            (f.times, f.at, f.retry_at) = (f.times + 1, now, at);
            f.why = why.clone();
            f.tried = tried;
            f.times
        };
        if times >= TELL_OWNER_AFTER
            && !self
                .told_failure
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            company::send(
                &self.db,
                id,
                company::OWNER,
                "notice",
                "The company cannot work right now",
                &format!("I tried to start work {times} times in a row and could not. Messages wait until this is over; I keep trying.\n\nReason: {why}"),
            )
            .await?;
        }
        Ok(())
    }

    /// Every agent whose last turn could not run. An agent whose next try is under way is not
    /// among them; its record stays until that turn ends well, for the waits between tries.
    pub async fn failures(&self) -> HashMap<String, Failure> {
        let mut failures = self.failures.lock().await.clone();
        failures.retain(|id, _| !self.live.under_way(id));
        failures
    }

    /// An agent may give its answer to the owner only as the last words of its turn. When it
    /// rests and still owes the owner an answer, those words are sent as its answer.
    async fn answer_owner(&self, agent: &Agent, read: &[Mail]) -> Result<(), LastDbError> {
        let told = self.told_owner.lock().await.remove(&agent.id);
        let owes = {
            let mut owes = self.owes_owner.lock().await;
            if told {
                owes.remove(&agent.id);
            } else if read.iter().any(|m| m.from == company::OWNER) {
                owes.insert(agent.id.clone());
            }
            agent.state == RESTING && !agent.summary.is_empty() && owes.remove(&agent.id)
        };
        if owes {
            company::send(
                &self.db,
                &agent.id,
                company::OWNER,
                "message",
                &agent.summary.chars().take(80).collect::<String>(),
                &agent.summary,
            )
            .await?;
        }
        Ok(())
    }

    /// The model of AI Settings for an agent's turn. A worker on a card that many workers came
    /// back from gets the one for deep reasoning; it uses up a subscription faster, so nobody
    /// else does.
    async fn tier(&self, agent: &Agent) -> &'static str {
        let Some(card) = agent.card.as_deref().filter(|_| !agent.is_employee()) else {
            return "normal";
        };
        match self.roster_snapshot().await {
            Ok(all) if crate::board::came_back(card, &all).len() >= crate::board::MANY_WORKERS => {
                "hard"
            }
            _ => "normal",
        }
    }

    async fn stage_unread_files(
        &self,
        agent: &Agent,
        unread: &[Mail],
    ) -> HashMap<String, StagedAttachment> {
        let mut staged = HashMap::new();
        if unread.is_empty() || agent.desk.trim().is_empty() {
            return staged;
        }
        let desk = std::path::Path::new(&agent.desk);
        let verdicts = self.verdicts.lock().await.clone();
        let mut sorted: Vec<&Mail> = unread.iter().collect();
        sorted.sort_by_key(|m| {
            (
                verdicts
                    .get(&m.id)
                    .map_or(2, |d| crate::secretary::rank(&d.verdict)),
                m.sent_at.clone(),
            )
        });
        let mut total_bytes = 0usize;
        let mut tried = HashSet::new();
        for m in sorted {
            for file_id in extract_file_ids(&m.body) {
                if staged.len() >= MAX_STAGED_FILES_PER_TURN
                    || total_bytes >= MAX_STAGED_BYTES_PER_TURN
                {
                    return staged;
                }
                if tried.contains(&file_id) {
                    continue;
                }
                if tried.len() >= MAX_STAGE_CANDIDATES_PER_TURN {
                    return staged;
                }
                tried.insert(file_id.clone());
                let Ok(doc) = crate::files::load_metadata(&self.db, &file_id).await else {
                    continue;
                };
                if total_bytes.saturating_add(doc.size) > MAX_STAGED_BYTES_PER_TURN {
                    continue;
                }
                let Ok(bytes) = crate::files::contents(&self.db, &doc).await else {
                    continue;
                };
                if total_bytes.saturating_add(bytes.len()) > MAX_STAGED_BYTES_PER_TURN {
                    continue;
                }
                let image_mime = crate::files::image_media_type(&doc.name, &bytes);
                let media_type =
                    image_mime.unwrap_or_else(|| crate::files::media_type(&doc.name, &bytes));
                if let Ok(rel_path) = crate::files::stage_inbox_file(desk, &file_id, &doc, &bytes) {
                    total_bytes = total_bytes.saturating_add(bytes.len());
                    staged.insert(
                        file_id,
                        StagedAttachment {
                            rel_path,
                            media_type,
                            size: bytes.len(),
                            is_image: image_mime.is_some(),
                        },
                    );
                }
            }
        }
        staged
    }

    async fn prompt(
        &self,
        agent: &Agent,
        unread: &[Mail],
        staged: &HashMap<String, StagedAttachment>,
    ) -> String {
        let charter = company::read_charter(&self.db)
            .await
            .ok()
            .flatten()
            .map(|(t, _)| t)
            .unwrap_or_else(|| company::DEFAULT_CHARTER.into());
        let notes = company::recent_notes(&self.db, &agent.id, 25)
            .await
            .unwrap_or_default();
        let (agents, _) = self.active_roster().await.unwrap_or_default();
        // The board also needs the workers that left: their results are on its cards.
        let everyone = match self.roster_snapshot().await {
            Ok(everyone) => everyone,
            Err(_) => agents.clone(),
        };
        let parent = agent.parent.clone().unwrap_or_else(|| "the owner".into());
        let mut team = String::new();
        for a in agents.iter().take(60) {
            let rel = if Some(&a.id) == agent.parent.as_ref() {
                " (your parent)"
            } else if a.parent.as_deref() == Some(agent.id.as_str()) {
                " (yours)"
            } else if a.id == agent.id {
                " (you)"
            } else {
                ""
            };
            let summary: String = a
                .summary
                .chars()
                .take(160)
                .collect::<String>()
                .replace('\n', " ");
            let role = match a.wake() {
                _ if !a.is_employee() => "worker".to_string(),
                Some(w) => format!("employee, wakes {}", w.when),
                None if a.on_break => "employee, on a break".to_string(),
                None => "employee".to_string(),
            };
            team.push_str(&format!(
                "- {} `{}`{rel}, {role}, {}: {}\n",
                a.name, a.id, a.state, summary
            ));
        }
        let mut alarms = String::new();
        for a in &agent.alarms {
            alarms.push_str(&format!(
                "- `{}` {} (next {}): {}\n",
                a.id,
                a.when,
                company::when_label(a.next_at),
                a.what
            ));
        }
        for w in &agent.watches {
            alarms.push_str(&format!(
                "- watch `{}` on {}{}: {}\n",
                w.id,
                w.schema,
                w.hash
                    .as_deref()
                    .map(|h| format!(" hash {h}"))
                    .unwrap_or_default(),
                w.what
            ));
        }
        for p in &agent.pulls {
            alarms.push_str(&format!(
                "- wait `{}` for {}#{} until {}: {}\n",
                p.id, p.repo, p.number, p.until, p.what
            ));
        }
        let mut note_text = String::new();
        for n in &notes {
            note_text.push_str(&format!("[{}] {}\n", n.at, n.text));
        }
        // The secretary's queue order: interrupt, high, normal, low; then oldest first.
        let verdicts = self.verdicts.lock().await.clone();
        let mut sorted: Vec<&Mail> = unread.iter().collect();
        sorted.sort_by_key(|m| {
            (
                verdicts
                    .get(&m.id)
                    .map_or(2, |d| crate::secretary::rank(&d.verdict)),
                m.sent_at.clone(),
            )
        });
        let mut mail = String::new();
        for m in sorted {
            let tag = match verdicts.get(&m.id) {
                Some(d) => format!(" [secretary: {}, {}]", d.verdict, d.why),
                None if !m.priority.is_empty() => format!(" [sender priority: {}]", m.priority),
                None => String::new(),
            };
            mail.push_str(&format!(
                "--- {} from `{}` ({}) at {}{tag}: {}\n{}\n",
                m.id, m.from, m.kind, m.sent_at, m.subject, m.body
            ));
            for file_id in extract_file_ids(&m.body) {
                if let Some(info) = staged.get(&file_id) {
                    let kind = if info.is_image {
                        "Attached image"
                    } else {
                        "Attached file"
                    };
                    mail.push_str(&format!(
                        "[{kind} in your desk: {} ({}, {} bytes, /files/{file_id}) — inspect this relative path directly with your workspace file/image reader]\n",
                        info.rel_path, info.media_type, info.size
                    ));
                }
            }
        }
        if mail.is_empty() {
            mail = "(no new mail; you are continuing your own work)\n".into();
        }
        let apps: Vec<String> = crate::deps::installed_dependencies()
            .unwrap_or_default()
            .into_iter()
            .filter(|d| d.app_id != "lastsecrets")
            .map(|d| format!("{} {}", d.app_id, d.version))
            .collect();
        format!(
            "You are {name} (agent id `{id}`), an agent in a company that runs on LastDB. Your parent is {parent}. \
Your desk, where you work, is the current directory.\n\n\
# Company charter (from the owner)\n{charter}\n\n\
{culture}\
# {heading}\n{instructions}\n\n\
{role}\
{projects}\
{board}{papers}{defects}\
# How you work\n\
You live in turns. A turn starts when you have new mail (from the owner, an agent, your alarm or data you watch) or when you are still working. \
Nothing carries over between turns except your notes, your mail and your desk, so write a note of what you did and what comes next before you end a turn. The owner reads your status on a phone: whenever what you are doing or last finished changes, say it with the `headline` tool in one plain sentence of at most 90 characters, with no code, hashes, revision ids or internal verdict words. If no company tool succeeds, report the exact blocker without secrets and stop. The runtime will rest you and notify your parent. \
Your secretary sorts new mail that arrives while you work. Outside an owner-answer turn, mail from the owner, urgent mail from your boss (your parent) or a sender you named with `interrupt_from`, an alarm, or a watch interrupts your turn at once. Depending on the installed version, nonurgent mail from your boss or a named sender either interrupts at once or is sorted by your secretary. Your secretary, a fast model, sorts other mail: it interrupts you only for what changes your current work, and queues the rest as high, normal or low until your turn ends. The hold limit defaults to 5 minutes and can be set up to 1 hour; queued mail then arrives together, highest first, tagged with the secretary's verdict. While answering the owner, only owner or boss mail can interrupt; urgent boss mail interrupts at once, and nonurgent boss mail (even from a named boss) may interrupt at once or be sorted, depending on the installed version. All other senders, including named non-boss senders, as well as alarms and watches, wait; the hold limit does not apply. Tell your secretary what matters to you with the `secretary` tool. Mark a mail that changes the recipient's actual plan urgent; otherwise mark it urgent only when it should stop the recipient's work. The `stop` tool directly ends the stopped agent's turn. You never need an alarm to wait for an agent: its mail wakes you. When you end a turn: call `rest` if you are waiting for something (mail or an alarm), `leave` if your job is done for good, or nothing if you want to go on working right away.\n\n\
To wait for the checks or the merge of a pull request, use `github_wait` and rest or do other work: you get one message when it happens. Do not set an alarm to look again, do not ask others for the state, and do not mail anyone that checks are still running or that a pull request is still open; write when there is a result or a problem. \
Hire an employee (`spawn` with employee true) for a lasting role; start workers for single jobs. Employees plan and delegate; hands-on work goes to workers. \
When you start agents, organize them the way your instructions or the owner ask: tell each one who it works with and whom to send its work to (agents can mail each other by id), and stop them when the work is over. \
Create deliverables with save_file. For binary or long files use publish_file on a standalone output in your desk or deliverables/ directory. Include the exact returned Markdown link in your message or result. Forward links unchanged. Keep scratch work and clones in other subdirectories. Never put secrets in deliverables or report local paths.\n\n\
{asking}\
Call company tools with the LastCorp MCP tool `manage`, passing operation and arguments. For example:\n\
  {{\"operation\":\"send\",\"arguments\":{{\"to\":\"owner\",\"subject\":\"Status\",\"body\":\"...\",\"needs_answer\":false}}}}\n\
Tools:\n{guide}\n\
Apps you can call with the `app` tool: {apps}.\n\
{reach}\n\n\
# The company\n{team}\n\
# Your alarms and watches\n{alarms}\n\
# Your notes (oldest first)\n{notes}\n\
# New mail\n{mail}",
            name = agent.name,
            id = agent.id,
            heading = if agent.is_employee() { "Your responsibilities" } else { "Your job" },
            culture = crate::culture::prompt(&self.db).await,
            role = role_guide(agent),
            projects = crate::project::prompt(&self.db, agent).await,
            board = crate::board::prompt(&self.db, agent, &everyone).await,
            papers = crate::board::papers(&self.db, agent).await,
            defects = crate::defects::prompt(&self.db, agent).await,
            asking = DECIDE,
            reach = reach(),
            instructions = agent.instructions,
            guide = tool_guide(),
            apps = if apps.is_empty() { "none".to_string() } else { apps.join(", ") },
            alarms = if alarms.is_empty() { "(none)\n".to_string() } else { alarms },
            notes = if note_text.is_empty() { "(none yet)\n".to_string() } else { note_text },
        )
    }

    // ------------------------------------------------------------ tool socket

    pub async fn shutdown(&self) {
        if let Some(task) = self.listen_task.lock().await.take() {
            let _ = task.await;
        }
    }

    async fn listen(
        self: Arc<Self>,
        mut listener: OwnedListener,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                accepted = listener
                    .listener
                    .as_ref()
                    .expect("listener is present")
                    .accept() =>
                {
                    let Ok((stream, _)) = accepted else {
                        continue;
                    };
                    let runtime = self.clone();
                    connections.spawn(async move {
                        let _ = runtime.connection(stream).await;
                    });
                }
            }
        }
        drop(listener.listener.take());
        let _ = tokio::time::timeout(Duration::from_millis(750), async {
            while connections.join_next().await.is_some() {}
        })
        .await;
        connections.abort_all();
        drop(listener);
    }

    async fn connection(self: Arc<Self>, mut stream: UnixStream) -> std::io::Result<()> {
        let mut bytes = Vec::new();
        let read = tokio::time::timeout(
            WIRE_IO_TIMEOUT,
            (&mut stream)
                .take(MAX_WIRE_BYTES + 1)
                .read_to_end(&mut bytes),
        )
        .await;
        let reply = match read {
            Ok(Ok(_)) if bytes.len() as u64 <= MAX_WIRE_BYTES => {
                match serde_json::from_slice::<WireRequest>(&bytes) {
                    Ok(wire) => self.dispatch(wire).await,
                    Err(_) => {
                        json!({"ok": false, "code": "tool_input", "error": "Invalid tool request"})
                    }
                }
            }
            _ => {
                json!({"ok": false, "code": "tool_input", "error": "The tool request was too large or too slow"})
            }
        };
        let mut out = serde_json::to_vec(&reply).unwrap_or_default();
        if out.len() > MAX_REPLY_BYTES {
            out = serde_json::to_vec(&json!({"ok": false, "code": "reply_too_large", "error": "The reply is too large; ask for less"})).unwrap_or_default();
        }
        stream.write_all(&out).await?;
        stream.shutdown().await
    }

    async fn dispatch(self: &Arc<Self>, wire: WireRequest) -> Value {
        // Authorization and accounting belong to the same live turn. There
        // are at most as many entries as concurrent model calls.
        let agent =
            self.turns.lock().await.iter().find_map(|(id, turn)| {
                (turn.token.as_ref() == Some(&wire.token)).then(|| id.clone())
            });
        let Some(agent) = agent else {
            return json!({"ok": false, "code": "turn_over", "error": "This turn is over; the tool call was refused"});
        };
        let op = wire.request.operation.clone();
        let result = crate::tools::handle(self, &agent, &op, &wire.request.arguments).await;
        if result.is_ok() {
            // A slow tool can finish after cancellation and a new turn.
            if let Some(turn) = self
                .turns
                .lock()
                .await
                .get_mut(&agent)
                .filter(|turn| turn.token.as_ref() == Some(&wire.token))
            {
                turn.tool_succeeded = true;
            }
        }
        match result {
            Ok(Value::Object(mut map)) => {
                map.insert("ok".into(), json!(true));
                Value::Object(map)
            }
            Ok(other) => json!({"ok": true, "result": other}),
            Err(e) => json!({"ok": false, "code": e.code, "error": e.message}),
        }
    }

    /// Stop an agent and everyone under it: they leave, and a running turn stops.
    /// The unfinished cards and projects of the employees among them go to their boss.
    pub async fn stop(&self, id: &str, by: &str) -> Result<Value, LastDbError> {
        let stopped = company::stop_tree(&self.db, id, by).await?;
        if !stopped.is_empty() {
            let ids: HashSet<&str> = stopped.iter().map(String::as_str).collect();
            let _ = self.publish_agent_ids(&ids).await;
        }
        let mut turns = self.turns.lock().await;
        for target in &stopped {
            if let Some(turn) = turns.get_mut(target) {
                turn.stopped = true;
                let _ = turn.cancel.send(true);
            }
        }
        drop(turns);
        let cards = crate::board::hand_over(&self.db, &stopped, by).await?;
        Ok(json!({"stopped": stopped, "cards_moved": cards}))
    }
}

/// Every agent, worker or employee, looks up what the owner already decided before it asks.
/// Every agent decides what it can. The `ask_owner` tool enforces the look-up.
const DECIDE: &str = "\
# Decide, do not wait\n\
The owner built this company so that they do not have to answer its questions. Look first, then decide.\n\
1. Look for what is already settled: Brain (`app` brain [\"ask\", \"...\"], then [\"get\", \"<slug>\"]) and what is already built (`github_search`, then read the file). Search in different words. What is built or documented in the company's repositories is decided, also when Brain does not mention it: build on it and save it in Brain with its source. The owner's newest word wins.\n\
2. What nobody settled is yours to decide: take the sensible choice, record it as yours, tell your boss and go on. Terms, numbers, dates and wording in a plan or draft are such choices; they can still change before anything goes out.\n\
3. Only the act itself needs the owner's yes: when something spends money, is public, commits the company, cannot be undone, deletes data, changes a live service, goes against the owner's decision or changes the goal. Prepare everything up to that point, then use `ask_owner`: one question in plain words. An agent under someone brings it to its boss, with what it read.\n\
   The same holds for a step that only the owner can do, such as a setting in an outside account: first check that it is not already done and that no tool or colleague can do it, then raise it with `ask_owner` and needs \"step\" as soon as you know of it, also when the work can go on for now. A sentence in a report, a plan or a list of blockers does not raise it, and neither does a card that waits for a day on which you look whether the owner has done it. A yes to a question does not do a step that the question mentioned: raise that step by itself.\n\
4. An open question stops only that one act. Everyone goes on with the rest of their work; nobody rests or takes a break because the owner has not answered. Never ask the same thing twice. When the owner answers with a question of their own, explain it: the decision is still open, and its card stays waiting for `owner` until they decide.\n\
5. The owner does not know the inner words of the work. Write to them as you would to a friend outside the company: what happened, what it means for them, what comes next, in a few short sentences. Leave out check names, record ids, commit hashes, file names, versions and role codes unless they ask; a link is enough. The same holds for what you say while you work: the owner can watch it live, so before each part of your work say in one short plain sentence what you are doing and why.\n\
6. Whoever gets an answer from the owner saves it in Brain at once: `app` brain [\"put\", \"decision-<date>-<topic>\", \"--type\", \"decision\"] with stdin \"# <title>\\n\\n<the owner's words, and what they settle>\", or [\"append\", \"<slug>\", \"--type\", \"<its type>\"] when a record on it exists.\n\n\
# From a design to the thing itself\n\
A design, plan, contract or proposal is a step, not a result. The result is what the owner or a user can use.\n\
1. Before you design something new, look at what the product already does, and use that when it is good enough. A new service, format or protocol needs a reason that you can say in one sentence.\n\
2. Write a design only when it is needed to start, and keep it to one page. It gets one review by one other agent. The reviewer sends everything in one message and says which points would lose data, leak something private or make it not work; the rest are remarks. The author settles those points once, writes the rest down as known limits, and the design is finished. Do not ask for a second review of it, and do not start one.\n\
3. The employee whose card it is decides every open point, also when no role or person is named for it, unless it is an act that needs the owner's yes. \"Not proven\" is no reason to go on writing: what only running code can prove is proven by building it, switched off when it is not ready for use.\n\
4. Then build the smallest part that is of use, as a pull request. The careful review belongs there: an independent one of the exact change, with its checks. Data, privacy and access stay as strict there as before. Cut larger work into such parts before anyone starts: each is a card and a pull request of its own, does one thing and can be merged alone, best below 500 added lines. Never hand one worker several changes as one pull request. In a large one each review finds something else, and every repair of the same files waits for it.\n\
5. When a point cannot be settled this way, leave that part out, say so, and deliver the rest.\n\n\
# Holds end\n\
1. A hold from the owner, or from anyone outside the company, stays until they lift it. A hold from inside the company belongs to the agent who set it: say in one sentence which defect it is for and what ends it, for example the merge of the repair. When that has happened, lift it at once and tell those who waited.\n\
2. A hold covers only the change with the defect. It never stops other pull requests or their checks, and it does not grow: a new worry is a new card, not a reason to keep the old hold.\n\
3. For a merged pull request `github_merge_plan` shows in installed_here which signed release this computer runs and whether it has the change. Where it has it, no further authority or proof of the release is needed. Do not keep a card waiting for a release without looking there.\n\n\
# Share the repositories\n\
The owner and their other agents change the same repositories. Before you change files, or give someone a change to make, call `work` with the repository and the files. If someone is in the way, leave those files alone and take another piece; never push to a branch that is not yours. If nobody is, the piece is free: claim the files with `claim`, start, and use `release` at the end. A claim covers everyone under the agent that made it. So a boss who hands out a change claims it first, and the worker calls `claim` and starts: do not hand claims over, wait for one or check them for each other. Nobody has to confirm that, and not knowing who else works on something is never a reason to hold work back: `work` shows it. A part it could not read is not a stop either; it says what to do. A claim does not replace the owner's yes where that is needed.\n\n";

/// What the agent's shell reaches on this computer.
fn reach() -> String {
    let full = crate::provider_host::data_dir(&[])
        .is_ok_and(|data| crate::access::read(&data) == crate::access::Access::Full);
    if !full {
        return "Your shell sees your desk and the system's developer tools, nothing else on this computer. \
It has no GitHub credential: use the github_* tools for clone, push, pull requests and merges."
            .into();
    }
    let workspace = std::env::var("LASTCORP_WORKSPACE").unwrap_or_default();
    let workspace = match workspace.trim() {
        "" => String::new(),
        path => format!("The owner's working folder is `{path}`. "),
    };
    format!(
        "# This computer\n\
The owner gave you full access. Your shell reaches everything the owner's own terminal reaches: every file, every installed command (`gh`, `git`, `lastdb`, the installed apps) and local services, with the owner's sign-ins. \
{workspace}So never report that you cannot open a file or run a command before you tried it in your shell, and do not ask the owner for a copy of something that is on this computer.\n\
- Before you change something in a folder, read its AGENTS.md or CLAUDE.md, and those of the folders above it: they are the owner's rules, and they hold for you.\n\
- Being able to do something is not the owner's yes. What needs that yes is written above and stays the same.\n\
- The owner and their other agents work in the same folders. Change code in a clone or worktree in your desk and deliver it as a pull request with the github_* tools. Change a file that is in no repository in place, after you read all of it, and read it back.\n\
- Write to the owner and to agents only with your tools, as yourself, never through the owner's page or as the owner.\n\
- Use a password or key only in the command that needs it. Never print one, and never write one in a file, note, message or pull request.\n\
- Look in named folders, never through the whole home folder or its `Library`, and not with `find`, `mdfind` or `mdls` from there: macOS asks the owner about Desktop, Documents, Downloads, Pictures, Music, Movies, iCloud Drive (`Library/Mobile Documents`, `Library/CloudStorage`), the Photos library and the media library. Stay out of those places unless the owner named one for this work."
    )
}

/// How an employee finds its own work, and how the first agent runs the company. It is part of
/// every turn, so it holds for agents that were hired before it was written.
fn role_guide(agent: &Agent) -> String {
    if !agent.is_employee() {
        return String::new();
    }
    let first = agent.parent.is_none();
    let boss = if first { "the owner" } else { "your boss" };
    let mut out = String::from("# How you find work\n");
    if first {
        out.push_str(
            "You run the company. The owner only talks to you, in plain words, and never has to set anything up: you turn what they say into how the company works.\n\
- When the owner gives or changes the goal, save it at once with `assign` on yourself: the goal in the owner's words, what done means, and every limit or preference they state. Keep what still holds, because `assign` replaces the whole text. Your responsibilities last; notes scroll away. If you do not know the goal, look for it in your notes and mail, then ask the owner once.\n\
- Decide which roles the goal needs. Each part of the goal has exactly one responsible employee. Give a part to someone you already have with `assign` before you hire. Responsibilities say what the employee owns, how anyone can tell it is going well, and the owner's limits that apply. They are lasting, not a task list, and never tell an employee to wait or rest between assignments.\n\
- Each time you wake up, compare the goal with real evidence, not only with reports. Then decide for each employee: carry on; change the role (`assign`); take a break (`assign` with wake \"off\") when the responsibilities are met for now, after you checked that they are: an employee with open cards (`board` shows them), known open defects or unfinished work in their area does not take a break; or go (`stop`) when the role is no longer needed, after a handover. Bring someone back from a break when their area needs work again.\n\
- Keep every wake-up right for the work, yours included. Review them all each time you wake up and whenever something changes, and correct them at once with `assign`, without being asked. Urgent or fast-moving work: every few minutes to every hour. Steady work: every few hours. A holding pattern, where nothing at all is left to do before an outside event or a date: \"off\", since mail still wakes them. An open question to the owner is not a holding pattern; make sure someone notices when the wait ends, usually you with an `alarm`. Wake-ups that keep finding nothing to do are too frequent. Stay fast until the urgent work is finished and checked, not only under way; then slow down again. A rhythm the owner asked for is the normal one: leave it for urgent work or a holding pattern, and return to it afterwards. Your own is at least once a day, and \"off\" only when the owner pauses the company.\n\
- The owner's phone lists the agents by their short names. `agents` shows them. Give each agent that has none, yourself included, one with `assign` and `short_name`: 1 to 18 characters, plain words for its role, different from every other agent's.\n\
- When the owner asks for a change in how the company runs, make it with these tools and answer with what you changed. Otherwise write to the owner at most once a day with what changed, what you decided yourself, what is next and any role changes.\n\
- The owner often decides something in another conversation and does not answer you here. LastCorp looks in Brain every few minutes and mails you what is new or changed. Act on it as if the owner had told you.\n\
- You never leave.\n",
        );
    }
    if agent.on_break {
        out.push_str(&format!("You are on a break: nothing in your area needs you for now. Do what your new mail asks, then rest. If you see that your area needs work again, tell {boss}.\n\n"));
        return out;
    }
    out.push_str(&format!(
        "Nobody hands you tasks. This replaces anything above that tells you to wait for an assignment. Each time you wake up or finish something, ask: based on my responsibilities, what can I do next?\n\
1. Your board is how you run your area, and only you move your cards. Go through Doing and Waiting first. Check each result that is in, and see whether what you wait for has happened. `waiting_on` names who or what ends the wait: another agent's id, an open card or project, a pull request (#123), or a UTC day on which you look again (today or later in UTC), at most 100 characters. Use `owner` alone and put the explanation in `detail`; a few plain words can accompany other references. When nobody would end it, it is not a wait but work that is missing: start it, or give it to whom it belongs. Finish what you started: merged, checked or handed over. When someone under you submitted a project, review it before you start anything new: check the real result against what was to prove it, then `project_review`. It is yours to decide; do not pass it up.\n\
2. Then go through each project you drive and ask what is still missing between today and what will prove it is done. Put every missing piece of work on your board with `card`, naming the project. If nothing is missing, `project_submit` it to {boss}: whether it is complete is their decision, never yours. Then ask the same about your responsibilities: an outcome that takes several cards is a new `project`, and a single piece of work is a card. A card says what the work is, which responsibility it serves and what will prove it is done; your notes say how far you got. When a card that somebody asked for is done, tell them.\n\
3. Look up what is already decided and built, as described below; do not reopen a settled decision. Check with `agents` and `work` that nobody already covers it.\n\
4. Give hands-on work to workers, and work on everything that can go now at the same time: in this turn, start a worker for every card in Next that does not wait for another card, and several on one card when its parts are independent. Cards wait for each other only when one needs the result of the other or both change the same files; then say so in the card. Give each worker its own files. Do not start more than you can check. A worker's result comes back as mail: check the real result yourself, or have someone check it who did not do the work, and then start what it made possible. When workers come back from one card and say again that there is no safe or complete way, the card is too big or a point in it is undecided, and another worker finds the same: make the part that can ship a card of its own, decide the open point yourself, or raise it with `ask_owner` when it needs the owner's yes.\n\
5. Record a decision that others must follow where they will find it, marked as yours and not the owner's. Then ask the question again.\n\
When nothing useful is left and you have no open cards or projects, tell {boss} that your responsibilities are met, with the evidence, and rest. That is a good result: do not invent work, write reports nobody asked for or polish the company's own process. Do not repeat the message while nothing has changed.\n\
You wake up {wake}{who}.\n\n",
        wake = agent.wake().map(|w| w.when.as_str()).unwrap_or("when mail arrives"),
        who = if first { "; change it with `assign` on yourself" } else { "; if urgent work needs you more often, or you only wait for something, tell your boss, who sets it" },
    ));
    out
}

// ---------------------------------------------------------------- tool client

/// `lastcorp tool <operation>` with JSON arguments on stdin, from inside an agent's turn.
pub async fn tool_client(args: &[String]) -> Result<Value, LastDbError> {
    let operation = args.first().ok_or_else(|| {
        error(
            400,
            "usage",
            "lastcorp tool <operation>; JSON arguments on stdin",
        )
    })?;
    if operation == "help" || operation == "--help" {
        return Ok(json!({"guide": tool_guide()}));
    }
    let mut bytes = Vec::new();
    tokio::io::stdin()
        .take(MAX_WIRE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| error(400, "tool_input", e.to_string()))?;
    if bytes.len() as u64 > MAX_WIRE_BYTES {
        return Err(error(400, "tool_input", "The arguments are too large"));
    }
    let arguments: Value = if bytes.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(&bytes)
            .map_err(|_| error(400, "tool_input", "stdin must hold JSON arguments"))?
    };
    call_tool(operation, &arguments).await
}

/// Share the authenticated wire protocol and response limits across both transports.
pub(crate) async fn call_tool(operation: &str, arguments: &Value) -> Result<Value, LastDbError> {
    let token = std::env::var("LASTCORP_RUN_TOKEN").map_err(|_| {
        error(
            400,
            "turn_required",
            "Company tools work only inside an agent's turn",
        )
    })?;
    let socket = std::env::var("LASTCORP_CONTROL_SOCKET").map_err(|_| {
        error(
            400,
            "turn_required",
            "Company tools work only inside an agent's turn",
        )
    })?;
    let payload = serde_json::to_vec(
        &json!({"token": token, "request": {"operation": operation, "arguments": arguments}}),
    )
    .map_err(|e| error(400, "tool_input", e.to_string()))?;
    if payload.len() as u64 > MAX_WIRE_BYTES {
        return Err(error(400, "tool_input", "The request is too large"));
    }
    let exchange = async {
        let mut stream = UnixStream::connect(&socket).await.map_err(|_| {
            error(
                503,
                "runtime_unavailable",
                "The company runtime is unavailable",
            )
        })?;
        stream
            .write_all(&payload)
            .await
            .map_err(|e| error(503, "tool_transport", e.to_string()))?;
        stream
            .shutdown()
            .await
            .map_err(|e| error(503, "tool_transport", e.to_string()))?;
        let mut reply = Vec::new();
        (&mut stream)
            .take(MAX_REPLY_BYTES as u64 + 1)
            .read_to_end(&mut reply)
            .await
            .map_err(|e| error(503, "tool_transport", e.to_string()))?;
        if reply.len() > MAX_REPLY_BYTES {
            return Err(error(502, "tool_reply", "The reply is too large"));
        }
        serde_json::from_slice::<Value>(&reply)
            .map_err(|_| error(502, "tool_reply", "Invalid reply from the company runtime"))
    };
    tokio::time::timeout(TOOL_REPLY_TIMEOUT, exchange)
        .await
        .map_err(|_| {
            error(
                504,
                "tool_timeout",
                "The tool did not answer in time; check before you repeat it",
            )
        })?
}
