//! Connect a phone: this computer's part of the handshake.
//!
//! The phone is a LastDB node of its own, and the Devices app owns it: Devices makes the
//! phone's node key, lets that key write the chat database, and keeps the phone on the
//! owner's list of devices. This computer shows the code, which holds the key's seed and the
//! share link of the chat database. The phone opens its node with the seed, joins the chat
//! database and writes a hello record on its side. The hello record is how this computer
//! knows that the phone is connected: the record of the side that the database says was
//! created by that side's own node key. Every member with the write role can write a record
//! at any key, so a hello with another creator, or with none, does not count.
//!
//! What decides is in the database, not in this process. A code's grant is a trial: it ends
//! by itself and is not renewed. A member with a trial grant and a hello of its own is a
//! phone that connected, and its grant is renewed from the moment this computer sees that:
//! when the page asks, when the phones are listed, and at the start. Removing a member
//! writes a renewal end in the past, so a removed phone is never taken for a trial.
//!
//! The seed and the code are secrets. They are made for one answer to the owner's page and
//! wiped when that answer is built; nothing here logs them, stores them or puts them in an
//! error. What stays in memory until the connection ends is the node key, which is public.
use crate::company::{self, error};
use crate::lastdb::{LastDbClient, LastDbError, Member, StoredRecord};
use crate::schemas::SCHEMA_CHAT_THREAD;
use crate::time_util::now_epoch_ms;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use qrcode::render::svg;
use qrcode::{EcLevel, QrCode};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use zeroize::Zeroizing;

/// The start of the code. A reader refuses any other start.
const CODE_PREFIX: &str = "lastcorp-connect-v1.";
/// The hash of every hello record. It is not an agent id.
const HELLO_HASH: &str = "company";
/// The start of a phone's side.
const SIDE_PREFIX: &str = "p-";
/// The characters of a node key in a side.
const SIDE_HEX: usize = 8;
/// How long a code can be used.
const CODE_LIFE: Duration = Duration::from_secs(300);
/// How long the grant of a code lasts before its phone says hello. Removing a member only
/// stops renewal, so this is what ends the access of a code that nobody used. Each look for
/// the phone's hello reads the chat database, which asks Direct Sync to check for new writers
/// within seconds rather than waiting for its idle timer.
const TRIAL_MINUTES: u64 = 10;
const TRIAL_MS: u64 = TRIAL_MINUTES * 60 * 1000;
/// A trial is not renewed in its last seconds: a renewal that is signed after the trial's
/// end would be a new grant.
const TRIAL_MARGIN_MS: u64 = 10 * 1000;
/// How often a late hello is looked for, from the end of the code's life to the trial's end.
const LATE_LOOK: Duration = Duration::from_secs(20);
/// How long before the end of a trial the last look for a late hello is.
const LAST_LOOK_MS: u64 = 30 * 1000;
/// How long the grant of a phone that said hello is renewed.
const RENEW_DAYS: u64 = 365;
const RENEW_MS: u64 = RENEW_DAYS * 24 * 60 * 60 * 1000;
/// The name of a phone on the owner's list of devices. A second one is "iPhone 2".
const DEVICE_NAME: &str = "iPhone";

#[derive(Clone)]
pub struct Phones(Arc<Inner>);

struct Inner {
    /// The chat database.
    db: LastDbClient,
    /// The database of the company's records, which no phone can write.
    company: LastDbClient,
    /// The chat records have a database of their own. A phone gets the whole database it
    /// joins, so it joins no database that also holds the company's records.
    separate: bool,
    stage: Mutex<Stage>,
    /// The number of the newest code.
    codes: AtomicU64,
    /// Held by every start and every end of a connection, and by everything that renews a
    /// grant, so that they run one at a time.
    flow: tokio::sync::Mutex<()>,
    /// This computer's node key, once it is known.
    own: Mutex<Option<String>>,
}

/// Proof that the caller holds `flow`.
type Flow<'a> = tokio::sync::MutexGuard<'a, ()>;

#[derive(Default)]
enum Stage {
    #[default]
    None,
    Pending(Pending),
    Connected {
        side: String,
    },
    Expired {
        side: String,
        /// The code's life ended without a hello, and its trial may still be in force: a
        /// hello that arrives before the trial ends still connects the phone.
        late: Option<Pending>,
    },
}

/// A code that was shown and not used yet. The seed is not here.
#[derive(Clone)]
struct Pending {
    /// Tells this code from a later one.
    id: u64,
    node_key: String,
    side: String,
    expires_at_ms: u64,
    /// Until when a hello makes this computer renew the grant.
    trial_ends_ms: u64,
}

/// What the owner's page gets once for a new code.
pub struct Shown {
    pub code: Zeroizing<String>,
    pub qr_svg: String,
    pub side: String,
    pub expires_at_ms: u64,
}

impl Phones {
    /// `chat` is the chat database, `company` the database of the company's records.
    pub fn new(chat: LastDbClient, company: &LastDbClient) -> Self {
        let separate = chat.is_separate_from(company);
        Self(Arc::new(Inner {
            db: chat,
            company: company.clone(),
            separate,
            stage: Mutex::default(),
            codes: AtomicU64::new(0),
            flow: tokio::sync::Mutex::new(()),
            own: Mutex::default(),
        }))
    }

    fn stage(&self) -> MutexGuard<'_, Stage> {
        self.0.stage.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The code whose phone can still connect: the pending one, or one whose life ended
    /// while its trial has not.
    fn waiting(&self) -> Option<Pending> {
        match &*self.stage() {
            Stage::Pending(code)
            | Stage::Expired {
                late: Some(code), ..
            } => Some(code.clone()),
            _ => None,
        }
    }

    /// Make a new code: a new node key that may write the chat database, and the share link
    /// of that database. A code that was shown before and not used stops working first.
    pub async fn start(&self) -> Result<Shown, LastDbError> {
        if !self.0.separate {
            return Err(error(
                409,
                "chat_database_shared",
                "Your conversations are in the same database as the rest of the company's \
                 records, and a phone gets everything in the database it joins. Give the \
                 conversations a database of their own first: see LASTCORP_CHAT_DATABASE in \
                 the README.",
            ));
        }
        let flow = self.0.flow.lock().await;
        if let Some(old) = self.waiting() {
            // A phone that said hello while no page asked keeps its access.
            if self.hello(&old.node_key).await?.is_some() && now_epoch_ms() < old.trial_ends_ms {
                self.keep(&flow, &old.node_key).await?;
                *self.stage() = Stage::Connected { side: old.side };
            } else {
                // The owner asked for another code: this one is removed, so that no later
                // hello counts for it.
                self.end_grant(&old.node_key).await?;
                *self.stage() = Stage::Expired {
                    side: old.side,
                    late: None,
                };
            }
        }
        // From before the grant is signed, so that it is not after the grant's end.
        let trial_ends_ms = now_epoch_ms() + TRIAL_MS - TRIAL_MARGIN_MS;
        let made = self.new_device().await?;
        let node_key = made.node_key.clone();
        let side = side_of(&node_key);
        let shown = match made.shown_code() {
            Ok((code, qr_svg)) => {
                let expires_at_ms = now_epoch_ms() + CODE_LIFE.as_millis() as u64;
                Shown {
                    code,
                    qr_svg,
                    side: side.clone(),
                    expires_at_ms,
                }
            }
            Err(e) => {
                // No code was shown, so nothing can use the grant: end it now.
                if let Err(undo) = self.end_grant(&node_key).await {
                    eprintln!(
                        "lastcorp: phone: the unused access of {side} could not be ended: {}",
                        undo.code
                    );
                }
                return Err(e);
            }
        };
        let id = self.0.codes.fetch_add(1, Ordering::Relaxed) + 1;
        let expires_at_ms = shown.expires_at_ms;
        *self.stage() = Stage::Pending(Pending {
            id,
            node_key,
            side,
            expires_at_ms,
            trial_ends_ms,
        });
        tokio::spawn(self.clone().expire_later(id, expires_at_ms, trial_ends_ms));
        Ok(shown)
    }

    /// A new phone on the owner's list of devices, with a trial grant of the chat database.
    async fn new_device(&self) -> Result<NewDevice, LastDbError> {
        let database = self.0.db.database_selector().ok_or_else(|| {
            error(
                409,
                "chat_database_shared",
                "The conversations have no database of their own.",
            )
        })?;
        let answer = Zeroizing::new(
            devices(&[
                "add",
                "--kind",
                "ios",
                "--name",
                DEVICE_NAME,
                "--next-name",
                "--database",
                &format!("{database}:write"),
                "--trial-minutes",
                &TRIAL_MINUTES.to_string(),
                "--json",
            ])
            .await?,
        );
        NewDevice::read(&answer)
            .ok_or_else(|| error(502, "phone_connect", "The Devices app gave no usable code."))
    }

    /// Watch code `id` in the background, whether or not a page asks for the state. While the
    /// code is still live, periodic reads of its hello wake Direct Sync so an idle Mac sees a
    /// new phone soon. After the code's life ends, the page is told that the code ended; the
    /// trial grant is not removed so a hello that arrives a little late still connects the
    /// phone until the trial ends.
    async fn expire_later(self, id: u64, expires_at_ms: u64, trial_ends_ms: u64) {
        loop {
            let left = Duration::from_millis(expires_at_ms.saturating_sub(now_epoch_ms()));
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left.min(LATE_LOOK)).await;
            if now_epoch_ms() >= expires_at_ms {
                break;
            }
            if !self.check_pending(id).await {
                return;
            }
        }
        if !self.look(id, false).await {
            return;
        }
        let last_look = trial_ends_ms.saturating_sub(LAST_LOOK_MS);
        loop {
            let left = Duration::from_millis(last_look.saturating_sub(now_epoch_ms()));
            tokio::time::sleep(left.min(LATE_LOOK)).await;
            let last = now_epoch_ms() >= last_look;
            if !self.look(id, last).await {
                return;
            }
        }
    }

    /// Look for the hello of a live code without expiring the code when none has arrived yet.
    /// True while the code still waits for one.
    async fn check_pending(&self, id: u64) -> bool {
        let flow = self.0.flow.lock().await;
        let Some(code) = self.waiting().filter(|code| code.id == id) else {
            return false;
        };
        match self.connect(&flow, &code).await {
            Ok(true) => false,
            Ok(false) => true,
            Err(e) => {
                eprintln!(
                    "lastcorp: phone: the hello of {} could not be answered ({})",
                    code.side, e.code
                );
                true
            }
        }
    }

    /// Look for the hello of code `id` and settle the code: connected with a hello, else
    /// expired. After the `last` look nothing waits for a hello any more. True while the
    /// code still waits for one.
    async fn look(&self, id: u64, last: bool) -> bool {
        let flow = self.0.flow.lock().await;
        let Some(code) = self.waiting().filter(|code| code.id == id) else {
            return false;
        };
        match self.connect(&flow, &code).await {
            Ok(true) => return false,
            Ok(false) => {}
            // A later look, or the next list of the phones, tries again.
            Err(e) => eprintln!(
                "lastcorp: phone: the hello of {} could not be answered ({})",
                code.side, e.code
            ),
        }
        *self.stage() = Stage::Expired {
            side: code.side.clone(),
            late: (!last).then_some(code),
        };
        !last
    }

    /// Renew the grant of `code` when its phone said hello and its trial has not ended.
    /// The caller holds `flow` and has read `code` from the stage while holding it, so no
    /// newer code, removal or other look ended this code since.
    async fn connect(&self, flow: &Flow<'_>, code: &Pending) -> Result<bool, LastDbError> {
        if now_epoch_ms() >= code.trial_ends_ms || self.hello(&code.node_key).await?.is_none() {
            return Ok(false);
        }
        self.keep(flow, &code.node_key).await?;
        *self.stage() = Stage::Connected {
            side: code.side.clone(),
        };
        Ok(true)
    }

    /// The phone said hello: its grant is renewed from now on. The end of the renewal.
    async fn keep(&self, _flow: &Flow<'_>, node_key: &str) -> Result<u64, LastDbError> {
        let until = now_epoch_ms() + RENEW_MS;
        let days = RENEW_DAYS.to_string();
        match devices(&["confirm", node_key, "--renew-days", &days, "--json"]).await {
            Ok(answer) => return Ok(confirmed_until(&answer).unwrap_or(until)),
            Err(e) if e.code == "phone_connect" && !on_device_list(node_key).await? => {}
            Err(e) => return Err(e),
        }
        // A phone from before Devices kept the list is not on it. Never renew a trial whose
        // access has ended or is in its last seconds, or a grant that already has a renewal.
        if !self.trial_in_force(node_key).await? {
            return Err(error(
                409,
                "phone_trial_ended",
                "This code's trial access has ended. Show a new code and scan it again.",
            ));
        }
        self.0
            .db
            .grant_write(node_key, None, Some(until))
            .await
            .map_err(readable)?;
        Ok(until)
    }

    async fn end_grant(&self, node_key: &str) -> Result<bool, LastDbError> {
        // Devices stops the grant and takes the phone off the owner's list.
        match devices(&["remove", node_key, "--json"]).await {
            Ok(_) => return Ok(true),
            Err(e) if e.code == "phone_connect" && !on_device_list(node_key).await? => {}
            Err(e) => return Err(e),
        }
        // A phone from before Devices kept the list is not on it. A key that holds no grant
        // needs no removal.
        self.0.db.remove_member(node_key).await.map_err(readable)
    }

    /// Whether `node_key` holds an unconfirmed trial grant on the chat database that is not
    /// yet in its last seconds.
    async fn trial_in_force(&self, node_key: &str) -> Result<bool, LastDbError> {
        let now = now_epoch_ms();
        let members = self.0.db.members().await.map_err(readable)?;
        Ok(members.iter().any(|member| {
            member.key == node_key
                && member.renew_until_ms.is_none()
                && member.until_ms.saturating_sub(TRIAL_MARGIN_MS) > now
        }))
    }

    /// The time in the hello record of the phone with `node_key`. Only the record that the
    /// database says this node key created counts: any member can write a record at the
    /// key of another side, but not as that side's key.
    async fn hello(&self, node_key: &str) -> Result<Option<String>, LastDbError> {
        let row = self
            .0
            .db
            .read_one(SCHEMA_CHAT_THREAD, HELLO_HASH, Some(&side_of(node_key)))
            .await?;
        Ok(row.and_then(|row| hello_time(&row, node_key)))
    }

    /// This computer's node key: the creator of the first agent's record, which this
    /// computer writes at its start in a database that no phone can write.
    async fn own_key(&self) -> Option<String> {
        if let Some(own) = self.0.own.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Some(own);
        }
        let own = company::first_writer(&self.0.company).await.ok()??;
        *self.0.own.lock().unwrap_or_else(|e| e.into_inner()) = Some(own.clone());
        Some(own)
    }

    /// The members of the chat database other than this computer, after the grant of every
    /// member with a trial and a hello of its own was renewed. This is what connects a phone
    /// whose hello no code in memory waited for: after a start of this program, or after
    /// the code's life.
    async fn members(&self, flow: &Flow<'_>) -> Result<Vec<Member>, LastDbError> {
        let mut members = self.0.db.members().await.map_err(readable)?;
        if let Some(own) = self.own_key().await {
            members.retain(|member| member.key != own);
        }
        for member in &mut members {
            // A renewal end, also one in the past (a removed member), is no trial, and a trial
            // in its last seconds is not renewed.
            if member.renew_until_ms.is_some()
                || member.until_ms.saturating_sub(TRIAL_MARGIN_MS) <= now_epoch_ms()
                || self.hello(&member.key).await?.is_none()
            {
                continue;
            }
            match self.keep(flow, &member.key).await {
                Ok(until) => member.renew_until_ms = Some(until),
                Err(e) => {
                    eprintln!(
                        "lastcorp: phone: the hello of {} could not be answered ({})",
                        side_of(&member.key),
                        e.code
                    );
                    continue;
                }
            }
            let mut stage = self.stage();
            let code = match &*stage {
                Stage::Pending(code)
                | Stage::Expired {
                    late: Some(code), ..
                } => code,
                _ => continue,
            };
            if code.node_key == member.key {
                let side = code.side.clone();
                *stage = Stage::Connected { side };
            }
        }
        Ok(members)
    }

    /// From the start of this program: renew the grant of each phone that says hello for a
    /// code that the program has forgotten. Such a hello can still be on its way, so this
    /// looks until every trial from before the start has ended.
    pub async fn recover(&self) {
        if !self.0.separate {
            return;
        }
        let until = now_epoch_ms() + TRIAL_MS;
        loop {
            {
                let flow = self.0.flow.lock().await;
                if let Err(e) = self.members(&flow).await {
                    eprintln!(
                        "lastcorp: phone: the phones could not be read after the start ({})",
                        e.code
                    );
                }
            }
            if now_epoch_ms() >= until {
                return;
            }
            tokio::time::sleep(LATE_LOOK).await;
        }
    }

    /// Where the connection is: none, pending, connected or expired. Never the code.
    pub async fn status(&self) -> Value {
        if let Some(code) = self.waiting() {
            // A look without `flow` first, so that the page's questions do not wait.
            if matches!(self.hello(&code.node_key).await, Ok(Some(_))) {
                let flow = self.0.flow.lock().await;
                // Again, now that nothing else can end the code.
                if let Some(code) = self.waiting().filter(|now| now.id == code.id) {
                    // After a failure the next question of the page tries again.
                    if let Err(e) = self.connect(&flow, &code).await {
                        eprintln!(
                            "lastcorp: phone: the hello of {} could not be answered ({})",
                            code.side, e.code
                        );
                    }
                }
            }
        }
        let now = now_epoch_ms();
        // While this is above 0, a hello can still connect the phone of an expired code.
        let waits = |code: &Pending| code.trial_ends_ms.saturating_sub(now).div_ceil(1000);
        match &*self.stage() {
            Stage::None => json!({"state": "none"}),
            Stage::Pending(pending) => {
                let left = pending.expires_at_ms.saturating_sub(now);
                if left == 0 {
                    json!({"state": "expired", "side": pending.side,
                        "waits_seconds": waits(pending)})
                } else {
                    json!({"state": "pending", "side": pending.side,
                        "seconds_left": left.div_ceil(1000),
                        "expires_at": pending.expires_at_ms / 1000})
                }
            }
            Stage::Connected { side } => json!({"state": "connected", "side": side}),
            Stage::Expired { side, late } => json!({"state": "expired", "side": side,
                "waits_seconds": late.as_ref().map_or(0, waits)}),
        }
    }

    /// The phones that hold the chat database, newest first: every member other than this
    /// computer whose grant is or was renewed. The list comes from the grants, which only
    /// this computer writes, so a phone cannot leave it or add to it. A hello record gives
    /// only the time of the connection. A phone is removed when its renewal has ended.
    pub async fn list(&self) -> Result<Vec<Value>, LastDbError> {
        if !self.0.separate {
            return Ok(Vec::new());
        }
        let members = {
            let flow = self.0.flow.lock().await;
            self.members(&flow).await?
        };
        // A trial without a hello is a code that no phone used yet.
        let phones: Vec<(String, Member)> = members
            .into_iter()
            .filter(|member| member.renew_until_ms.is_some())
            .map(|member| (side_of(&member.key), member))
            .collect();
        if phones.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<(&str, &str, Option<&str>)> = phones
            .iter()
            .map(|(side, _)| (SCHEMA_CHAT_THREAD, HELLO_HASH, Some(side.as_str())))
            .collect();
        let hellos = self.0.db.read_keys(&keys).await?;
        let now = now_epoch_ms();
        let mut list: Vec<(String, String, bool)> = phones
            .iter()
            .zip(hellos)
            .map(|((side, member), hello)| {
                let connected_at = hello
                    .and_then(|row| hello_time(&row, &member.key))
                    .unwrap_or_default();
                let removed = member.renew_until_ms.is_some_and(|until| until <= now);
                (connected_at, side.clone(), removed)
            })
            .collect();
        // A removed member that never said hello was a code that no phone used.
        list.retain(|(connected_at, _, removed)| !removed || !connected_at.is_empty());
        list.sort_by(|left, right| right.0.cmp(&left.0));
        Ok(list
            .into_iter()
            .map(|(connected_at, side, removed)| {
                json!({"side": side, "connected_at": connected_at, "removed": removed})
            })
            .collect())
    }

    /// Take the chat database away from the phone with `side`. Its hello record stays: only
    /// the phone writes it. A side is the start of a node key, so it must name one member.
    pub async fn remove(&self, side: &str) -> Result<(), LastDbError> {
        let unknown = || error(404, "phone_unknown", "This phone is not connected.");
        let Some(start) = side
            .strip_prefix(SIDE_PREFIX)
            .filter(|_| is_phone_side(side))
        else {
            return Err(error(400, "phone_unknown", "This is not a phone."));
        };
        if !self.0.separate {
            return Err(unknown());
        }
        let _flow = self.0.flow.lock().await;
        let mut members = self.0.db.members().await.map_err(readable)?;
        // Never this computer's own key.
        let own = self.own_key().await;
        members.retain(|member| member.key.starts_with(start) && Some(&member.key) != own.as_ref());
        let node_key = match members.as_slice() {
            [] => None,
            [member] => Some(member.key.as_str()),
            _ => {
                return Err(error(
                    409,
                    "phone_ambiguous",
                    "More than one member of your conversations has this name, so LastCorp \
                     cannot tell which one to remove. Nothing was removed.",
                ));
            }
        };
        let removed = match node_key {
            Some(node_key) => self.end_grant(node_key).await?,
            None => false,
        };
        // A code for this phone ends here, so that no later look renews its grant.
        let mut stage = self.stage();
        let code = match &*stage {
            Stage::Pending(code)
            | Stage::Expired {
                late: Some(code), ..
            } => Some(code),
            _ => None,
        };
        if code.is_some_and(|code| {
            code.side == side && node_key.is_none_or(|key| key == code.node_key)
        }) {
            *stage = Stage::Expired {
                side: side.to_string(),
                late: None,
            };
        }
        if removed {
            Ok(())
        } else {
            Err(unknown())
        }
    }
}

/// The time in a hello record, when the database says that `node_key` created the record.
fn hello_time(row: &StoredRecord, node_key: &str) -> Option<String> {
    (row.created_by.as_deref() == Some(node_key))
        .then(|| row.record["last_at"].as_str().unwrap_or("").to_string())
}

/// The renewal end in the JSON answer of `devices confirm`.
fn confirmed_until(answer: &[u8]) -> Option<u64> {
    #[derive(serde::Deserialize)]
    struct Answer {
        renew_until_ms: u64,
    }
    serde_json::from_slice::<Answer>(answer)
        .ok()
        .and_then(|a| (a.renew_until_ms > 0).then_some(a.renew_until_ms))
}

/// Whether the Devices app holds an entry with `node_key` on the owner's list.
async fn on_device_list(node_key: &str) -> Result<bool, LastDbError> {
    #[derive(serde::Deserialize)]
    struct List {
        devices: Vec<Entry>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        node_key: String,
    }
    let answer = devices(&["list", "--json"]).await?;
    let list: List = serde_json::from_slice(&answer).map_err(|_| {
        error(
            502,
            "phone_connect",
            "The Devices app gave an unreadable list of devices.",
        )
    })?;
    Ok(list.devices.iter().any(|entry| entry.node_key == node_key))
}

/// Run a command of the Devices app and give its answer.
async fn devices(args: &[&str]) -> Result<Vec<u8>, LastDbError> {
    let app = crate::deps::installed_dependencies()?
        .into_iter()
        .find(|app| app.app_id == "devices")
        .ok_or_else(|| {
            error(
                503,
                "devices_missing",
                "LastCorp connects phones through the Devices app, which is not installed. \
                 Update LastCorp through LastDB and try again.",
            )
        })?;
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    crate::deps::dependency_output(&app, &args, None, 256 * 1024)
        .await
        .map_err(|e| match e.code.as_str() {
            // The command says why on its error output, which LastCorp does not read.
            "dependency_refused" => error(
                502,
                "phone_connect",
                "The Devices app could not do this. Your conversations may not be saved online \
                 yet: wait a minute and try again.",
            ),
            _ => e,
        })
}

/// What `devices add` made. The seed and the link are secrets.
struct NewDevice {
    node_key: String,
    seed: Zeroizing<Vec<u8>>,
    link: Zeroizing<String>,
}

impl NewDevice {
    /// Read the answer of `devices add --json`.
    fn read(answer: &[u8]) -> Option<Self> {
        #[derive(serde::Deserialize)]
        struct Answer {
            device: Device,
            code: Zeroizing<String>,
        }
        #[derive(serde::Deserialize)]
        struct Device {
            node_key: String,
        }
        #[derive(serde::Deserialize)]
        struct Code {
            seed: Zeroizing<String>,
            databases: Vec<Database>,
        }
        #[derive(serde::Deserialize)]
        struct Database {
            link: Zeroizing<String>,
        }
        let answer: Answer = serde_json::from_slice(answer).ok()?;
        let body = answer.code.strip_prefix("lastdb-device-v1.")?;
        let body = Zeroizing::new(URL_SAFE_NO_PAD.decode(body).ok()?);
        let code: Code = serde_json::from_slice(&body).ok()?;
        let seed = Zeroizing::new(URL_SAFE_NO_PAD.decode(code.seed.as_bytes()).ok()?);
        let link = code.databases.into_iter().next()?.link;
        (seed.len() == 32 && answer.device.node_key.len() == 64).then_some(Self {
            node_key: answer.device.node_key,
            seed,
            link,
        })
    }

    /// The code to show, and its QR code. It has the form that every LastCorp on a phone
    /// reads. A LastCorp that also reads a code of Devices came later.
    fn shown_code(&self) -> Result<(Zeroizing<String>, String), LastDbError> {
        let code = connect_code(&self.seed, &self.link);
        let qr = qr_svg(&code)?;
        Ok((code, qr))
    }
}

/// The side of the phone with this node key.
fn side_of(node_key: &str) -> String {
    format!(
        "{SIDE_PREFIX}{}",
        node_key.get(..SIDE_HEX).unwrap_or(node_key)
    )
}

fn is_phone_side(side: &str) -> bool {
    side.strip_prefix(SIDE_PREFIX).is_some_and(|rest| {
        rest.len() == SIDE_HEX
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 15)] as char);
    }
    out
}

/// The code: the prefix, then base64url without padding of a JSON object with the seed as
/// hex and the share link.
fn connect_code(seed: &[u8], link: &str) -> Zeroizing<String> {
    let seed_hex = Zeroizing::new(hex(seed));
    let payload = Zeroizing::new(json!({"seed": seed_hex.as_str(), "link": link}).to_string());
    let mut code = Zeroizing::new(String::with_capacity(
        CODE_PREFIX.len() + payload.len().div_ceil(3) * 4,
    ));
    code.push_str(CODE_PREFIX);
    URL_SAFE_NO_PAD.encode_string(payload.as_bytes(), &mut code);
    code
}

/// The QR code of `code` as an SVG element: error correction level M, with a quiet zone,
/// dark on white.
fn qr_svg(code: &str) -> Result<String, LastDbError> {
    let qr = QrCode::with_error_correction_level(code.as_bytes(), EcLevel::M).map_err(|_| {
        error(
            500,
            "phone_code_too_long",
            "The code is too long for a QR code.",
        )
    })?;
    let image = qr
        .render::<svg::Color>()
        .min_dimensions(240, 240)
        .dark_color(svg::Color("#181B19"))
        .light_color(svg::Color("#ffffff"))
        .quiet_zone(true)
        .build();
    // The page puts the element in its HTML, where an XML declaration has no place.
    Ok(match image.find("<svg") {
        Some(start) => image[start..].to_string(),
        None => image,
    })
}

/// A refusal of the sharing calls in words for the owner's page. Other errors stay as they are.
fn readable(e: LastDbError) -> LastDbError {
    let message = match e.code.as_str() {
        "busy" | "share_configuration_unconfirmed" => {
            "Your conversations are not saved online yet. Wait a minute and try again."
        }
        "no_cloud_account" => {
            "This computer has no LastDB Cloud account, so a phone cannot reach your conversations."
        }
        "permission_denied" => {
            "LastDB does not let LastCorp share your conversations. Update LastCorp through \
             LastDB and try again."
        }
        _ => return e,
    };
    LastDbError {
        message: message.to_string(),
        ..e
    }
}
