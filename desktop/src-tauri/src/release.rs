//! Get LastDB onto a Mac that has none: read the signed node release list, download the newest
//! active stable release, check it, and return the folder that holds `lastdb` and its daemon.
//!
//! What is checked, in order:
//! 1. The list is signed by one of the pinned LastDB release keys (Ed25519 over
//!    `"node.list" ‖ 0x00 ‖ SHA-256(list bytes)`), and it is the stable list for this target
//!    in the production environment, and it has not expired.
//! 2. The archive has the size and SHA-256 that the signed list states.
//! 3. Each program in the archive is a regular file with the size and SHA-256 that the signed
//!    list states.
//! 4. Each program carries a valid Apple code signature from the LastDB Developer ID team.
//!
//! What is not checked: the list's `seq` against an earlier list (this program keeps none),
//! the staged rollout percentage (a first install takes the newest active release), and the
//! notarization ticket (macOS checks that itself when it applies).
//!
//! The index address, the keys and the team id below are the facts an installer owned by LastDB
//! would carry. They are here only until LastDB ships one.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const TARGET: &str = "aarch64-apple-darwin";
const CHANNEL: &str = "stable";
const ENVIRONMENT: &str = "prod";
const LIST_KIND: &str = "node.list";
const LIST_URL: &str = "https://index.lastdb.com/node/v2/stable/aarch64-apple-darwin.json";
const RELEASE_KEYS: [&str; 2] = [
    "A6jEd/3SMNHhHSFFhDmSR9l9b1sKag9/Xqf7VMbacQE=",
    "d3Zm2cGMCnks9/id+f6BDtBVqlEyqN0KyhFg7vg1cx4=",
];
const DEVELOPER_TEAM: &str = "AMF33YZX7Z";
const MAX_LIST_BYTES: u64 = 1_048_576;
const MAX_ARCHIVE_BYTES: u64 = 512 * 1_048_576;
const PROGRAMS: [&str; 2] = ["lastdb", "lastdbd"];

#[derive(Deserialize)]
struct Envelope {
    alg: String,
    key_id: String,
    payload_sha256: String,
    sig: String,
}

#[derive(Deserialize)]
struct NodeList {
    kind: String,
    channel: String,
    target: String,
    environment: String,
    expires_at: String,
    releases: Vec<Release>,
}

#[derive(Deserialize)]
struct Release {
    version: String,
    archive_url: String,
    archive_sha256: String,
    archive_bytes: u64,
    binaries: Vec<Binary>,
    signing: String,
    status: String,
}

#[derive(Deserialize)]
struct Binary {
    name: String,
    sha256: String,
    size: u64,
}

/// A verified LastDB release, unpacked.
pub struct Unpacked {
    pub version: String,
    pub dir: PathBuf,
}

impl Unpacked {
    pub fn cli(&self) -> PathBuf {
        self.dir.join("lastdb")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(60))
        .build()
}

fn fetch_small(url: &str) -> Result<Vec<u8>, String> {
    let reply = agent()
        .get(url)
        .call()
        .map_err(|e| format!("could not read {url}: {e}"))?;
    let mut bytes = Vec::new();
    reply
        .into_reader()
        .take(MAX_LIST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("could not read {url}: {e}"))?;
    if bytes.len() as u64 > MAX_LIST_BYTES {
        return Err(format!("{url} is larger than 1 MiB"));
    }
    Ok(bytes)
}

/// Seconds since 1970 of `YYYY-MM-DDTHH:MM:SS[.fraction]Z`.
fn unix_seconds(text: &str) -> Option<i64> {
    let text = text.strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let time = time.split_once('.').map_or(time, |(whole, _)| whole);
    let mut d = date.split('-').map(str::parse::<i64>);
    let (year, month, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let mut t = time.split(':').map(str::parse::<i64>);
    let (hour, minute, second) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Check the signature on the exact list bytes, then parse and check the list.
fn verified_list(bytes: &[u8], signature: &[u8]) -> Result<NodeList, String> {
    let envelope: Envelope =
        serde_json::from_slice(signature).map_err(|e| format!("invalid list signature: {e}"))?;
    if envelope.alg != "ed25519" {
        return Err("the release list signature is not ed25519".into());
    }
    let digest = Sha256::digest(bytes);
    if envelope.payload_sha256 != hex(&digest) {
        return Err("the release list and its signature do not describe the same bytes".into());
    }
    let key = RELEASE_KEYS
        .iter()
        .filter_map(|raw| {
            let bytes: [u8; 32] = BASE64.decode(raw).ok()?.try_into().ok()?;
            VerifyingKey::from_bytes(&bytes)
                .ok()
                .map(|key| (hex(&Sha256::digest(bytes)), key))
        })
        .find(|(id, _)| *id == envelope.key_id)
        .map(|(_, key)| key)
        .ok_or("the release list is signed by a key this app does not pin")?;
    let sig: [u8; 64] = BASE64
        .decode(envelope.sig.trim())
        .ok()
        .and_then(|raw| raw.try_into().ok())
        .ok_or("the release list signature is not 64 bytes of base64")?;
    let mut message = Vec::with_capacity(LIST_KIND.len() + 33);
    message.extend_from_slice(LIST_KIND.as_bytes());
    message.push(0);
    message.extend_from_slice(&digest);
    key.verify_strict(&message, &Signature::from_bytes(&sig))
        .map_err(|_| "the release list signature does not verify")?;

    let list: NodeList =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid release list: {e}"))?;
    if list.kind != LIST_KIND
        || list.channel != CHANNEL
        || list.target != TARGET
        || list.environment != ENVIRONMENT
    {
        return Err("the release list is for another channel, target or environment".into());
    }
    let expires =
        unix_seconds(&list.expires_at).ok_or("the release list has an invalid expires_at")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    if now > expires {
        return Err(format!(
            "the signed release list expired at {}",
            list.expires_at
        ));
    }
    Ok(list)
}

fn newest_active(list: NodeList) -> Result<Release, String> {
    let release = list
        .releases
        .into_iter()
        .find(|r| r.status == "active")
        .ok_or("the release list names no active release")?;
    let version_ok = !release.version.is_empty()
        && release.version.len() <= 64
        && release
            .version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if !version_ok
        || !release.archive_url.starts_with("https://")
        || !is_hex(&release.archive_sha256, 64)
    {
        return Err("the newest release has an invalid version, address or hash".into());
    }
    if release.archive_bytes == 0 || release.archive_bytes > MAX_ARCHIVE_BYTES {
        return Err("the newest release has an invalid archive size".into());
    }
    if release.signing != "developer-id" {
        return Err(format!(
            "release {} is not Developer ID signed",
            release.version
        ));
    }
    for program in PROGRAMS {
        if !release
            .binaries
            .iter()
            .any(|b| b.name == program && is_hex(&b.sha256, 64))
        {
            return Err(format!(
                "release {} does not list {program}",
                release.version
            ));
        }
    }
    Ok(release)
}

fn download(release: &Release, to: &Path) -> Result<(), String> {
    let url = &release.archive_url;
    let reply = agent()
        .get(url)
        .call()
        .map_err(|e| format!("could not download LastDB: {e}"))?;
    let mut reader = reply.into_reader().take(release.archive_bytes + 1);
    let mut file = File::create(to).map_err(|e| format!("cannot write {}: {e}", to.display()))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let n = reader
            .read(&mut buffer)
            .map_err(|e| format!("the LastDB download stopped: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        file.write_all(&buffer[..n])
            .map_err(|e| format!("cannot write {}: {e}", to.display()))?;
        total += n as u64;
    }
    if total != release.archive_bytes || hex(&hasher.finalize()) != release.archive_sha256 {
        return Err("the downloaded LastDB archive does not match the signed release list".into());
    }
    Ok(())
}

fn file_sha256(path: &Path) -> Result<(String, u64), String> {
    let mut file = File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        total += n as u64;
    }
    Ok((hex(&hasher.finalize()), total))
}

fn check_program(release: &Release, dir: &Path, program: &str) -> Result<(), String> {
    let path = dir.join(program);
    let meta = fs::symlink_metadata(&path)
        .map_err(|_| format!("the LastDB archive holds no {program}"))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "{program} in the LastDB archive is not a regular file"
        ));
    }
    let listed = release
        .binaries
        .iter()
        .find(|b| b.name == program)
        .ok_or_else(|| format!("the release list does not name {program}"))?;
    let (sha256, size) = file_sha256(&path)?;
    if sha256 != listed.sha256 || size != listed.size {
        return Err(format!("{program} does not match the signed release list"));
    }
    let requirement =
        format!("-R=anchor apple generic and certificate leaf[subject.OU] = \"{DEVELOPER_TEAM}\"");
    let signed = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict", &requirement])
        .arg(&path)
        .output()
        .map_err(|e| format!("could not run codesign: {e}"))?;
    if !signed.status.success() {
        return Err(format!(
            "{program} is not signed by the LastDB Developer ID: {}",
            String::from_utf8_lossy(&signed.stderr).trim()
        ));
    }
    Ok(())
}

/// Download and verify the newest active stable LastDB into a fresh folder under `work`.
pub fn fetch_verified(work: &Path, progress: &dyn Fn(&str)) -> Result<Unpacked, String> {
    progress("Reading the signed LastDB release list");
    let list_bytes = fetch_small(LIST_URL)?;
    let signature = fetch_small(&format!("{LIST_URL}.sig"))?;
    let release = newest_active(verified_list(&list_bytes, &signature)?)?;

    let dir = work.join(format!("lastdb-{}", release.version));
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| format!("cannot clear {}: {e}", dir.display()))?;
    }
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

    progress(&format!("Downloading LastDB {}", release.version));
    let archive = dir.join("lastdb.tar.gz");
    download(&release, &archive)?;

    progress("Checking the download");
    let unpack = Command::new("/usr/bin/tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&dir)
        .output()
        .map_err(|e| format!("could not run tar: {e}"))?;
    if !unpack.status.success() {
        return Err(format!(
            "could not unpack LastDB: {}",
            String::from_utf8_lossy(&unpack.stderr).trim()
        ));
    }
    let _ = fs::remove_file(&archive);
    for program in PROGRAMS {
        check_program(&release, &dir, program)?;
    }
    Ok(Unpacked {
        version: release.version,
        dir,
    })
}
