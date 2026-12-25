//! Connect a phone: this computer's part of the handshake.
//!
//! The phone is a LastDB node of its own. This computer makes the phone's node key, lets
//! that key write the chat database, and shows one code that holds the key's seed and the
//! share link of the chat database. The phone opens its node with the seed, joins the chat
//! database and writes a hello record on its side. The hello record is how this computer
//! knows that the phone is connected.
//!
//! The seed and the code are secrets. They are made for one answer to the owner's page and
//! wiped when that answer is built; nothing here logs them, stores them or puts them in an
//! error. What stays in memory until the connection ends is the node key, which is public.
use crate::company::error;
use crate::lastdb::{LastDbClient, LastDbError, Member};
use crate::schemas::SCHEMA_CHAT_THREAD;
use crate::time_util::now_epoch_ms;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::SigningKey;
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
/// stops renewal, so this is what ends the access of a code that nobody used.
const TRIAL_MS: u64 = 600 * 1000;
/// How long the grant of a phone that said hello is renewed.
const RENEW_MS: u64 = 365 * 24 * 60 * 60 * 1000;
/// The wait before another try to end a grant that could not be ended.
const REMOVE_RETRY: Duration = Duration::from_secs(60);
/// The most hello records that one list reads.
const PHONES: usize = 200;

#[derive(Clone)]
pub struct Phones(Arc<Inner>);

struct Inner {
    /// The chat database.
    db: LastDbClient,
    /// The chat records have a database of their own. A phone gets the whole database it
    /// joins, so it joins no database that also holds the company's records.
    separate: bool,
    stage: Mutex<Stage>,
    /// The number of the newest code.
    codes: AtomicU64,
    /// Held by every start and every end of a connection, so that they run one at a time.
    flow: tokio::sync::Mutex<()>,
}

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
        let separate = chat.database().is_some() && chat.database() != company.database();
        Self(Arc::new(Inner {
            db: chat,
            separate,
            stage: Mutex::default(),
            codes: AtomicU64::new(0),
            flow: tokio::sync::Mutex::new(()),
        }))
    }

    fn stage(&self) -> MutexGuard<'_, Stage> {
        self.0.stage.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pending(&self) -> Option<Pending> {
        match &*self.stage() {
            Stage::Pending(pending) => Some(pending.clone()),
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
        let _flow = self.0.flow.lock().await;
        if let Some(old) = self.pending() {
            // A phone that said hello while no page asked keeps its access.
            if self.said_hello(&old.side).await? {
                self.keep(&old.node_key).await?;
                *self.stage() = Stage::Connected { side: old.side };
            } else {
                self.end_grant(&old.node_key).await?;
                *self.stage() = Stage::Expired { side: old.side };
            }
        }
        let (seed, node_key) = new_identity()?;
        let side = side_of(&node_key);
        self.0
            .db
            .grant_write(&node_key, Some(TRIAL_MS), None)
            .await
            .map_err(readable)?;
        let shown = match self.code_for(&seed).await {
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
        *self.stage() = Stage::Pending(Pending {
            id,
            node_key,
            side,
            expires_at_ms: shown.expires_at_ms,
        });
        tokio::spawn(self.clone().expire_later(id));
        Ok(shown)
    }

    /// The code for `seed`, and its QR code.
    async fn code_for(&self, seed: &[u8; 32]) -> Result<(Zeroizing<String>, String), LastDbError> {
        let link = self.0.db.share_link().await.map_err(readable)?;
        let code = connect_code(seed, &link);
        let qr = qr_svg(&code)?;
        Ok((code, qr))
    }

    /// After the life of code `id`: when the phone did not say hello, end its grant. Runs
    /// whether or not a page asks for the state, and tries again until the grant is ended
    /// or a newer code took this one's place.
    async fn expire_later(self, id: u64) {
        tokio::time::sleep(CODE_LIFE).await;
        // The reason of the last failure, so that a retry does not print it again.
        let mut logged = String::new();
        loop {
            let flow = self.0.flow.lock().await;
            let Some(pending) = self.pending().filter(|pending| pending.id == id) else {
                return;
            };
            // The phone may have said hello while no page asked.
            let reason = match self.said_hello(&pending.side).await {
                Ok(true) => match self.keep(&pending.node_key).await {
                    Ok(()) => {
                        self.settle(id, Stage::Connected { side: pending.side });
                        return;
                    }
                    Err(e) => e.code,
                },
                Ok(false) => match self.end_grant(&pending.node_key).await {
                    Ok(()) => {
                        self.settle(id, Stage::Expired { side: pending.side });
                        return;
                    }
                    Err(e) => e.code,
                },
                Err(e) => e.code,
            };
            if reason != logged {
                eprintln!(
                    "lastcorp: phone: the unused access of {} could not be ended ({reason}); \
                     trying again every minute",
                    pending.side
                );
                logged = reason;
            }
            drop(flow);
            tokio::time::sleep(REMOVE_RETRY).await;
        }
    }

    /// Replace the pending code `id` with `stage`, unless a newer code took its place.
    fn settle(&self, id: u64, stage: Stage) {
        let mut current = self.stage();
        if matches!(&*current, Stage::Pending(pending) if pending.id == id) {
            *current = stage;
        }
    }

    /// The phone said hello: its grant is renewed from now on.
    async fn keep(&self, node_key: &str) -> Result<(), LastDbError> {
        self.0
            .db
            .grant_write(node_key, None, Some(now_epoch_ms() + RENEW_MS))
            .await
            .map_err(readable)
    }

    async fn end_grant(&self, node_key: &str) -> Result<(), LastDbError> {
        // A key that holds no grant needs no removal.
        self.0
            .db
            .remove_member(node_key)
            .await
            .map(|_| ())
            .map_err(readable)
    }

    /// The hello record of `side` exists in the chat database.
    async fn said_hello(&self, side: &str) -> Result<bool, LastDbError> {
        Ok(self
            .0
            .db
            .read_one(SCHEMA_CHAT_THREAD, HELLO_HASH, Some(side))
            .await?
            .is_some())
    }

    /// Where the connection is: none, pending, connected or expired. Never the code.
    pub async fn status(&self) -> Value {
        if let Some(pending) = self.pending() {
            let now = now_epoch_ms();
            // At the end of the code's life the expiry task decides, with one last look.
            if now < pending.expires_at_ms
                && self.said_hello(&pending.side).await.unwrap_or(false)
                && self.keep(&pending.node_key).await.is_ok()
            {
                self.settle(
                    pending.id,
                    Stage::Connected {
                        side: pending.side.clone(),
                    },
                );
            }
        }
        match &*self.stage() {
            Stage::None => json!({"state": "none"}),
            Stage::Pending(pending) => {
                let left = pending.expires_at_ms.saturating_sub(now_epoch_ms());
                if left == 0 {
                    json!({"state": "expired", "side": pending.side})
                } else {
                    json!({"state": "pending", "side": pending.side,
                        "seconds_left": left.div_ceil(1000),
                        "expires_at": pending.expires_at_ms / 1000})
                }
            }
            Stage::Connected { side } => json!({"state": "connected", "side": side}),
            Stage::Expired { side } => json!({"state": "expired", "side": side}),
        }
    }

    /// The phones that said hello, oldest first. A phone is removed when its node key no
    /// longer has a grant that is renewed.
    pub async fn list(&self) -> Result<Vec<Value>, LastDbError> {
        let hellos = self
            .0
            .db
            .read_range(
                SCHEMA_CHAT_THREAD,
                HELLO_HASH,
                Some(SIDE_PREFIX),
                None,
                PHONES,
            )
            .await?;
        let mut phones: Vec<(String, String)> = hellos
            .into_iter()
            .filter_map(|hello| {
                let side = hello.key.range.filter(|side| is_phone_side(side))?;
                let at = hello.record["last_at"].as_str().unwrap_or("").to_string();
                Some((side, at))
            })
            .collect();
        if phones.is_empty() {
            return Ok(Vec::new());
        }
        phones.sort_by(|x, y| x.1.cmp(&y.1));
        let members = self.0.db.members().await.map_err(readable)?;
        let now = now_epoch_ms();
        Ok(phones
            .into_iter()
            .map(|(side, connected_at)| {
                let removed = !keys_of(&members, &side)
                    .any(|member| member.renew_until_ms.is_none_or(|until| until > now));
                json!({"side": side, "connected_at": connected_at, "removed": removed})
            })
            .collect())
    }

    /// Take the chat database away from the phone with `side`. Its hello record stays: only
    /// the phone writes it. The number of node keys that lost their grant.
    pub async fn remove(&self, side: &str) -> Result<usize, LastDbError> {
        if !is_phone_side(side) {
            return Err(error(400, "phone_unknown", "This is not a phone."));
        }
        let _flow = self.0.flow.lock().await;
        let members = self.0.db.members().await.map_err(readable)?;
        let mut removed = 0;
        for member in keys_of(&members, side) {
            if self
                .0
                .db
                .remove_member(&member.key)
                .await
                .map_err(readable)?
            {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// The grants whose node key belongs to `side`. A hello record names only the side.
fn keys_of<'a>(members: &'a [Member], side: &str) -> impl Iterator<Item = &'a Member> {
    let start = side.strip_prefix(SIDE_PREFIX).unwrap_or(side).to_string();
    members
        .iter()
        .filter(move |member| member.key.starts_with(&start))
}

/// A new seed from the operating system's secure random source, and its node key: the
/// Ed25519 public key of the seed as lowercase hex.
fn new_identity() -> Result<(Zeroizing<[u8; 32]>, String), LastDbError> {
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(seed.as_mut_slice()).map_err(|_| {
        error(
            500,
            "random_unavailable",
            "This computer gave no random numbers, so no code was made.",
        )
    })?;
    // The signing key wipes its copy of the seed when it is dropped.
    let node_key = hex(SigningKey::from_bytes(&seed).verifying_key().as_bytes());
    Ok((seed, node_key))
}

/// The side of the phone with this node key.
fn side_of(node_key: &str) -> String {
    format!("{SIDE_PREFIX}{}", &node_key[..SIDE_HEX])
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
fn connect_code(seed: &[u8; 32], link: &str) -> Zeroizing<String> {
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
