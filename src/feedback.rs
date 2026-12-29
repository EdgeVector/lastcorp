//! Bug reports, feature requests, and automatic self-watch notes from inside LastCorp,
//! filed as sanitized GitHub issues on the configured feedback repository.
//!
//! All user prose and client state fields pass through strict whitelisting, length caps,
//! markdown fencing, and secret/path/email scrubbing before leaving this process.
use crate::shifts::Runtime;
use crate::{board, company, config_env, github, project};
use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const DEFAULT_FEEDBACK_REPO: &str = "EdgeVector/lastcorp";
const MAX_BODY_BYTES: usize = 128 * 1024;
const MAX_MESSAGE_CHARS: usize = 4000;
const RATE_WINDOW: Duration = Duration::from_secs(600);
const RATE_LIMIT: usize = 5;
/// The file in the app data folder that holds the owner's choice on automatic reports.
const AUTOMATIC_FILE: &str = "automatic-reports";
const RATE_MAX_KEYS: usize = 5000;

static RATE_LIMITER: OnceLock<Mutex<HashMap<String, Vec<Instant>>>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum FeedbackKind {
    Bug,
    Feature,
    Watch,
}

impl FeedbackKind {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "bug" => Some(Self::Bug),
            "feature" => Some(Self::Feature),
            "watch" => Some(Self::Watch),
            _ => None,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Bug => "Bug",
            Self::Feature => "Feature",
            Self::Watch => "Watch",
        }
    }

    fn intro(self) -> &'static str {
        match self {
            Self::Bug | Self::Feature => "Sent from inside LastCorp.",
            Self::Watch => {
                "LastCorp wrote this down by itself: something went wrong while it was running."
            }
        }
    }

    fn label_sets(self) -> &'static [&'static [&'static str]] {
        match self {
            Self::Bug => &[&["bug", "user-feedback"], &["bug"], &[]],
            Self::Feature => &[&["enhancement", "user-feedback"], &["enhancement"], &[]],
            Self::Watch => &[&["self-watch"], &["bug"], &[]],
        }
    }
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

pub async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::CACHE_CONTROL, "no-store"), (header::ALLOW, "POST")],
        Json(json!({"ok": false, "error": "method"})),
    )
        .into_response()
}

pub fn origin_forbidden() -> Response {
    reply(
        StatusCode::FORBIDDEN,
        json!({"ok": false, "error": "origin"}),
    )
}

fn parse_origin_host(origin: &str) -> Option<&str> {
    let trimmed = origin.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') || authority.contains(char::is_whitespace) {
        return None;
    }
    Some(authority)
}

fn same_origin(headers: &HeaderMap) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    if let Some(raw_origin) = headers.get(header::ORIGIN) {
        let Ok(origin) = raw_origin.to_str() else {
            return false;
        };
        let (Some(origin_host), Some(host)) = (parse_origin_host(origin), host) else {
            return false;
        };
        if !origin_host.eq_ignore_ascii_case(host) {
            return false;
        }
    } else if let Some(raw_referer) = headers.get(header::REFERER) {
        let Ok(referer) = raw_referer.to_str() else {
            return false;
        };
        let (Some(referer_host), Some(host)) = (parse_origin_host(referer), host) else {
            return false;
        };
        if !referer_host.eq_ignore_ascii_case(host) {
            return false;
        }
    }
    if let Some(raw_site) = headers.get("sec-fetch-site") {
        let Ok(site) = raw_site.to_str() else {
            return false;
        };
        if site.trim() != "same-origin" {
            return false;
        }
    }
    true
}

fn has_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

fn too_many(client_key: &str) -> bool {
    let map = RATE_LIMITER.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    guard.retain(|_, hits| {
        hits.retain(|t| now.duration_since(*t) < RATE_WINDOW);
        !hits.is_empty()
    });
    if let Some(hits) = guard.get_mut(client_key) {
        if hits.len() >= RATE_LIMIT {
            return true;
        }
        hits.push(now);
        return false;
    }
    if guard.len() >= RATE_MAX_KEYS {
        guard.clear();
    }
    guard.insert(client_key.to_string(), vec![now]);
    false
}

fn client_rate_key(_headers: &HeaderMap) -> &'static str {
    "loopback"
}

fn is_disallowed_control(c: char) -> bool {
    matches!(
        c as u32,
        0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f
    )
}

/// Strip ASCII control characters (preserving `\t` and `\n`), normalize `\r`, trim, and clip by char count.
fn clip_str(raw: &str, max: usize) -> String {
    let mut normalized = String::with_capacity(raw.len().min(max * 4));
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            normalized.push('\n');
        } else if !is_disallowed_control(c) {
            normalized.push(c);
        }
    }
    normalized.trim().chars().take(max).collect()
}

fn clip_value(v: Option<&Value>, max: usize) -> String {
    v.and_then(Value::as_str)
        .map(|s| clip_str(s, max))
        .unwrap_or_default()
}

fn one_line(raw: &str, max: usize) -> String {
    let collapsed = clip_str(raw, max)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    collapsed.chars().take(max).collect()
}

/// Dynamically extend the fence until it does not occur in `text`.
fn fenced_block(text: &str, marker: char, lang: &str) -> String {
    let mut fence: String = std::iter::repeat_n(marker, 3).collect();
    while text.contains(&fence) {
        fence.push(marker);
    }
    format!("{fence}{lang}\n{text}\n{fence}")
}

fn fenced(text: &str) -> String {
    fenced_block(text, '`', "text")
}

static BIP39_ENGLISH: [&str; 2048] = [
    "abandon", "ability", "able", "about", "above", "absent", "absorb", "abstract", "absurd",
    "abuse", "access", "accident", "account", "accuse", "achieve", "acid", "acoustic", "acquire",
    "across", "act", "action", "actor", "actress", "actual", "adapt", "add", "addict", "address",
    "adjust", "admit", "adult", "advance", "advice", "aerobic", "affair", "afford", "afraid",
    "again", "age", "agent", "agree", "ahead", "aim", "air", "airport", "aisle", "alarm", "album",
    "alcohol", "alert", "alien", "all", "alley", "allow", "almost", "alone", "alpha", "already",
    "also", "alter", "always", "amateur", "amazing", "among", "amount", "amused", "analyst",
    "anchor", "ancient", "anger", "angle", "angry", "animal", "ankle", "announce", "annual",
    "another", "answer", "antenna", "antique", "anxiety", "any", "apart", "apology", "appear",
    "apple", "approve", "april", "arch", "arctic", "area", "arena", "argue", "arm", "armed",
    "armor", "army", "around", "arrange", "arrest", "arrive", "arrow", "art", "artefact", "artist",
    "artwork", "ask", "aspect", "assault", "asset", "assist", "assume", "asthma", "athlete",
    "atom", "attack", "attend", "attitude", "attract", "auction", "audit", "august", "aunt",
    "author", "auto", "autumn", "average", "avocado", "avoid", "awake", "aware", "away", "awesome",
    "awful", "awkward", "axis", "baby", "bachelor", "bacon", "badge", "bag", "balance", "balcony",
    "ball", "bamboo", "banana", "banner", "bar", "barely", "bargain", "barrel", "base", "basic",
    "basket", "battle", "beach", "bean", "beauty", "because", "become", "beef", "before", "begin",
    "behave", "behind", "believe", "below", "belt", "bench", "benefit", "best", "betray", "better",
    "between", "beyond", "bicycle", "bid", "bike", "bind", "biology", "bird", "birth", "bitter",
    "black", "blade", "blame", "blanket", "blast", "bleak", "bless", "blind", "blood", "blossom",
    "blouse", "blue", "blur", "blush", "board", "boat", "body", "boil", "bomb", "bone", "bonus",
    "book", "boost", "border", "boring", "borrow", "boss", "bottom", "bounce", "box", "boy",
    "bracket", "brain", "brand", "brass", "brave", "bread", "breeze", "brick", "bridge", "brief",
    "bright", "bring", "brisk", "broccoli", "broken", "bronze", "broom", "brother", "brown",
    "brush", "bubble", "buddy", "budget", "buffalo", "build", "bulb", "bulk", "bullet", "bundle",
    "bunker", "burden", "burger", "burst", "bus", "business", "busy", "butter", "buyer", "buzz",
    "cabbage", "cabin", "cable", "cactus", "cage", "cake", "call", "calm", "camera", "camp", "can",
    "canal", "cancel", "candy", "cannon", "canoe", "canvas", "canyon", "capable", "capital",
    "captain", "car", "carbon", "card", "cargo", "carpet", "carry", "cart", "case", "cash",
    "casino", "castle", "casual", "cat", "catalog", "catch", "category", "cattle", "caught",
    "cause", "caution", "cave", "ceiling", "celery", "cement", "census", "century", "cereal",
    "certain", "chair", "chalk", "champion", "change", "chaos", "chapter", "charge", "chase",
    "chat", "cheap", "check", "cheese", "chef", "cherry", "chest", "chicken", "chief", "child",
    "chimney", "choice", "choose", "chronic", "chuckle", "chunk", "churn", "cigar", "cinnamon",
    "circle", "citizen", "city", "civil", "claim", "clap", "clarify", "claw", "clay", "clean",
    "clerk", "clever", "click", "client", "cliff", "climb", "clinic", "clip", "clock", "clog",
    "close", "cloth", "cloud", "clown", "club", "clump", "cluster", "clutch", "coach", "coast",
    "coconut", "code", "coffee", "coil", "coin", "collect", "color", "column", "combine", "come",
    "comfort", "comic", "common", "company", "concert", "conduct", "confirm", "congress",
    "connect", "consider", "control", "convince", "cook", "cool", "copper", "copy", "coral",
    "core", "corn", "correct", "cost", "cotton", "couch", "country", "couple", "course", "cousin",
    "cover", "coyote", "crack", "cradle", "craft", "cram", "crane", "crash", "crater", "crawl",
    "crazy", "cream", "credit", "creek", "crew", "cricket", "crime", "crisp", "critic", "crop",
    "cross", "crouch", "crowd", "crucial", "cruel", "cruise", "crumble", "crunch", "crush", "cry",
    "crystal", "cube", "culture", "cup", "cupboard", "curious", "current", "curtain", "curve",
    "cushion", "custom", "cute", "cycle", "dad", "damage", "damp", "dance", "danger", "daring",
    "dash", "daughter", "dawn", "day", "deal", "debate", "debris", "decade", "december", "decide",
    "decline", "decorate", "decrease", "deer", "defense", "define", "defy", "degree", "delay",
    "deliver", "demand", "demise", "denial", "dentist", "deny", "depart", "depend", "deposit",
    "depth", "deputy", "derive", "describe", "desert", "design", "desk", "despair", "destroy",
    "detail", "detect", "develop", "device", "devote", "diagram", "dial", "diamond", "diary",
    "dice", "diesel", "diet", "differ", "digital", "dignity", "dilemma", "dinner", "dinosaur",
    "direct", "dirt", "disagree", "discover", "disease", "dish", "dismiss", "disorder", "display",
    "distance", "divert", "divide", "divorce", "dizzy", "doctor", "document", "dog", "doll",
    "dolphin", "domain", "donate", "donkey", "donor", "door", "dose", "double", "dove", "draft",
    "dragon", "drama", "drastic", "draw", "dream", "dress", "drift", "drill", "drink", "drip",
    "drive", "drop", "drum", "dry", "duck", "dumb", "dune", "during", "dust", "dutch", "duty",
    "dwarf", "dynamic", "eager", "eagle", "early", "earn", "earth", "easily", "east", "easy",
    "echo", "ecology", "economy", "edge", "edit", "educate", "effort", "egg", "eight", "either",
    "elbow", "elder", "electric", "elegant", "element", "elephant", "elevator", "elite", "else",
    "embark", "embody", "embrace", "emerge", "emotion", "employ", "empower", "empty", "enable",
    "enact", "end", "endless", "endorse", "enemy", "energy", "enforce", "engage", "engine",
    "enhance", "enjoy", "enlist", "enough", "enrich", "enroll", "ensure", "enter", "entire",
    "entry", "envelope", "episode", "equal", "equip", "era", "erase", "erode", "erosion", "error",
    "erupt", "escape", "essay", "essence", "estate", "eternal", "ethics", "evidence", "evil",
    "evoke", "evolve", "exact", "example", "excess", "exchange", "excite", "exclude", "excuse",
    "execute", "exercise", "exhaust", "exhibit", "exile", "exist", "exit", "exotic", "expand",
    "expect", "expire", "explain", "expose", "express", "extend", "extra", "eye", "eyebrow",
    "fabric", "face", "faculty", "fade", "faint", "faith", "fall", "false", "fame", "family",
    "famous", "fan", "fancy", "fantasy", "farm", "fashion", "fat", "fatal", "father", "fatigue",
    "fault", "favorite", "feature", "february", "federal", "fee", "feed", "feel", "female",
    "fence", "festival", "fetch", "fever", "few", "fiber", "fiction", "field", "figure", "file",
    "film", "filter", "final", "find", "fine", "finger", "finish", "fire", "firm", "first",
    "fiscal", "fish", "fit", "fitness", "fix", "flag", "flame", "flash", "flat", "flavor", "flee",
    "flight", "flip", "float", "flock", "floor", "flower", "fluid", "flush", "fly", "foam",
    "focus", "fog", "foil", "fold", "follow", "food", "foot", "force", "forest", "forget", "fork",
    "fortune", "forum", "forward", "fossil", "foster", "found", "fox", "fragile", "frame",
    "frequent", "fresh", "friend", "fringe", "frog", "front", "frost", "frown", "frozen", "fruit",
    "fuel", "fun", "funny", "furnace", "fury", "future", "gadget", "gain", "galaxy", "gallery",
    "game", "gap", "garage", "garbage", "garden", "garlic", "garment", "gas", "gasp", "gate",
    "gather", "gauge", "gaze", "general", "genius", "genre", "gentle", "genuine", "gesture",
    "ghost", "giant", "gift", "giggle", "ginger", "giraffe", "girl", "give", "glad", "glance",
    "glare", "glass", "glide", "glimpse", "globe", "gloom", "glory", "glove", "glow", "glue",
    "goat", "goddess", "gold", "good", "goose", "gorilla", "gospel", "gossip", "govern", "gown",
    "grab", "grace", "grain", "grant", "grape", "grass", "gravity", "great", "green", "grid",
    "grief", "grit", "grocery", "group", "grow", "grunt", "guard", "guess", "guide", "guilt",
    "guitar", "gun", "gym", "habit", "hair", "half", "hammer", "hamster", "hand", "happy",
    "harbor", "hard", "harsh", "harvest", "hat", "have", "hawk", "hazard", "head", "health",
    "heart", "heavy", "hedgehog", "height", "hello", "helmet", "help", "hen", "hero", "hidden",
    "high", "hill", "hint", "hip", "hire", "history", "hobby", "hockey", "hold", "hole", "holiday",
    "hollow", "home", "honey", "hood", "hope", "horn", "horror", "horse", "hospital", "host",
    "hotel", "hour", "hover", "hub", "huge", "human", "humble", "humor", "hundred", "hungry",
    "hunt", "hurdle", "hurry", "hurt", "husband", "hybrid", "ice", "icon", "idea", "identify",
    "idle", "ignore", "ill", "illegal", "illness", "image", "imitate", "immense", "immune",
    "impact", "impose", "improve", "impulse", "inch", "include", "income", "increase", "index",
    "indicate", "indoor", "industry", "infant", "inflict", "inform", "inhale", "inherit",
    "initial", "inject", "injury", "inmate", "inner", "innocent", "input", "inquiry", "insane",
    "insect", "inside", "inspire", "install", "intact", "interest", "into", "invest", "invite",
    "involve", "iron", "island", "isolate", "issue", "item", "ivory", "jacket", "jaguar", "jar",
    "jazz", "jealous", "jeans", "jelly", "jewel", "job", "join", "joke", "journey", "joy", "judge",
    "juice", "jump", "jungle", "junior", "junk", "just", "kangaroo", "keen", "keep", "ketchup",
    "key", "kick", "kid", "kidney", "kind", "kingdom", "kiss", "kit", "kitchen", "kite", "kitten",
    "kiwi", "knee", "knife", "knock", "know", "lab", "label", "labor", "ladder", "lady", "lake",
    "lamp", "language", "laptop", "large", "later", "latin", "laugh", "laundry", "lava", "law",
    "lawn", "lawsuit", "layer", "lazy", "leader", "leaf", "learn", "leave", "lecture", "left",
    "leg", "legal", "legend", "leisure", "lemon", "lend", "length", "lens", "leopard", "lesson",
    "letter", "level", "liar", "liberty", "library", "license", "life", "lift", "light", "like",
    "limb", "limit", "link", "lion", "liquid", "list", "little", "live", "lizard", "load", "loan",
    "lobster", "local", "lock", "logic", "lonely", "long", "loop", "lottery", "loud", "lounge",
    "love", "loyal", "lucky", "luggage", "lumber", "lunar", "lunch", "luxury", "lyrics", "machine",
    "mad", "magic", "magnet", "maid", "mail", "main", "major", "make", "mammal", "man", "manage",
    "mandate", "mango", "mansion", "manual", "maple", "marble", "march", "margin", "marine",
    "market", "marriage", "mask", "mass", "master", "match", "material", "math", "matrix",
    "matter", "maximum", "maze", "meadow", "mean", "measure", "meat", "mechanic", "medal", "media",
    "melody", "melt", "member", "memory", "mention", "menu", "mercy", "merge", "merit", "merry",
    "mesh", "message", "metal", "method", "middle", "midnight", "milk", "million", "mimic", "mind",
    "minimum", "minor", "minute", "miracle", "mirror", "misery", "miss", "mistake", "mix", "mixed",
    "mixture", "mobile", "model", "modify", "mom", "moment", "monitor", "monkey", "monster",
    "month", "moon", "moral", "more", "morning", "mosquito", "mother", "motion", "motor",
    "mountain", "mouse", "move", "movie", "much", "muffin", "mule", "multiply", "muscle", "museum",
    "mushroom", "music", "must", "mutual", "myself", "mystery", "myth", "naive", "name", "napkin",
    "narrow", "nasty", "nation", "nature", "near", "neck", "need", "negative", "neglect",
    "neither", "nephew", "nerve", "nest", "net", "network", "neutral", "never", "news", "next",
    "nice", "night", "noble", "noise", "nominee", "noodle", "normal", "north", "nose", "notable",
    "note", "nothing", "notice", "novel", "now", "nuclear", "number", "nurse", "nut", "oak",
    "obey", "object", "oblige", "obscure", "observe", "obtain", "obvious", "occur", "ocean",
    "october", "odor", "off", "offer", "office", "often", "oil", "okay", "old", "olive", "olympic",
    "omit", "once", "one", "onion", "online", "only", "open", "opera", "opinion", "oppose",
    "option", "orange", "orbit", "orchard", "order", "ordinary", "organ", "orient", "original",
    "orphan", "ostrich", "other", "outdoor", "outer", "output", "outside", "oval", "oven", "over",
    "own", "owner", "oxygen", "oyster", "ozone", "pact", "paddle", "page", "pair", "palace",
    "palm", "panda", "panel", "panic", "panther", "paper", "parade", "parent", "park", "parrot",
    "party", "pass", "patch", "path", "patient", "patrol", "pattern", "pause", "pave", "payment",
    "peace", "peanut", "pear", "peasant", "pelican", "pen", "penalty", "pencil", "people",
    "pepper", "perfect", "permit", "person", "pet", "phone", "photo", "phrase", "physical",
    "piano", "picnic", "picture", "piece", "pig", "pigeon", "pill", "pilot", "pink", "pioneer",
    "pipe", "pistol", "pitch", "pizza", "place", "planet", "plastic", "plate", "play", "please",
    "pledge", "pluck", "plug", "plunge", "poem", "poet", "point", "polar", "pole", "police",
    "pond", "pony", "pool", "popular", "portion", "position", "possible", "post", "potato",
    "pottery", "poverty", "powder", "power", "practice", "praise", "predict", "prefer", "prepare",
    "present", "pretty", "prevent", "price", "pride", "primary", "print", "priority", "prison",
    "private", "prize", "problem", "process", "produce", "profit", "program", "project", "promote",
    "proof", "property", "prosper", "protect", "proud", "provide", "public", "pudding", "pull",
    "pulp", "pulse", "pumpkin", "punch", "pupil", "puppy", "purchase", "purity", "purpose",
    "purse", "push", "put", "puzzle", "pyramid", "quality", "quantum", "quarter", "question",
    "quick", "quit", "quiz", "quote", "rabbit", "raccoon", "race", "rack", "radar", "radio",
    "rail", "rain", "raise", "rally", "ramp", "ranch", "random", "range", "rapid", "rare", "rate",
    "rather", "raven", "raw", "razor", "ready", "real", "reason", "rebel", "rebuild", "recall",
    "receive", "recipe", "record", "recycle", "reduce", "reflect", "reform", "refuse", "region",
    "regret", "regular", "reject", "relax", "release", "relief", "rely", "remain", "remember",
    "remind", "remove", "render", "renew", "rent", "reopen", "repair", "repeat", "replace",
    "report", "require", "rescue", "resemble", "resist", "resource", "response", "result",
    "retire", "retreat", "return", "reunion", "reveal", "review", "reward", "rhythm", "rib",
    "ribbon", "rice", "rich", "ride", "ridge", "rifle", "right", "rigid", "ring", "riot", "ripple",
    "risk", "ritual", "rival", "river", "road", "roast", "robot", "robust", "rocket", "romance",
    "roof", "rookie", "room", "rose", "rotate", "rough", "round", "route", "royal", "rubber",
    "rude", "rug", "rule", "run", "runway", "rural", "sad", "saddle", "sadness", "safe", "sail",
    "salad", "salmon", "salon", "salt", "salute", "same", "sample", "sand", "satisfy", "satoshi",
    "sauce", "sausage", "save", "say", "scale", "scan", "scare", "scatter", "scene", "scheme",
    "school", "science", "scissors", "scorpion", "scout", "scrap", "screen", "script", "scrub",
    "sea", "search", "season", "seat", "second", "secret", "section", "security", "seed", "seek",
    "segment", "select", "sell", "seminar", "senior", "sense", "sentence", "series", "service",
    "session", "settle", "setup", "seven", "shadow", "shaft", "shallow", "share", "shed", "shell",
    "sheriff", "shield", "shift", "shine", "ship", "shiver", "shock", "shoe", "shoot", "shop",
    "short", "shoulder", "shove", "shrimp", "shrug", "shuffle", "shy", "sibling", "sick", "side",
    "siege", "sight", "sign", "silent", "silk", "silly", "silver", "similar", "simple", "since",
    "sing", "siren", "sister", "situate", "six", "size", "skate", "sketch", "ski", "skill", "skin",
    "skirt", "skull", "slab", "slam", "sleep", "slender", "slice", "slide", "slight", "slim",
    "slogan", "slot", "slow", "slush", "small", "smart", "smile", "smoke", "smooth", "snack",
    "snake", "snap", "sniff", "snow", "soap", "soccer", "social", "sock", "soda", "soft", "solar",
    "soldier", "solid", "solution", "solve", "someone", "song", "soon", "sorry", "sort", "soul",
    "sound", "soup", "source", "south", "space", "spare", "spatial", "spawn", "speak", "special",
    "speed", "spell", "spend", "sphere", "spice", "spider", "spike", "spin", "spirit", "split",
    "spoil", "sponsor", "spoon", "sport", "spot", "spray", "spread", "spring", "spy", "square",
    "squeeze", "squirrel", "stable", "stadium", "staff", "stage", "stairs", "stamp", "stand",
    "start", "state", "stay", "steak", "steel", "stem", "step", "stereo", "stick", "still",
    "sting", "stock", "stomach", "stone", "stool", "story", "stove", "strategy", "street",
    "strike", "strong", "struggle", "student", "stuff", "stumble", "style", "subject", "submit",
    "subway", "success", "such", "sudden", "suffer", "sugar", "suggest", "suit", "summer", "sun",
    "sunny", "sunset", "super", "supply", "supreme", "sure", "surface", "surge", "surprise",
    "surround", "survey", "suspect", "sustain", "swallow", "swamp", "swap", "swarm", "swear",
    "sweet", "swift", "swim", "swing", "switch", "sword", "symbol", "symptom", "syrup", "system",
    "table", "tackle", "tag", "tail", "talent", "talk", "tank", "tape", "target", "task", "taste",
    "tattoo", "taxi", "teach", "team", "tell", "ten", "tenant", "tennis", "tent", "term", "test",
    "text", "thank", "that", "theme", "then", "theory", "there", "they", "thing", "this",
    "thought", "three", "thrive", "throw", "thumb", "thunder", "ticket", "tide", "tiger", "tilt",
    "timber", "time", "tiny", "tip", "tired", "tissue", "title", "toast", "tobacco", "today",
    "toddler", "toe", "together", "toilet", "token", "tomato", "tomorrow", "tone", "tongue",
    "tonight", "tool", "tooth", "top", "topic", "topple", "torch", "tornado", "tortoise", "toss",
    "total", "tourist", "toward", "tower", "town", "toy", "track", "trade", "traffic", "tragic",
    "train", "transfer", "trap", "trash", "travel", "tray", "treat", "tree", "trend", "trial",
    "tribe", "trick", "trigger", "trim", "trip", "trophy", "trouble", "truck", "true", "truly",
    "trumpet", "trust", "truth", "try", "tube", "tuition", "tumble", "tuna", "tunnel", "turkey",
    "turn", "turtle", "twelve", "twenty", "twice", "twin", "twist", "two", "type", "typical",
    "ugly", "umbrella", "unable", "unaware", "uncle", "uncover", "under", "undo", "unfair",
    "unfold", "unhappy", "uniform", "unique", "unit", "universe", "unknown", "unlock", "until",
    "unusual", "unveil", "update", "upgrade", "uphold", "upon", "upper", "upset", "urban", "urge",
    "usage", "use", "used", "useful", "useless", "usual", "utility", "vacant", "vacuum", "vague",
    "valid", "valley", "valve", "van", "vanish", "vapor", "various", "vast", "vault", "vehicle",
    "velvet", "vendor", "venture", "venue", "verb", "verify", "version", "very", "vessel",
    "veteran", "viable", "vibrant", "vicious", "victory", "video", "view", "village", "vintage",
    "violin", "virtual", "virus", "visa", "visit", "visual", "vital", "vivid", "vocal", "voice",
    "void", "volcano", "volume", "vote", "voyage", "wage", "wagon", "wait", "walk", "wall",
    "walnut", "want", "warfare", "warm", "warrior", "wash", "wasp", "waste", "water", "wave",
    "way", "wealth", "weapon", "wear", "weasel", "weather", "web", "wedding", "weekend", "weird",
    "welcome", "west", "wet", "whale", "what", "wheat", "wheel", "when", "where", "whip",
    "whisper", "wide", "width", "wife", "wild", "will", "win", "window", "wine", "wing", "wink",
    "winner", "winter", "wire", "wisdom", "wise", "wish", "witness", "wolf", "woman", "wonder",
    "wood", "wool", "word", "work", "world", "worry", "worth", "wrap", "wreck", "wrestle", "wrist",
    "write", "wrong", "yard", "year", "yellow", "you", "young", "youth", "zebra", "zero", "zone",
    "zoo",
];

fn bip39_index(word: &str) -> Option<usize> {
    if !(3..=8).contains(&word.len()) || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let lower = word.to_ascii_lowercase();
    BIP39_ENGLISH.binary_search(&lower.as_str()).ok()
}

fn has_valid_bip39_checksum(indices: &[usize]) -> bool {
    if !matches!(indices.len(), 12 | 15 | 18 | 21 | 24) {
        return false;
    }
    let cs_bits = indices.len() / 3;
    let ent_bytes = (indices.len() * 11 - cs_bits) / 8;
    let mut bytes = vec![0u8; ent_bytes + 1];
    let mut bit_pos = 0usize;
    for &idx in indices {
        for shift in (0..11).rev() {
            if (idx >> shift) & 1 == 1 {
                bytes[bit_pos / 8] |= 1 << (7 - (bit_pos % 8));
            }
            bit_pos += 1;
        }
    }
    let mask = u8::MAX >> (8 - cs_bits);
    let actual_cs = (bytes[ent_bytes] >> (8 - cs_bits)) & mask;
    let expected_cs = (Sha256::digest(&bytes[..ent_bytes])[0] >> (8 - cs_bits)) & mask;
    actual_cs == expected_cs
}

fn is_clause_bip39_word(lower: &str) -> bool {
    matches!(
        lower,
        "when"
            | "you"
            | "this"
            | "that"
            | "will"
            | "have"
            | "please"
            | "nothing"
            | "because"
            | "until"
            | "before"
            | "since"
            | "where"
            | "what"
            | "they"
            | "can"
            | "must"
            | "there"
    )
}

fn is_prose_clause_bip39_word(lower: &str) -> bool {
    is_clause_bip39_word(lower)
        || matches!(
            lower,
            "click"
                | "page"
                | "board"
                | "card"
                | "project"
                | "agent"
                | "error"
                | "message"
                | "screen"
                | "window"
                | "panel"
        )
}

fn is_clause_bip39_idx(idx: usize) -> bool {
    is_clause_bip39_word(BIP39_ENGLISH[idx])
}

fn count_clause_bip39(indices: &[usize]) -> usize {
    indices.iter().filter(|&&i| is_clause_bip39_idx(i)).count()
}

fn is_prose_bip39_idx(idx: usize) -> bool {
    is_prose_clause_bip39_word(BIP39_ENGLISH[idx])
}

fn count_prose_bip39(indices: &[usize]) -> usize {
    indices.iter().filter(|&&i| is_prose_bip39_idx(i)).count()
}

fn accept_checksum_subwindow(
    indices: &[usize],
    w: usize,
    win_len: usize,
    structured: bool,
    cannibalizes_block: bool,
    unbounded_sides: usize,
) -> Option<(usize, usize, usize, usize, usize)> {
    let sub = &indices[w..w + win_len];
    if !has_valid_bip39_checksum(sub) {
        return None;
    }
    let prose_hits = count_prose_bip39(sub);
    let clause_hits = count_clause_bip39(sub);
    if !structured && cannibalizes_block && clause_hits > 0 {
        return None;
    }
    let edge_clause = is_clause_bip39_idx(sub[0]) || is_clause_bip39_idx(sub[win_len - 1]);
    let edge_prose_count =
        usize::from(is_prose_bip39_idx(sub[0])) + usize::from(is_prose_bip39_idx(sub[win_len - 1]));
    let edge_prose = edge_prose_count > 0;
    let ok = if win_len >= 18 {
        if structured {
            prose_hits <= 3 && clause_hits <= 1
        } else {
            prose_hits <= 2 && clause_hits <= 1 && !edge_clause && !(prose_hits == 2 && edge_prose)
        }
    } else if win_len == 15 {
        if structured {
            prose_hits <= 2 && clause_hits <= 1 && !edge_clause
        } else {
            prose_hits <= 2 && clause_hits <= 1 && !edge_clause && !(prose_hits == 2 && edge_prose)
        }
    } else if structured {
        prose_hits <= 2 && clause_hits <= 1 && !edge_clause
    } else {
        prose_hits <= 1 && !edge_prose
    };
    ok.then_some((
        usize::from(!structured),
        clause_hits,
        prose_hits,
        edge_prose_count,
        unbounded_sides,
    ))
}

fn has_mixed_internal_break(
    sep_breaks: &[bool],
    is_array: bool,
    start: usize,
    end: usize,
) -> bool {
    if is_array || end <= start + 1 || sep_breaks.len() < end {
        return false;
    }
    let inner = &sep_breaks[start + 1..end];
    inner.iter().any(|&b| b) && !inner.iter().all(|&b| b)
}

fn cannibalizes_clean_block(
    indices: &[usize],
    sep_breaks: &[bool],
    covered: &[bool],
    is_array: bool,
    start: usize,
    end: usize,
) -> bool {
    let n = indices.len();
    let len = end - start;
    if is_array || end <= start + 1 || sep_breaks.len() < end {
        return false;
    }
    let total_clause = count_clause_bip39(&indices[start..end]);
    if total_clause == 0 {
        return false;
    }
    let is_clean_block = |s: usize, e: usize, unstructured_side_len: usize| -> bool {
        if e > n || covered[s..e].iter().any(|&c| c) {
            return false;
        }
        if !has_valid_bip39_checksum(&indices[s..e]) {
            return false;
        }
        if has_mixed_internal_break(sep_breaks, is_array, s, e) {
            return false;
        }
        if count_prose_bip39(&indices[s..e]) != 0 {
            return false;
        }
        let structured = sep_breaks.get(s).copied().unwrap_or(false)
            && sep_breaks.get(e).copied().unwrap_or(false);
        if structured {
            return true;
        }
        let lb = s == 0
            || sep_breaks.get(s).copied().unwrap_or(false)
            || is_prose_bip39_idx(indices[s - 1]);
        let rb = e == n
            || sep_breaks.get(e).copied().unwrap_or(false)
            || is_prose_bip39_idx(indices[e]);
        lb && rb && unstructured_side_len <= 3
    };
    for b in (start + 1)..end {
        if !sep_breaks[b] {
            continue;
        }
        if is_clean_block(b, b + len, b - start)
            && count_clause_bip39(&indices[start..b]) == total_clause
        {
            return true;
        }
        if b >= len
            && is_clean_block(b - len, b, end - b)
            && count_clause_bip39(&indices[b..end]) == total_clause
        {
            return true;
        }
    }
    false
}

fn find_bip39_subwindows(
    indices: &[usize],
    sep_breaks: &[bool],
    is_array: bool,
) -> Vec<(usize, usize)> {
    let n = indices.len();
    if n <= 12 {
        return Vec::new();
    }
    let is_structured = |start: usize, end: usize| -> bool {
        is_array
            || (sep_breaks.get(start).copied().unwrap_or(false)
                && sep_breaks.get(end).copied().unwrap_or(false))
    };
    let count_unbounded_sides = |start: usize, end: usize| -> usize {
        if is_array {
            return 0;
        }
        let lb = start == 0
            || sep_breaks.get(start).copied().unwrap_or(false)
            || is_prose_bip39_idx(indices[start - 1]);
        let rb = end == n
            || sep_breaks.get(end).copied().unwrap_or(false)
            || is_prose_bip39_idx(indices[end]);
        usize::from(!lb) + usize::from(!rb)
    };
    let mut covered = vec![false; n];
    let mut ranges: Vec<(usize, usize)> = Vec::new();

    for win_len in [24usize, 21, 18, 15, 12] {
        if win_len >= n {
            continue;
        }
        let mut w = 0usize;
        while w + win_len <= n {
            if covered[w..w + win_len].iter().any(|&c| c) {
                w += 1;
                continue;
            }
            if let Some(mut best_score) = accept_checksum_subwindow(
                indices,
                w,
                win_len,
                is_structured(w, w + win_len),
                cannibalizes_clean_block(indices, sep_breaks, &covered, is_array, w, w + win_len),
                count_unbounded_sides(w, w + win_len),
            ) {
                let mut best_w = w;
                let max_overlap = (w + win_len).min(n - win_len + 1);
                for probe in (w + 1)..max_overlap {
                    if covered[probe..probe + win_len].iter().any(|&c| c) {
                        continue;
                    }
                    if let Some(score) = accept_checksum_subwindow(
                        indices,
                        probe,
                        win_len,
                        is_structured(probe, probe + win_len),
                        cannibalizes_clean_block(
                            indices,
                            sep_breaks,
                            &covered,
                            is_array,
                            probe,
                            probe + win_len,
                        ),
                        count_unbounded_sides(probe, probe + win_len),
                    ) {
                        if score < best_score {
                            best_w = probe;
                            best_score = score;
                        }
                    }
                }
                let s_idx = best_w;
                let e_idx = best_w + win_len;
                for slot in &mut covered[s_idx..e_idx] {
                    *slot = true;
                }
                ranges.push((s_idx, e_idx));
                w = e_idx;
            } else {
                w += 1;
            }
        }
    }

    for win_len in [24usize, 21, 18, 15, 12] {
        if win_len >= n || (win_len < 24 && n >= 24) {
            continue;
        }
        let mut w = 0usize;
        while w + win_len <= n {
            if covered[w..w + win_len].iter().any(|&c| c) {
                w += 1;
                continue;
            }
            let sub = &indices[w..w + win_len];
            let prose_hits = count_prose_bip39(sub);
            if win_len == 24 {
                let clause_hits = count_clause_bip39(sub);
                if !(prose_hits < 3 && clause_hits <= 1) {
                    w += 1;
                    continue;
                }
                let mut best_w = w;
                let mut best_score = (
                    clause_hits,
                    prose_hits,
                    usize::from(is_prose_bip39_idx(sub[0]))
                        + usize::from(is_prose_bip39_idx(sub[win_len - 1])),
                );
                if best_score.1 > 0 {
                    let max_overlap = (w + win_len).min(n - win_len + 1);
                    for probe in (w + 1)..max_overlap {
                        if covered[probe..probe + win_len].iter().any(|&c| c) {
                            continue;
                        }
                        let p_sub = &indices[probe..probe + win_len];
                        let p_clause = count_clause_bip39(p_sub);
                        let p_prose = count_prose_bip39(p_sub);
                        if p_clause == 0 && p_prose < 3 {
                            let score = (
                                0usize,
                                p_prose,
                                usize::from(is_prose_bip39_idx(p_sub[0]))
                                    + usize::from(is_prose_bip39_idx(p_sub[win_len - 1])),
                            );
                            if score < best_score {
                                best_w = probe;
                                best_score = score;
                            }
                        }
                    }
                }
                let mut s_idx = best_w;
                let mut e_idx = best_w + win_len;
                if is_structured(best_w, best_w + win_len) {
                    while s_idx > 0
                        && !covered[s_idx - 1]
                        && !is_prose_bip39_idx(indices[s_idx - 1])
                    {
                        s_idx -= 1;
                    }
                    while e_idx < n && !covered[e_idx] && !is_prose_bip39_idx(indices[e_idx]) {
                        e_idx += 1;
                    }
                }
                for slot in &mut covered[s_idx..e_idx] {
                    *slot = true;
                }
                ranges.push((s_idx, e_idx));
                w = e_idx;
            } else {
                let left_bound = w == 0
                    || sep_breaks.get(w).copied().unwrap_or(false)
                    || is_prose_bip39_idx(indices[w - 1]);
                let right_bound = w + win_len == n
                    || sep_breaks.get(w + win_len).copied().unwrap_or(false)
                    || is_prose_bip39_idx(indices[w + win_len]);
                let allowed = prose_hits == 0 && (is_array || (left_bound && right_bound));
                if !allowed {
                    w += 1;
                    continue;
                }
                let s_idx = w;
                let e_idx = w + win_len;
                for slot in &mut covered[s_idx..e_idx] {
                    *slot = true;
                }
                ranges.push((s_idx, e_idx));
                w = e_idx;
            }
        }
    }

    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable_by_key(|r| r.0);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                if e > last.1 {
                    last.1 = e;
                }
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

fn should_redact_bip39_run(indices: &[usize], numbered: bool) -> bool {
    let len = indices.len();
    if len < 12 {
        return false;
    }
    if numbered {
        return true;
    }
    let prose_hits = count_prose_bip39(indices);
    let clause_hits = count_clause_bip39(indices);
    if has_valid_bip39_checksum(indices) {
        let ok = if len >= 18 {
            prose_hits <= 4 && clause_hits <= 2
        } else if len == 15 {
            prose_hits <= 3 && clause_hits <= 1
        } else {
            prose_hits <= 2 && clause_hits <= 1
        };
        if ok {
            return true;
        }
    }
    prose_hits < if len >= 24 { 3 } else { 2 } && clause_hits <= 1
}

fn consume_json_quote(bytes: &[u8], idx: usize) -> Option<(usize, &'static str)> {
    if idx < bytes.len() && bytes[idx] == b'"' {
        Some((idx + 1, "\""))
    } else if idx + 1 < bytes.len() && bytes[idx] == b'\\' && bytes[idx + 1] == b'"' {
        Some((idx + 2, "\\\""))
    } else {
        None
    }
}

/// Redact JSON string arrays of 12+ / 24+ BIP-39 words (`["abandon","ability",...]`) while keeping valid JSON.
fn redact_quoted_bip39_arrays(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let Some((after_open, delim)) = consume_json_quote(bytes, i) else {
            i += 1;
            continue;
        };
        let mut word_end = after_open;
        while word_end < bytes.len() && bytes[word_end].is_ascii_alphabetic() {
            word_end += 1;
        }
        let Some(first_idx) = bip39_index(&input[after_open..word_end]) else {
            i = match consume_json_quote(bytes, word_end) {
                Some((after_close, close_d)) if close_d == delim => after_close,
                _ => after_open,
            };
            continue;
        };
        let Some((mut pos, close_delim)) = consume_json_quote(bytes, word_end) else {
            i = after_open;
            continue;
        };
        if close_delim != delim {
            i = after_open;
            continue;
        }
        let mut indices = vec![first_idx];
        let mut elem_spans = vec![(i, pos)];
        let mut last_end = pos;
        loop {
            let mut p = pos;
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            if p >= bytes.len() || bytes[p] != b',' {
                break;
            }
            p += 1;
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            let elem_start = p;
            let Some((next_word_start, next_open)) = consume_json_quote(bytes, p) else {
                break;
            };
            if next_open != delim {
                break;
            }
            let mut next_word_end = next_word_start;
            while next_word_end < bytes.len() && bytes[next_word_end].is_ascii_alphabetic() {
                next_word_end += 1;
            }
            let Some(w_idx) = bip39_index(&input[next_word_start..next_word_end]) else {
                break;
            };
            let Some((after_close, next_close)) = consume_json_quote(bytes, next_word_end) else {
                break;
            };
            if next_close != delim {
                break;
            }
            indices.push(w_idx);
            elem_spans.push((elem_start, after_close));
            pos = after_close;
            last_end = pos;
        }
        if should_redact_bip39_run(&indices, false) {
            out.push_str(&input[cursor..i]);
            out.push_str(delim);
            out.push_str("<redacted>");
            out.push_str(delim);
            cursor = last_end;
            i = last_end;
        } else if indices.len() > 12 {
            for (s_idx, e_idx) in find_bip39_subwindows(&indices, &[], true) {
                let rep_start = elem_spans[s_idx].0;
                let rep_end = elem_spans[e_idx - 1].1;
                out.push_str(&input[cursor..rep_start]);
                out.push_str(delim);
                out.push_str("<redacted>");
                out.push_str(delim);
                cursor = rep_end;
            }
            i = last_end;
        } else {
            i = last_end;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

#[derive(Clone, Copy)]
enum MnemonicScanItem {
    Sep {
        line_break: bool,
    },
    Comma,
    Ordinal(usize),
    Word {
        start: usize,
        end: usize,
        bip39: Option<usize>,
    },
    Break,
}

/// Redact runs of 24 consecutive BIP-39 words (and unambiguous 12+ word BIP-39 recovery phrases)
/// case-insensitively across whitespace, commas, newlines, JSON `\n` escapes, and `1.`/`1)` numbering.
fn redact_bip39_phrases(input: &str) -> String {
    let s = redact_quoted_bip39_arrays(input);
    let bytes = s.as_bytes();
    let mut items: Vec<MnemonicScanItem> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'n' | b'r' => {
                    items.push(MnemonicScanItem::Sep { line_break: true });
                    i += 2;
                    continue;
                }
                b't' => {
                    items.push(MnemonicScanItem::Sep { line_break: false });
                    i += 2;
                    continue;
                }
                b'"' | b'\'' | b'\\' => {
                    items.push(MnemonicScanItem::Break);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let ch = s[i..].chars().next().unwrap_or('\0');
        if ch.is_whitespace() {
            let mut line_break = matches!(ch, '\n' | '\r');
            i += ch.len_utf8();
            while i < bytes.len() {
                let next = s[i..].chars().next().unwrap_or('\0');
                if next.is_whitespace() {
                    if matches!(next, '\n' | '\r') {
                        line_break = true;
                    }
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
            items.push(MnemonicScanItem::Sep { line_break });
            continue;
        }
        if ch == ',' {
            items.push(MnemonicScanItem::Comma);
            i += 1;
            continue;
        }
        if ch.is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let bip39 = bip39_index(&s[start..i]);
            items.push(MnemonicScanItem::Word {
                start,
                end: i,
                bip39,
            });
            continue;
        }
        if ch.is_ascii_digit() {
            let start = i;
            let mut d_end = i + 1;
            while d_end < bytes.len() && bytes[d_end].is_ascii_digit() {
                d_end += 1;
            }
            let digit_len = d_end - start;
            if (1..=2).contains(&digit_len)
                && d_end < bytes.len()
                && matches!(bytes[d_end], b'.' | b')')
            {
                let after = d_end + 1;
                let followed_by_word_or_sep = after < bytes.len()
                    && (bytes[after].is_ascii_alphabetic()
                        || s[after..].chars().next().is_some_and(char::is_whitespace)
                        || (bytes[after] == b'\\'
                            && after + 1 < bytes.len()
                            && matches!(bytes[after + 1], b'n' | b'r' | b't')));
                if followed_by_word_or_sep {
                    items.push(MnemonicScanItem::Ordinal(start));
                    i = after;
                    continue;
                }
            }
            i = d_end;
            items.push(MnemonicScanItem::Break);
            continue;
        }
        items.push(MnemonicScanItem::Break);
        i += ch.len_utf8();
    }

    let mut replacements: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < items.len() {
        let mut cur = idx;
        let mut ord_start: Option<usize> = None;
        if let MnemonicScanItem::Ordinal(o_start) = items[cur] {
            ord_start = Some(o_start);
            cur += 1;
            while cur < items.len() && matches!(items[cur], MnemonicScanItem::Sep { .. }) {
                cur += 1;
            }
        }
        let Some(MnemonicScanItem::Word {
            start: first_word_start,
            end: mut last_word_end,
            bip39: Some(first_bip39),
        }) = items.get(cur).copied()
        else {
            idx += 1;
            continue;
        };

        let run_start = ord_start.unwrap_or(first_word_start);
        let mut numbered = ord_start.is_some();
        let mut run_indices = vec![first_bip39];
        let mut run_spans = vec![(run_start, last_word_end)];
        let mut sep_breaks = vec![true];
        let mut next_cur = cur + 1;

        loop {
            let mut probe = next_cur;
            let mut saw_sep_or_comma = false;
            let mut saw_line_break = false;
            let mut saw_comma = false;
            let mut saw_ord = false;
            while probe < items.len() {
                match items[probe] {
                    MnemonicScanItem::Sep { line_break } => {
                        saw_sep_or_comma = true;
                        if line_break {
                            saw_line_break = true;
                        }
                        probe += 1;
                    }
                    MnemonicScanItem::Comma if !saw_comma => {
                        saw_sep_or_comma = true;
                        saw_comma = true;
                        probe += 1;
                    }
                    MnemonicScanItem::Ordinal(_) if saw_sep_or_comma && !saw_ord => {
                        saw_ord = true;
                        probe += 1;
                    }
                    _ => break,
                }
            }
            if !saw_sep_or_comma {
                break;
            }
            let Some(MnemonicScanItem::Word {
                start: w_start,
                end,
                bip39: Some(w_idx),
            }) = items.get(probe).copied()
            else {
                break;
            };
            if saw_ord {
                numbered = true;
            }
            run_indices.push(w_idx);
            run_spans.push((w_start, end));
            sep_breaks.push(saw_line_break || saw_comma || saw_ord);
            last_word_end = end;
            next_cur = probe + 1;
        }
        sep_breaks.push(true);

        if should_redact_bip39_run(&run_indices, numbered) {
            replacements.push((run_start, last_word_end));
        } else if run_indices.len() > 12 {
            for (s_idx, e_idx) in find_bip39_subwindows(&run_indices, &sep_breaks, false) {
                replacements.push((run_spans[s_idx].0, run_spans[e_idx - 1].1));
            }
        }
        idx = next_cur;
    }

    if replacements.is_empty() {
        return s;
    }
    let mut out = String::with_capacity(s.len());
    let mut cursor = 0usize;
    for (start, end) in replacements {
        if start >= cursor && end >= start {
            out.push_str(&s[cursor..start]);
            out.push_str("<redacted>");
            cursor = end;
        }
    }
    out.push_str(&s[cursor..]);
    out
}

fn is_home_root_segment(seg: &str) -> bool {
    seg.eq_ignore_ascii_case("users") || seg.eq_ignore_ascii_case("home")
}

fn is_path_segment_char(c: char) -> bool {
    !c.is_whitespace()
        && !matches!(
            c,
            '/' | '\\'
                | ':'
                | '"'
                | '\''
                | '`'
                | '<'
                | '>'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | ','
                | ';'
                | '?'
                | '#'
                | '&'
                | '='
        )
}

fn consume_path_sep(chars: &[char], idx: usize) -> Option<usize> {
    if idx >= chars.len() {
        return None;
    }
    if chars[idx] == '/' {
        return Some(idx + 1);
    }
    if chars[idx] == '\\' {
        if idx + 1 < chars.len() && (chars[idx + 1] == '\\' || chars[idx + 1] == '/') {
            return Some(idx + 2);
        }
        return Some(idx + 1);
    }
    None
}

/// Redact configured home directory and POSIX/Windows/JSON-escaped home prefixes by scanning segments.
fn redact_home_paths(input: &str) -> String {
    let mut s = input.to_string();
    let home = config_env::home_dir();
    let trimmed_home = home.trim_end_matches(['/', '\\']);
    if trimmed_home.len() > 1 && trimmed_home != "." {
        s = replace_ascii_case_insensitive(&s, trimmed_home, "~");
        if trimmed_home.contains('\\') {
            let escaped = trimmed_home.replace('\\', "\\\\");
            s = replace_ascii_case_insensitive(&s, &escaped, "~");
        }
        if trimmed_home.contains('/') {
            let escaped = trimmed_home.replace('/', "\\/");
            s = replace_ascii_case_insensitive(&s, &escaped, "~");
        }
    }

    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if i + 3 < chars.len() && chars[i].is_ascii_alphabetic() && chars[i + 1] == ':' {
            if let Some(next_i) = consume_home_prefix(&chars, i + 2) {
                out.push('~');
                i = next_i;
                continue;
            }
        }
        if chars[i] == '/' || chars[i] == '\\' {
            let boundary_ok = i == 0
                || (!chars[i - 1].is_ascii_alphanumeric()
                    && !matches!(chars[i - 1], '_' | '.' | '~'));
            if boundary_ok {
                if let Some(next_i) = consume_home_prefix(&chars, i) {
                    out.push('~');
                    i = next_i;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// If `chars[slash_idx..]` begins with `<sep><users|home><sep><user_segment>`, returns the index
/// immediately after `<user_segment>` (leaving any trailing separator intact so `/<root>/<name>/x` -> `~/x`).
fn consume_home_prefix(chars: &[char], slash_idx: usize) -> Option<usize> {
    let start1 = consume_path_sep(chars, slash_idx)?;
    let mut end1 = start1;
    while end1 < chars.len() && chars[end1].is_ascii_alphabetic() {
        end1 += 1;
    }
    if end1 == start1 {
        return None;
    }
    let seg1: String = chars[start1..end1].iter().collect();
    if !is_home_root_segment(&seg1) {
        return None;
    }
    let start2 = consume_path_sep(chars, end1)?;
    let mut end2 = start2;
    while end2 < chars.len() && is_path_segment_char(chars[end2]) {
        end2 += 1;
    }
    if end2 == start2 {
        return None;
    }
    Some(end2)
}

fn replace_ascii_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || !needle.is_ascii() {
        return haystack.replace(needle, replacement);
    }
    let needle_bytes = needle.as_bytes();
    let hay_bytes = haystack.as_bytes();
    if hay_bytes.len() < needle_bytes.len() {
        return haystack.to_string();
    }
    let mut out = String::with_capacity(haystack.len());
    let mut cursor = 0;
    let mut i = 0;
    while i + needle_bytes.len() <= hay_bytes.len() {
        if haystack.is_char_boundary(i)
            && haystack.is_char_boundary(i + needle_bytes.len())
            && hay_bytes[i..i + needle_bytes.len()].eq_ignore_ascii_case(needle_bytes)
        {
            out.push_str(&haystack[cursor..i]);
            out.push_str(replacement);
            i += needle_bytes.len();
            cursor = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&haystack[cursor..]);
    out
}

fn redact_pem_blocks(input: &str) -> String {
    let mut s = input.to_string();
    while let Some(start) = s.find("-----BEGIN ") {
        let rest = &s[start..];
        if let Some(end_marker) = rest.find("-----END ") {
            let after_end = &rest[end_marker + 9..];
            if let Some(close) = after_end.find("-----") {
                let finish = start + end_marker + 9 + close + 5;
                s.replace_range(start..finish, "<redacted>");
                continue;
            }
        }
        if start > 0 && s.as_bytes()[start - 1] == b'"' {
            let bytes = s.as_bytes();
            let mut p = start;
            let mut end_quote = None;
            while p < bytes.len() {
                if bytes[p] == b'\\' && p + 1 < bytes.len() {
                    if bytes[p + 1] == b'"' && start >= 2 && bytes[start - 2] == b'\\' {
                        end_quote = Some(p);
                        break;
                    }
                    p += 2;
                    continue;
                }
                if bytes[p] == b'"' {
                    end_quote = Some(p);
                    break;
                }
                p += 1;
            }
            if let Some(q) = end_quote {
                s.replace_range(start..q, "<redacted>");
                continue;
            }
        }
        s.replace_range(start.., "<redacted>");
        break;
    }
    s
}

fn is_email_local_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}

fn is_email_domain_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-')
}

fn looks_like_email(token: &str) -> bool {
    let Some((local, domain)) = token.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || domain.len() < 4
        || domain.contains('@')
        || local.starts_with('.')
        || local.ends_with('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
    {
        return false;
    }
    if !local.chars().all(is_email_local_char) || !domain.chars().all(is_email_domain_char) {
        return false;
    }
    let Some((_, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    tld.len() >= 2 && tld.len() <= 16 && tld.chars().all(|c| c.is_ascii_alphabetic())
}

fn has_secret_prefix(core: &str) -> bool {
    let lower = core.to_ascii_lowercase();
    if lower.starts_with("lastcorp-connect-") && core.len() > "lastcorp-connect-".len() {
        return true;
    }
    let prefixes = [
        "ghp_",
        "github_pat_",
        "gho_",
        "ghs_",
        "ghu_",
        "ghr_",
        "sk-",
        "xai-",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "xoxs-",
        "npm_",
    ];
    if prefixes.iter().any(|p| lower.starts_with(p)) && core.len() >= 10 {
        return true;
    }
    if core.starts_with("AIza") && core.len() >= 16 {
        return true;
    }
    if (core.starts_with("AKIA") || core.starts_with("ASIA"))
        && core.len() >= 16
        && core[4..]
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return true;
    }
    if core.starts_with("eyJ") && core.len() >= 20 {
        let mut parts = core.split('.');
        let ok_part = |p: &str| {
            p.len() >= 5
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '='))
        };
        if let (Some(p1), Some(p2), Some(p3)) = (parts.next(), parts.next(), parts.next()) {
            if ok_part(p1) && ok_part(p2) && ok_part(p3) {
                return true;
            }
        }
    }
    false
}

fn looks_like_long_secret(core: &str) -> bool {
    if core.len() < 32 {
        return false;
    }
    let lower = core.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ws://")
        || lower.starts_with("wss://")
    {
        return false;
    }
    if core.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    let stripped = core.trim_end_matches('=');
    let eq_count = core.len() - stripped.len();
    if eq_count > 2 || stripped.is_empty() || stripped.contains('=') {
        return false;
    }
    let valid_chars = stripped
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '_' | '-'));
    if !valid_chars {
        return false;
    }
    if core.contains('/') {
        let strict_b64_chars = stripped
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/'));
        if (stripped.contains('+') || eq_count > 0) && strict_b64_chars {
            let has_upper = stripped.chars().any(|c| c.is_ascii_uppercase());
            let has_lower = stripped.chars().any(|c| c.is_ascii_lowercase());
            let has_digit = stripped.chars().any(|c| c.is_ascii_digit());
            let has_b64_sym = true;
            return (has_upper && has_lower && has_digit)
                || (has_b64_sym && (has_upper || has_digit));
        }
        if core.split('/').any(|seg| {
            (seg.len() >= 32 && seg.chars().all(|c| c.is_ascii_hexdigit()))
                || (seg.len() >= 20
                    && seg.chars().any(|c| c.is_ascii_uppercase())
                    && seg.chars().any(|c| c.is_ascii_lowercase())
                    && seg.chars().any(|c| c.is_ascii_digit()))
        }) {
            return true;
        }
        if strict_b64_chars && !core.ends_with('/') {
            let mixed_segs = core
                .split('/')
                .filter(|seg| {
                    seg.len() >= 6
                        && seg.chars().any(|c| c.is_ascii_uppercase())
                        && seg.chars().any(|c| c.is_ascii_lowercase())
                        && seg.chars().any(|c| c.is_ascii_digit())
                })
                .count();
            if mixed_segs >= 2 {
                return true;
            }
        }
        return false;
    }
    let has_upper = stripped.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = stripped.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = stripped.chars().any(|c| c.is_ascii_digit());
    let has_b64_sym = stripped.contains('+') || eq_count > 0;
    (has_upper && has_lower && has_digit) || (has_b64_sym && (has_upper || has_digit))
}

fn normalize_key_name(key: &str) -> String {
    let trimmed = key.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let bytes = trimmed.as_bytes();
    let mut out = String::with_capacity(trimmed.len() + 4);
    for i in 0..bytes.len() {
        let b = bytes[i];
        if matches!(b, b'-' | b'.' | b'_') {
            if !out.ends_with('_') {
                out.push('_');
            }
            continue;
        }
        if b.is_ascii_uppercase() && i > 0 {
            let prev = bytes[i - 1];
            let next_is_lower = i + 1 < bytes.len() && bytes[i + 1].is_ascii_lowercase();
            if (prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next_is_lower))
                && !out.ends_with('_')
            {
                out.push('_');
            }
        }
        out.push((b as char).to_ascii_lowercase());
    }
    out
}

fn is_sensitive_key_name(key: &str) -> bool {
    let k = normalize_key_name(key);
    if k.is_empty() {
        return false;
    }
    matches!(
        k.as_str(),
        "token"
            | "secret"
            | "password"
            | "passwd"
            | "pwd"
            | "passphrase"
            | "passcode"
            | "api_key"
            | "apikey"
            | "private_key"
            | "secret_key"
            | "access_key"
            | "access_key_id"
            | "client_key"
            | "signing_key"
            | "master_key"
            | "auth_key"
            | "encryption_key"
            | "pairing_code"
            | "connect_code"
            | "phone_code"
            | "auth_code"
            | "device_code"
            | "recovery_code"
            | "backup_code"
            | "recovery_phrase"
            | "seed_phrase"
            | "mnemonic"
            | "seed"
            | "authorization"
            | "proxy_authorization"
            | "cookie"
            | "set_cookie"
            | "session"
            | "session_id"
            | "sessionid"
            | "sig"
            | "signature"
            | "credentials"
            | "credential"
            | "bearer"
            | "x_amz_credential"
            | "x_amz_security_token"
            | "x_goog_signature"
            | "x_goog_credential"
    ) || k.ends_with("token")
        || k.ends_with("secret")
        || k.ends_with("password")
        || k.ends_with("passwd")
        || k.ends_with("passphrase")
        || k.ends_with("passcode")
        || k.ends_with("_api_key")
        || k.ends_with("apikey")
        || k.ends_with("_private_key")
        || k.ends_with("privatekey")
        || k.ends_with("_secret_key")
        || k.ends_with("secretkey")
        || k.ends_with("_access_key")
        || k.ends_with("accesskey")
        || k.ends_with("_access_key_id")
        || k.ends_with("accesskeyid")
        || k.ends_with("_signing_key")
        || k.ends_with("signingkey")
        || k.ends_with("_master_key")
        || k.ends_with("masterkey")
        || k.ends_with("_auth_key")
        || k.ends_with("authkey")
        || k.ends_with("_client_key")
        || k.ends_with("clientkey")
        || k.ends_with("_encryption_key")
        || k.ends_with("encryptionkey")
        || k.ends_with("_session_id")
        || k.ends_with("sessionid")
        || k.ends_with("_pairing_code")
        || k.ends_with("pairingcode")
        || k.ends_with("_connect_code")
        || k.ends_with("connectcode")
        || k.ends_with("_auth_code")
        || k.ends_with("authcode")
        || k.ends_with("_phone_code")
        || k.ends_with("phonecode")
        || k.ends_with("_device_code")
        || k.ends_with("devicecode")
        || k.ends_with("_recovery_code")
        || k.ends_with("recoverycode")
        || k.ends_with("_backup_code")
        || k.ends_with("backupcode")
        || k.ends_with("_recovery_phrase")
        || k.ends_with("recoveryphrase")
        || k.ends_with("_seed_phrase")
        || k.ends_with("seedphrase")
        || k.ends_with("_mnemonic")
        || k.ends_with("mnemonic")
        || k.ends_with("_cookie")
        || k.ends_with("_authorization")
        || k.ends_with("_signature")
        || k.ends_with("_credential")
        || k.ends_with("_credentials")
}

fn is_sensitive_query_param(key: &str) -> bool {
    let kl = key
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.'))
        .to_ascii_lowercase();
    if kl.is_empty() {
        return false;
    }
    is_sensitive_key_name(key)
        || [
            "token",
            "secret",
            "password",
            "passwd",
            "pwd",
            "apikey",
            "key",
            "auth",
            "code",
            "sig",
            "signature",
            "cookie",
            "session",
            "credential",
            "credentials",
            "bearer",
        ]
        .iter()
        .any(|s| kl == *s || kl.ends_with(s))
}

fn scrub_query_pairs(query: &str) -> String {
    query
        .split('&')
        .map(|pair| {
            if let Some((k, v)) = pair.split_once('=') {
                if !v.is_empty()
                    && (is_sensitive_query_param(k)
                        || has_secret_prefix(v)
                        || looks_like_long_secret(v))
                {
                    return format!("{k}=<redacted>");
                }
            }
            pair.to_string()
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn scrub_url_path_segments(path: &str) -> String {
    path.split('/')
        .map(|seg| {
            if has_secret_prefix(seg) || looks_like_long_secret(seg) {
                "<redacted>"
            } else if looks_like_email(seg) {
                "<email>"
            } else {
                seg
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn scrub_url_token(url: &str) -> String {
    let mut cleaned = url.to_string();
    for scheme in ["https://", "http://", "wss://", "ws://"] {
        if let Some(rest) = cleaned.strip_prefix(scheme) {
            let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            if let Some(at_pos) = rest[..authority_end].find('@') {
                cleaned = format!("{scheme}<redacted>@{}", &rest[at_pos + 1..]);
                break;
            }
        }
    }
    while let Some(idx) = cleaned.find("/files/") {
        let after = &cleaned[idx + 7..];
        let hex_len = after.chars().take_while(|c| c.is_ascii_hexdigit()).count();
        if hex_len >= 32 {
            cleaned = format!("{}<redacted>{}", &cleaned[..idx + 7], &after[hex_len..]);
        } else {
            break;
        }
    }
    let (base_and_path, query_and_frag) = match cleaned.find('?') {
        Some(q_idx) => (&cleaned[..q_idx], Some(&cleaned[q_idx + 1..])),
        None => (cleaned.as_str(), None),
    };
    let scrubbed_base = if let Some(scheme_end) = base_and_path.find("://") {
        let after_scheme = &base_and_path[scheme_end + 3..];
        if let Some(slash) = after_scheme.find('/') {
            let authority_end = scheme_end + 3 + slash;
            format!(
                "{}{}",
                &base_and_path[..authority_end],
                scrub_url_path_segments(&base_and_path[authority_end..])
            )
        } else {
            base_and_path.to_string()
        }
    } else {
        scrub_url_path_segments(base_and_path)
    };
    if let Some(qf) = query_and_frag {
        let (query, frag) = match qf.find('#') {
            Some(f) => (&qf[..f], &qf[f..]),
            None => (qf, ""),
        };
        format!("{scrubbed_base}?{}{frag}", scrub_query_pairs(query))
    } else {
        scrubbed_base
    }
}

/// Read the content of a quoted JSON string starting right after `delim` (`"` or `\"`),
/// returning `(content_end_idx, after_closing_delim_idx)`.
fn scan_quoted_content(bytes: &[u8], start: usize, delim: &str) -> Option<(usize, usize)> {
    let mut p = start;
    if delim == "\"" {
        while p < bytes.len() {
            if bytes[p] == b'\\' {
                p += if p + 1 < bytes.len() { 2 } else { 1 };
                continue;
            }
            if bytes[p] == b'"' {
                return Some((p, p + 1));
            }
            p += 1;
        }
    } else {
        while p + 1 < bytes.len() {
            if bytes[p] == b'\\' && bytes[p + 1] == b'"' {
                return Some((p, p + 2));
            }
            if bytes[p] == b'\\' && p + 2 < bytes.len() && bytes[p + 1] == b'\\' {
                p += 2;
                continue;
            }
            if bytes[p] == b'"' {
                return None;
            }
            p += 1;
        }
    }
    None
}

/// Redact sensitive `"key": "value"` and `\"key\": \"value\"` pairs inside compact or formatted JSON
/// while preserving benign keys and valid JSON syntax.
fn redact_quoted_json_pairs(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let Some((key_start, delim)) = consume_json_quote(bytes, i) else {
            i += 1;
            continue;
        };
        let Some((key_end, after_key_quote)) = scan_quoted_content(bytes, key_start, delim) else {
            i = key_start;
            continue;
        };
        let key_str = &input[key_start..key_end];
        let mut p = after_key_quote;
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if p >= bytes.len() || bytes[p] != b':' {
            i = key_start;
            continue;
        }
        p += 1;
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if !is_sensitive_key_name(key_str) {
            i = p;
            continue;
        }
        if let Some((val_start, val_delim)) = consume_json_quote(bytes, p) {
            if val_delim == delim {
                if let Some((val_end, after_val_quote)) =
                    scan_quoted_content(bytes, val_start, delim)
                {
                    if val_end > val_start {
                        out.push_str(&input[cursor..val_start]);
                        out.push_str("<redacted>");
                        cursor = val_end;
                    }
                    i = after_val_quote;
                    continue;
                }
            }
        } else if p < bytes.len()
            && (bytes[p].is_ascii_digit() || bytes[p] == b'-')
            && !input[p..].starts_with("null")
        {
            let mut val_end = p + 1;
            while val_end < bytes.len()
                && (bytes[val_end].is_ascii_alphanumeric()
                    || matches!(bytes[val_end], b'.' | b'_' | b'-' | b'+'))
            {
                val_end += 1;
            }
            out.push_str(&input[cursor..p]);
            out.push_str(delim);
            out.push_str("<redacted>");
            out.push_str(delim);
            cursor = val_end;
            i = val_end;
            continue;
        }
        i = p;
    }
    out.push_str(&input[cursor..]);
    out
}

fn is_url_stop_char(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | '\\')
}

/// Scrub URLs (`http(s)://`, `ws(s)://`), `/files/<32+hex>`, and standalone `?key=val` / `&key=val`
/// query secrets wherever they appear inside prose, compound tokens, or JSON strings.
fn redact_urls_and_queries(input: &str) -> String {
    let mut s = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &input[i..];
        if rest.starts_with("https://")
            || rest.starts_with("http://")
            || rest.starts_with("wss://")
            || rest.starts_with("ws://")
        {
            let mut end = i;
            let mut open_parens = 0usize;
            let mut open_brackets = 0usize;
            while end < bytes.len() {
                let c = input[end..].chars().next().unwrap_or('\0');
                if is_url_stop_char(c) {
                    break;
                }
                if c == '(' {
                    open_parens += 1;
                } else if c == ')' {
                    if open_parens == 0 {
                        break;
                    }
                    open_parens -= 1;
                } else if c == '[' {
                    open_brackets += 1;
                } else if c == ']' {
                    if open_brackets == 0 {
                        break;
                    }
                    open_brackets -= 1;
                } else if c == '}' {
                    break;
                }
                end += c.len_utf8();
            }
            while end > i {
                let last = input[..end].chars().next_back().unwrap_or('\0');
                if matches!(last, '.' | ',' | ';' | '!' | '?' | ':') {
                    end -= last.len_utf8();
                } else {
                    break;
                }
            }
            s.push_str(&scrub_url_token(&input[i..end]));
            i = end;
            continue;
        }
        if let Some(after) = rest.strip_prefix("/files/") {
            let hex_len = after.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
            if hex_len >= 32 {
                s.push_str("/files/<redacted>");
                i += 7 + hex_len;
                continue;
            }
        }
        if matches!(bytes[i], b'?' | b'&') {
            let sep = bytes[i] as char;
            let k_start = i + 1;
            let mut k_end = k_start;
            while k_end < bytes.len()
                && (bytes[k_end].is_ascii_alphanumeric()
                    || matches!(bytes[k_end], b'_' | b'-' | b'.'))
            {
                k_end += 1;
            }
            if k_end > k_start && k_end < bytes.len() && bytes[k_end] == b'=' {
                let key = &input[k_start..k_end];
                let v_start = k_end + 1;
                let mut v_end = v_start;
                while v_end < bytes.len() {
                    let c = input[v_end..].chars().next().unwrap_or('\0');
                    if is_url_stop_char(c) || matches!(c, '&' | '#' | ')' | ']' | '}' | ',' | ';') {
                        break;
                    }
                    v_end += c.len_utf8();
                }
                let val = &input[v_start..v_end];
                if !val.is_empty()
                    && val != "<redacted>"
                    && (is_sensitive_query_param(key)
                        || has_secret_prefix(val)
                        || looks_like_long_secret(val))
                {
                    s.push(sep);
                    s.push_str(key);
                    s.push_str("=<redacted>");
                    i = v_end;
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap_or('\0');
        s.push(ch);
        i += ch.len_utf8();
    }
    s
}

fn is_inline_val_stop(s: &str, idx: usize) -> bool {
    let bytes = s.as_bytes();
    if idx >= bytes.len() {
        return true;
    }
    if bytes[idx] == b'\\'
        && idx + 1 < bytes.len()
        && matches!(bytes[idx + 1], b'n' | b'r' | b't' | b'"' | b'\'')
    {
        return true;
    }
    let c = s[idx..].chars().next().unwrap_or('\0');
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | ',' | ';' | ')' | ']' | '}' | '<' | '>'
        )
}

fn looks_like_auth_credential(scheme_lower: &str, cred: &str) -> bool {
    if cred.is_empty() || cred == "<redacted>" {
        return false;
    }
    if scheme_lower == "bearer" {
        return cred.len() >= 4
            && !matches!(
                cred.to_ascii_lowercase().as_str(),
                "of" | "is" | "was" | "bond" | "bonds" | "shares" | "check" | "checks"
            );
    }
    if has_secret_prefix(cred) || looks_like_long_secret(cred) {
        return true;
    }
    cred.len() >= 8
        && (cred
            .chars()
            .any(|c| c.is_ascii_digit() || matches!(c, '+' | '/' | '=' | '_' | '-' | '.'))
            || (cred.chars().any(|c| c.is_ascii_uppercase())
                && cred.chars().any(|c| c.is_ascii_lowercase())))
}

fn is_auth_header_key(ident: &str) -> bool {
    matches!(
        normalize_key_name(ident).as_str(),
        "authorization" | "proxy_authorization"
    )
}

fn is_auth_scheme(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "bearer"
            | "basic"
            | "token"
            | "apikey"
            | "api_key"
            | "api-key"
            | "key"
            | "digest"
            | "negotiate"
            | "ntlm"
            | "oauth"
            | "hmac"
            | "aws4-hmac-sha256"
            | "hoba"
            | "mutual"
            | "dpop"
            | "gnap"
            | "hawk"
            | "scram"
            | "scram-sha-1"
            | "scram-sha-256"
            | "vapid"
            | "concealed"
            | "privatetoken"
    )
}

fn consume_auth_param(input: &str, pos: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    if pos >= bytes.len() || !bytes[pos].is_ascii_alphabetic() {
        return None;
    }
    let mut k_end = pos + 1;
    while k_end < bytes.len()
        && (bytes[k_end].is_ascii_alphanumeric() || matches!(bytes[k_end], b'_' | b'-' | b'.'))
    {
        k_end += 1;
    }
    if k_end >= bytes.len() || bytes[k_end] != b'=' {
        return None;
    }
    let val_pos = k_end + 1;
    if let Some((q_start, q_delim)) = consume_json_quote(bytes, val_pos) {
        if let Some((_, after_q)) = scan_quoted_content(bytes, q_start, q_delim) {
            return Some(after_q);
        }
    }
    let mut v_end = val_pos;
    while v_end < bytes.len() {
        if bytes[v_end] == b';'
            && v_end + 1 < bytes.len()
            && (bytes[v_end + 1].is_ascii_alphanumeric()
                || matches!(bytes[v_end + 1], b'_' | b'-' | b'.'))
        {
            v_end += 1;
            continue;
        }
        if is_inline_val_stop(input, v_end) {
            break;
        }
        let c = input[v_end..].chars().next().unwrap_or('\0');
        v_end += c.len_utf8();
    }
    while v_end > val_pos && matches!(bytes[v_end - 1], b'.' | b'!' | b'?') {
        v_end -= 1;
    }
    if v_end > val_pos {
        Some(v_end)
    } else {
        None
    }
}

fn consume_auth_header_value(input: &str, v_start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    if v_start >= bytes.len() {
        return None;
    }
    let mut s_end = v_start;
    while s_end < bytes.len()
        && (bytes[s_end].is_ascii_alphanumeric() || matches!(bytes[s_end], b'_' | b'-'))
    {
        s_end += 1;
    }
    if s_end > v_start
        && is_auth_scheme(&input[v_start..s_end])
        && s_end < bytes.len()
        && matches!(bytes[s_end], b' ' | b'\t')
    {
        let mut after_ws = s_end;
        while after_ws < bytes.len() && matches!(bytes[after_ws], b' ' | b'\t') {
            after_ws += 1;
        }
        let mut auth_end = if let Some(param_end) = consume_auth_param(input, after_ws) {
            param_end
        } else {
            let mut c_end = after_ws;
            while !is_inline_val_stop(input, c_end) {
                let c = input[c_end..].chars().next().unwrap_or('\0');
                c_end += c.len_utf8();
            }
            while c_end > after_ws && matches!(bytes[c_end - 1], b'.' | b'!' | b'?') {
                c_end -= 1;
            }
            if c_end > after_ws {
                c_end
            } else {
                return Some(s_end);
            }
        };
        loop {
            let mut p = auth_end;
            let mut saw_sep = false;
            if p < bytes.len() && bytes[p] == b',' {
                saw_sep = true;
                p += 1;
            }
            while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                saw_sep = true;
                p += 1;
            }
            if !saw_sep {
                break;
            }
            if let Some(next_end) = consume_auth_param(input, p) {
                auth_end = next_end;
            } else {
                break;
            }
        }
        return Some(auth_end);
    }
    None
}

/// Redact `Bearer/Basic/Token <cred>` and inline `sensitive_key=value` / `sensitive_key: value`
/// (including `Authorization` scheme + credential/params and `pairing/connect/phone code: <value>`)
/// anywhere inside prose, headers, or JSON values.
fn redact_auth_and_inline_kv(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut prev_word = String::new();
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 1 < bytes.len()
            && matches!(bytes[i + 1], b'n' | b'r' | b't' | b'"' | b'\'')
        {
            out.push_str(&input[i..i + 2]);
            prev_word.clear();
            i += 2;
            continue;
        }
        let boundary = i == 0
            || (!bytes[i - 1].is_ascii_alphanumeric()
                && !matches!(bytes[i - 1], b'_' | b'-' | b'/' | b'.' | b'?' | b'&'));
        if boundary && bytes[i].is_ascii_alphabetic() {
            let start = i;
            let mut end = i + 1;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || matches!(bytes[end], b'_' | b'-')
                    || (bytes[end] == b'.'
                        && end + 1 < bytes.len()
                        && bytes[end + 1].is_ascii_alphanumeric()))
            {
                end += 1;
            }
            let ident = &input[start..end];
            let lower = ident.to_ascii_lowercase();

            // 1. `Bearer <cred>`, `Basic <cred>`, `Token <cred>`
            if matches!(lower.as_str(), "bearer" | "basic" | "token")
                && end < bytes.len()
                && matches!(bytes[end], b' ' | b'\t')
            {
                let mut v_start = end;
                while v_start < bytes.len() && matches!(bytes[v_start], b' ' | b'\t') {
                    v_start += 1;
                }
                let mut v_end = v_start;
                while !is_inline_val_stop(input, v_end) {
                    let c = input[v_end..].chars().next().unwrap_or('\0');
                    v_end += c.len_utf8();
                }
                let mut trimmed_end = v_end;
                while trimmed_end > v_start && matches!(bytes[trimmed_end - 1], b'.' | b'!' | b'?')
                {
                    trimmed_end -= 1;
                }
                let cred = &input[v_start..trimmed_end];
                if looks_like_auth_credential(&lower, cred) {
                    out.push_str(&input[start..v_start]);
                    out.push_str("<redacted>");
                    prev_word.clear();
                    i = trimmed_end;
                    continue;
                }
            }

            // 2. Unquoted `<sensitive_key>=<val>` or `<sensitive_key>: <val>`
            let code_label =
                lower == "code" && matches!(prev_word.as_str(), "pairing" | "connect" | "phone");
            if end < bytes.len()
                && matches!(bytes[end], b'=' | b':')
                && (is_sensitive_key_name(ident) || code_label)
            {
                let mut v_start = end + 1;
                while v_start < bytes.len() && matches!(bytes[v_start], b' ' | b'\t') {
                    v_start += 1;
                }
                if let Some((q_start, q_delim)) = consume_json_quote(bytes, v_start) {
                    if let Some((q_end, after_q)) = scan_quoted_content(bytes, q_start, q_delim) {
                        out.push_str(&input[start..q_start]);
                        if q_end > q_start {
                            out.push_str("<redacted>");
                        }
                        out.push_str(&input[q_end..after_q]);
                        prev_word.clear();
                        i = after_q;
                        continue;
                    }
                }
                if is_auth_header_key(ident) {
                    if let Some(auth_end) = consume_auth_header_value(input, v_start) {
                        out.push_str(&input[start..v_start]);
                        out.push_str("<redacted>");
                        prev_word.clear();
                        i = auth_end;
                        continue;
                    }
                }
                let mut v_end = v_start;
                while !is_inline_val_stop(input, v_end) {
                    let c = input[v_end..].chars().next().unwrap_or('\0');
                    v_end += c.len_utf8();
                }
                let mut trimmed_end = v_end;
                while trimmed_end > v_start && matches!(bytes[trimmed_end - 1], b'.' | b'!' | b'?')
                {
                    trimmed_end -= 1;
                }
                if trimmed_end > v_start {
                    out.push_str(&input[start..v_start]);
                    out.push_str("<redacted>");
                    prev_word.clear();
                    i = trimmed_end;
                    continue;
                }
            }

            out.push_str(ident);
            prev_word = lower;
            i = end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        if !ch.is_whitespace() {
            prev_word.clear();
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_atomic_span(span: &str, preceded_by_lt: bool, followed_by_gt: bool) -> String {
    if span.is_empty()
        || matches!(
            span,
            "<redacted>" | "redacted" | "<email>" | "email" | "<agent>" | "agent"
        )
    {
        return span.to_string();
    }
    let trim_end = |c: char| matches!(c, '.' | '!' | '?');
    let end = span
        .char_indices()
        .rev()
        .find(|(_, c)| !trim_end(*c))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    if end == 0 {
        return span.to_string();
    }
    let core = &span[..end];
    let suffix = &span[end..];

    if has_secret_prefix(core) || looks_like_long_secret(core) {
        return format!("<redacted>{suffix}");
    }
    if looks_like_email(core) {
        if preceded_by_lt && followed_by_gt && suffix.is_empty() {
            return "email".to_string();
        }
        return format!("<email>{suffix}");
    }
    if let Some(eq_or_colon) = core.find(['=', ':']) {
        let sep = core.as_bytes()[eq_or_colon] as char;
        let lhs = &core[..eq_or_colon];
        let rhs = &core[eq_or_colon + 1..];
        if !rhs.is_empty() && is_sensitive_key_name(lhs) {
            return format!("{lhs}{sep}<redacted>{suffix}");
        }
        let clean_lhs = scrub_atomic_span(lhs, preceded_by_lt, false);
        let clean_rhs = scrub_atomic_span(rhs, false, followed_by_gt && suffix.is_empty());
        return format!("{clean_lhs}{sep}{clean_rhs}{suffix}");
    }
    span.to_string()
}

fn is_subspan_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';'
        )
}

/// Scrub sub-spans inside compound tokens and compact JSON while preserving exact delimiters.
fn redact_emails_and_subtokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 1 < bytes.len()
            && matches!(bytes[i + 1], b'n' | b'r' | b't' | b'"' | b'\'' | b'\\')
        {
            out.push_str(&input[i..i + 2]);
            i += 2;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        if is_subspan_delimiter(ch) {
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        while i < bytes.len() {
            if bytes[i] == b'\\'
                && i + 1 < bytes.len()
                && matches!(bytes[i + 1], b'n' | b'r' | b't' | b'"' | b'\'' | b'\\')
            {
                break;
            }
            let c = input[i..].chars().next().unwrap_or('\0');
            if is_subspan_delimiter(c) {
                break;
            }
            i += c.len_utf8();
        }
        let span = &input[start..i];
        let preceded_by_lt = start > 0 && bytes[start - 1] == b'<';
        let followed_by_gt = i < bytes.len() && bytes[i] == b'>';
        out.push_str(&scrub_atomic_span(span, preceded_by_lt, followed_by_gt));
    }
    out
}

/// Redact PEM blocks, home paths, quoted JSON sensitive fields, BIP-39 recovery phrases,
/// URL credentials/query secrets, auth headers, tokens, long secrets, and emails.
pub(crate) fn scrub_text(raw: &str) -> String {
    let s = redact_pem_blocks(raw);
    let s = redact_home_paths(&s);
    let s = redact_quoted_json_pairs(&s);
    let s = redact_bip39_phrases(&s);
    let s = redact_urls_and_queries(&s);
    let s = redact_auth_and_inline_kv(&s);
    redact_emails_and_subtokens(&s)
}

fn scrub_json_value(v: &mut Value) {
    match v {
        Value::String(s) => *s = scrub_text(s),
        Value::Array(arr) => {
            for item in arr {
                scrub_json_value(item);
            }
        }
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                if is_sensitive_key_name(k) {
                    if let Value::String(s) = val {
                        if !s.is_empty() {
                            *s = "<redacted>".to_string();
                        }
                    } else if val.is_number() {
                        *val = Value::String("<redacted>".to_string());
                    } else {
                        scrub_json_value(val);
                    }
                } else {
                    scrub_json_value(val);
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn clean_str_field(v: Option<&Value>, max: usize) -> Option<Value> {
    let raw = v?.as_str()?;
    let clipped = clip_str(raw, max);
    Some(Value::String(clip_str(&scrub_text(&clipped), max)))
}

fn clean_u64_field(v: Option<&Value>) -> Option<Value> {
    let n = v.and_then(|x| {
        x.as_u64()
            .or_else(|| x.as_i64().filter(|i| *i >= 0).map(|i| i as u64))
    })?;
    Some(json!(n))
}

fn clean_bool_field(v: Option<&Value>) -> Option<Value> {
    Some(Value::Bool(v?.as_bool()?))
}

fn sanitize_bounded_facts(v: &Value, depth: usize) -> Value {
    match v {
        Value::Null => Value::Null,
        Value::Bool(b) => Value::Bool(*b),
        Value::Number(n) => Value::Number(n.clone()),
        Value::String(s) => Value::String(clip_str(&scrub_text(&clip_str(s, 180)), 180)),
        Value::Array(items) if depth > 0 => Value::Array(
            items
                .iter()
                .take(12)
                .map(|item| sanitize_bounded_facts(item, depth - 1))
                .collect(),
        ),
        Value::Object(map) if depth > 0 => {
            let mut out = Map::new();
            for (k, val) in map.iter().take(12) {
                if is_sensitive_key_name(k) {
                    continue;
                }
                let key = one_line(&scrub_text(k), 40);
                if !key.is_empty() {
                    out.insert(key, sanitize_bounded_facts(val, depth - 1));
                }
            }
            Value::Object(out)
        }
        Value::Array(_) | Value::Object(_) => Value::Null,
    }
}

fn sanitize_string_list(v: Option<&Value>, max_items: usize, max_chars: usize) -> Option<Value> {
    let arr = v?.as_array()?;
    let items: Vec<Value> = arr
        .iter()
        .filter_map(Value::as_str)
        .take(max_items)
        .map(|s| Value::String(one_line(&scrub_text(s), max_chars)))
        .filter(|v| !v.as_str().unwrap_or("").is_empty())
        .collect();
    Some(Value::Array(items))
}

fn sanitize_open_cards(v: Option<&Value>) -> Option<Value> {
    let arr = v?.as_array()?;
    let mut out = Vec::new();
    for item in arr.iter().take(30) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let mut entry = Map::new();
        if let Some(id) = clean_str_field(obj.get("id"), 40) {
            entry.insert("id".into(), id);
        } else {
            continue;
        }
        if let Some(state) = clean_str_field(obj.get("state"), 24) {
            entry.insert("state".into(), state);
        }
        if let Some(pid) = clean_str_field(obj.get("project_id"), 40) {
            entry.insert("project_id".into(), pid);
        }
        out.push(Value::Object(entry));
    }
    Some(Value::Array(out))
}

fn sanitize_view(v: &Value) -> Option<Value> {
    let obj = v.as_object()?;
    let mut out = Map::new();
    for (key, max) in [("kind", 24usize), ("tab", 16), ("state", 24)] {
        if let Some(val) = clean_str_field(obj.get(key), max) {
            out.insert(key.into(), val);
        }
    }
    for key in [
        "employee",
        "in_turn",
        "waiting",
        "has_failure",
        "menu_open",
        "file_reader_open",
    ] {
        if let Some(val) = clean_bool_field(obj.get(key)) {
            out.insert(key.into(), val);
        }
    }
    for key in ["held", "unread", "failure_times"] {
        if let Some(val) = clean_u64_field(obj.get(key)) {
            out.insert(key.into(), val);
        }
    }
    if let Some(pids) = sanitize_string_list(obj.get("project_ids"), 30, 40) {
        out.insert("project_ids".into(), pids);
    }
    if let Some(cids) = sanitize_string_list(obj.get("card_ids"), 30, 40) {
        out.insert("card_ids".into(), cids);
    }
    if let Some(cards) = sanitize_open_cards(obj.get("open_cards")) {
        out.insert("open_cards".into(), cards);
    }
    Some(Value::Object(out))
}

fn sanitize_company_counts(v: &Value) -> Option<Value> {
    let obj = v.as_object()?;
    let mut out = Map::new();
    for key in [
        "total_agents",
        "active_employees",
        "active_workers",
        "working",
        "in_turn",
        "waiting",
        "failing",
        "owner_unread",
    ] {
        if let Some(val) = clean_u64_field(obj.get(key)) {
            out.insert(key.into(), val);
        }
    }
    Some(Value::Object(out))
}

fn sanitize_trouble(v: &Value) -> Option<Value> {
    let obj = v.as_object()?;
    let mut out = Map::new();
    if let Some(vis) = clean_bool_field(obj.get("visible")) {
        out.insert("visible".into(), vis);
    }
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .map(|k| match k {
            "disconnected" => "disconnected",
            "agents_failing" => "agents_failing",
            _ => "none",
        })
        .unwrap_or("none");
    out.insert("kind".into(), Value::String(kind.into()));
    Some(Value::Object(out))
}

fn sanitize_watch(v: &Value) -> Option<Value> {
    let obj = v.as_object()?;
    let mut out = Map::new();
    if let Some(open_for) = clean_u64_field(obj.get("open_for")) {
        out.insert("open_for".into(), open_for);
    }
    if let Some(silent) = sanitize_string_list(obj.get("silent"), 25, 80) {
        out.insert("silent".into(), silent);
    }
    if let Some(faults_arr) = obj.get("faults").and_then(Value::as_array) {
        let mut faults = Vec::new();
        for f in faults_arr.iter().take(20) {
            let Some(f_obj) = f.as_object() else {
                continue;
            };
            let mut item = Map::new();
            for (k, max) in [("at", 40usize), ("view", 24), ("kind", 24), ("mark", 120)] {
                if let Some(val) = clean_str_field(f_obj.get(k), max) {
                    item.insert(k.into(), val);
                }
            }
            if let Some(facts) = f_obj.get("facts") {
                item.insert("facts".into(), sanitize_bounded_facts(facts, 2));
            }
            faults.push(Value::Object(item));
        }
        out.insert("faults".into(), Value::Array(faults));
    }
    if let Some(trail_arr) = obj.get("trail").and_then(Value::as_array) {
        let start = trail_arr.len().saturating_sub(40);
        let mut trail = Vec::new();
        for entry in &trail_arr[start..] {
            let Some(tuple) = entry.as_array() else {
                continue;
            };
            if tuple.len() < 2 {
                continue;
            }
            let ms = tuple[0].as_i64().unwrap_or(0);
            let what = tuple[1]
                .as_str()
                .map(|s| one_line(&scrub_text(s), 40))
                .unwrap_or_default();
            let facts = tuple
                .get(2)
                .map(|f| sanitize_bounded_facts(f, 2))
                .unwrap_or(Value::String(String::new()));
            trail.push(json!([ms, what, facts]));
        }
        out.insert("trail".into(), Value::Array(trail));
    }
    Some(Value::Object(out))
}

/// Strictly whitelist and bound the client's state snapshot.
fn sanitize_client_state(v: &Value) -> Result<Value, ()> {
    let obj = v.as_object().ok_or(())?;
    let mut out = Map::new();
    if let Some(at) = clean_str_field(obj.get("captured_at"), 40) {
        out.insert("captured_at".into(), at);
    }
    if let Some(view) = obj.get("view").and_then(sanitize_view) {
        out.insert("view".into(), view);
    }
    if let Some(counts) = obj.get("company_counts").and_then(sanitize_company_counts) {
        out.insert("company_counts".into(), counts);
    }
    if let Some(trouble) = obj.get("trouble").and_then(sanitize_trouble) {
        out.insert("trouble".into(), trouble);
    }
    if let Some(win) = clean_str_field(obj.get("window"), 32) {
        out.insert("window".into(), win);
    }
    if let Some(windowed) = clean_bool_field(obj.get("windowed")) {
        out.insert("windowed".into(), windowed);
    }
    if let Some(watch) = obj.get("watch").and_then(sanitize_watch) {
        out.insert("watch".into(), watch);
    }
    Ok(Value::Object(out))
}

fn readiness_status_token(raw_credit_status: Option<&str>) -> &'static str {
    match raw_credit_status.unwrap_or("") {
        "auth_ready" => "auth_ready",
        "has_credits" => "has_credits",
        "missing_binary" => "missing_binary",
        "auth_error" => "auth_error",
        "exhausted" => "exhausted",
        "rate_limited" => "rate_limited",
        "transient_errors" => "transient_errors",
        "disabled" => "disabled",
        _ => "unknown",
    }
}

fn classify_failure_code(why: &str) -> &'static str {
    let lower = why.to_ascii_lowercase();
    if [
        "not signed in",
        "sign-in",
        "sign in",
        "auth",
        "unauthorized",
        "forbidden",
        "401",
        "credential",
        "login",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        "auth"
    } else if [
        "quota",
        "rate limit",
        "rate_limit",
        "429",
        "exhausted",
        "credit",
        "balance",
        "billing",
        "too many requests",
        "cooldown",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        "quota_or_rate_limit"
    } else if ["timeout", "timed out", "took longer than", "deadline"]
        .iter()
        .any(|p| lower.contains(p))
    {
        "timeout"
    } else if ["tool", "mcp", "socket", "schema", "lastdb"]
        .iter()
        .any(|p| lower.contains(p))
    {
        "tool_failure"
    } else if [
        "provider",
        "missing_binary",
        "not installed",
        "could not start",
        "unavailable",
        "502",
        "503",
        "504",
        "connection",
        "overloaded",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        "provider_unavailable"
    } else {
        "other"
    }
}

async fn collect_server_state(rt: &Runtime) -> Value {
    let active_models_count = rt.router.models_view()["models"]
        .as_array()
        .map(|m| m.len())
        .unwrap_or(0);

    let providers = match rt.router.list_providers().await {
        Ok(list) => list
            .iter()
            .take(16)
            .map(|p| {
                let id = p["provider_id"]
                    .as_str()
                    .map(|s| one_line(&scrub_text(s), 32))
                    .unwrap_or_default();
                let rank = p["priority_rank"]
                    .as_str()
                    .and_then(|s| s.parse::<u32>().ok())
                    .or_else(|| p["priority_rank"].as_u64().map(|n| n as u32))
                    .unwrap_or(99);
                let enabled =
                    p["enabled"].as_str() != Some("false") && p["enabled"].as_bool() != Some(false);
                let readiness_status = readiness_status_token(p["credit_status"].as_str());
                let fallback_ready = p["fallback_ready"].as_bool().unwrap_or(false);
                json!({
                    "id": id,
                    "rank": rank,
                    "enabled": enabled,
                    "readiness_status": readiness_status,
                    "fallback_ready": fallback_ready,
                })
            })
            .collect::<Vec<_>>(),
        Err(_) => Vec::new(),
    };

    let active = rt.active().await;
    let waiting = rt.waiting().await;
    let held = rt.held().await;
    let failures_map = rt.failures().await;
    let failing_agents = failures_map.len();

    let (agents_summary, failures_list) = match company::list_agents(&rt.db).await {
        Ok(agents) => {
            let role_by_id: HashMap<&str, bool> = agents
                .iter()
                .map(|a| (a.id.as_str(), a.is_employee()))
                .collect();
            let mut failures: Vec<(u32, &'static str, &'static str)> = failures_map
                .iter()
                .map(|(id, f)| {
                    let role = if role_by_id.get(id.as_str()).copied().unwrap_or(false) {
                        "employee"
                    } else {
                        "worker"
                    };
                    (f.times, role, classify_failure_code(&f.why))
                })
                .collect();
            failures.sort_by(|a, b| b.0.cmp(&a.0));
            let failures_json: Vec<Value> = failures
                .into_iter()
                .take(25)
                .map(|(times, role, code)| json!({"role": role, "times": times, "code": code}))
                .collect();

            let total = agents.len();
            let employees = agents.iter().filter(|a| a.is_employee()).count();
            let workers = total.saturating_sub(employees);
            let working = agents
                .iter()
                .filter(|a| a.state == company::WORKING)
                .count();
            let resting = agents
                .iter()
                .filter(|a| a.state == company::RESTING)
                .count();
            let left = agents.iter().filter(|a| a.state == company::LEFT).count();
            (
                json!({
                    "total": total,
                    "employees": employees,
                    "workers": workers,
                    "working": working,
                    "resting": resting,
                    "left": left,
                    "in_turn": active.len(),
                    "waiting_for_slot": waiting.len(),
                    "held_mail_agents": held.len(),
                    "failing_agents": failing_agents,
                }),
                failures_json,
            )
        }
        Err(_) => {
            let failures_json: Vec<Value> = failures_map
                .values()
                .take(25)
                .map(|f| {
                    json!({
                        "role": "worker",
                        "times": f.times,
                        "code": classify_failure_code(&f.why),
                    })
                })
                .collect();
            (
                json!({
                    "total": 0,
                    "employees": 0,
                    "workers": 0,
                    "working": 0,
                    "resting": 0,
                    "left": 0,
                    "in_turn": active.len(),
                    "waiting_for_slot": waiting.len(),
                    "held_mail_agents": held.len(),
                    "failing_agents": failing_agents,
                }),
                failures_json,
            )
        }
    };

    let mut agents_obj = agents_summary;
    agents_obj["failures"] = Value::Array(failures_list);

    let (next, doing, waiting_cards, waiting_on_owner) = match board::all(&rt.db, 0).await {
        Ok(cards) => (
            cards.iter().filter(|c| c.state == board::NEXT).count(),
            cards.iter().filter(|c| c.state == board::DOING).count(),
            cards.iter().filter(|c| c.state == board::WAITING).count(),
            cards
                .iter()
                .filter(|c| c.state == board::WAITING && c.waiting_on == company::OWNER)
                .count(),
        ),
        Err(_) => (0, 0, 0, 0),
    };
    let (active_projects, projects_in_review) = match project::all(&rt.db).await {
        Ok(projects) => (
            projects
                .iter()
                .filter(|p| p.state == project::ACTIVE)
                .count(),
            projects
                .iter()
                .filter(|p| p.state == project::REVIEW)
                .count(),
        ),
        Err(_) => (0, 0),
    };

    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "providers": providers,
        "active_models_count": active_models_count,
        "agents": agents_obj,
        "boards": {
            "next": next,
            "doing": doing,
            "waiting": waiting_cards,
            "waiting_on_owner": waiting_on_owner,
            "active_projects": active_projects,
            "projects_in_review": projects_in_review,
        },
        "health": {
            "trouble": failing_agents > 0,
        },
    })
}

/// Whether LastCorp may file a report by itself. Reports are public, so only the owner's
/// `on` turns this on; a missing or unreadable file is off.
fn automatic() -> bool {
    crate::provider_host::data_dir(&[])
        .ok()
        .and_then(|data| std::fs::read_to_string(data.join(AUTOMATIC_FILE)).ok())
        .is_some_and(|text| text.trim() == "on")
}

/// `GET /api/settings/reports`
pub async fn settings() -> Response {
    reply(StatusCode::OK, json!({"automatic": automatic()}))
}

/// `POST /api/settings/reports` with `{"automatic": true|false}`
pub async fn save_settings(Json(body): Json<Value>) -> Response {
    let Some(on) = body["automatic"].as_bool() else {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "automatic must be true or false"}),
        );
    };
    let saved = crate::provider_host::data_dir(&[]).and_then(|data| {
        let fresh = data.join(format!("{AUTOMATIC_FILE}.new"));
        std::fs::write(&fresh, if on { "on\n" } else { "off\n" })
            .and_then(|()| std::fs::rename(&fresh, data.join(AUTOMATIC_FILE)))
            .map_err(|e| format!("cannot save the choice: {e}"))
    });
    match saved {
        Ok(()) => settings().await,
        Err(error) => reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": error})),
    }
}

/// Every name an agent goes by, longest first, so that a name inside another one goes last.
async fn agent_names(rt: &Runtime) -> Result<Vec<String>, ()> {
    let agents = company::list_agents(&rt.db).await.map_err(|_| ())?;
    let mut names: Vec<String> = agents
        .into_iter()
        .flat_map(|a| [a.id, a.name, a.short_name])
        .map(|name| name.trim().to_string())
        .filter(|name| name.chars().count() > 1)
        .collect();
    names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    names.dedup();
    Ok(names)
}

/// Replace each agent name that stands as whole words.
fn hide_names(text: &str, names: &[String]) -> String {
    let mut out = text.to_string();
    for name in names {
        let mut kept = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(at) = rest.find(name.as_str()) {
            let end = at + name.len();
            let before = rest[..at].chars().next_back().or(kept.chars().next_back());
            let whole = !before.is_some_and(char::is_alphanumeric)
                && !rest[end..]
                    .chars()
                    .next()
                    .is_some_and(char::is_alphanumeric);
            kept.push_str(&rest[..at]);
            kept.push_str(if whole { "<agent>" } else { name });
            rest = &rest[end..];
        }
        kept.push_str(rest);
        out = kept;
    }
    out
}

fn hide_names_in(v: &mut Value, names: &[String]) {
    match v {
        Value::String(s) => *s = hide_names(s, names),
        Value::Array(items) => items.iter_mut().for_each(|item| hide_names_in(item, names)),
        Value::Object(map) => map.values_mut().for_each(|item| hide_names_in(item, names)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn feedback_repository() -> Option<String> {
    match std::env::var("LASTCORP_FEEDBACK_REPO") {
        Ok(raw) if !raw.trim().is_empty() => github::repository(&json!({"repo": raw.trim()})).ok(),
        _ => Some(DEFAULT_FEEDBACK_REPO.to_string()),
    }
}

fn issue_title(kind: FeedbackKind, message: &str) -> String {
    let first_line = message.lines().next().unwrap_or("");
    let collapsed = first_line
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('@', "@\u{200b}");
    let count = collapsed.chars().count();
    let summary = if count > 72 {
        format!("{}…", collapsed.chars().take(71).collect::<String>())
    } else {
        collapsed
    };
    format!("[{}] {}", kind.tag(), summary)
}

pub async fn submit(State(rt): State<Arc<Runtime>>, headers: HeaderMap, body: Body) -> Response {
    if !same_origin(&headers) {
        return origin_forbidden();
    }
    if !has_json_content_type(&headers) {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error": "invalid"}),
        );
    }

    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        .is_some_and(|len| len > MAX_BODY_BYTES)
    {
        return reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"ok": false, "error": "big"}),
        );
    }

    let bytes = match to_bytes(body, MAX_BODY_BYTES + 1).await {
        Ok(b) if b.len() <= MAX_BODY_BYTES => b,
        _ => {
            return reply(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({"ok": false, "error": "big"}),
            )
        }
    };

    let parsed: Value = match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) if v.is_object() => v,
        _ => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({"ok": false, "error": "invalid"}),
            )
        }
    };

    let Some(kind) = parsed
        .get("kind")
        .and_then(Value::as_str)
        .and_then(FeedbackKind::parse)
    else {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error": "invalid"}),
        );
    };

    if kind == FeedbackKind::Watch && !automatic() {
        return reply(StatusCode::FORBIDDEN, json!({"ok": false, "error": "off"}));
    }

    let raw_message = clip_value(parsed.get("message"), MAX_MESSAGE_CHARS);
    if raw_message.chars().count() < 3 {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error": "invalid"}),
        );
    }
    let mut message = clip_str(&scrub_text(&raw_message), MAX_MESSAGE_CHARS);
    if message.chars().count() < 3 {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"ok": false, "error": "invalid"}),
        );
    }

    // Honeypot: a bot that fills in `website` gets a quiet 200 without filing anything.
    if let Some(w) = parsed.get("website") {
        if (!w.is_null() && !w.is_string()) || !clip_value(Some(w), 200).is_empty() {
            return reply(StatusCode::OK, json!({"ok": true}));
        }
    }

    // Validate optional client `state` when attached on bug or watch reports.
    let mut client_state = match (kind, parsed.get("state")) {
        (FeedbackKind::Bug | FeedbackKind::Watch, Some(v)) if !v.is_null() => {
            match sanitize_client_state(v) {
                Ok(clean) => Some(clean),
                Err(()) => {
                    return reply(
                        StatusCode::BAD_REQUEST,
                        json!({"ok": false, "error": "invalid"}),
                    )
                }
            }
        }
        _ => None,
    };

    let key = client_rate_key(&headers);
    if too_many(key) {
        return reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"ok": false, "error": "slow"}),
        );
    }

    let Some(repo) = feedback_repository() else {
        return reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok": false, "error": "unset"}),
        );
    };
    let Some(token) = github::feedback_token().await else {
        return reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"ok": false, "error": "unset"}),
        );
    };

    // What LastCorp writes itself never names an agent. The owner's own words stay as written.
    if kind == FeedbackKind::Watch || client_state.is_some() {
        let Ok(names) = agent_names(&rt).await else {
            return reply(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"ok": false, "error": "names"}),
            );
        };
        if kind == FeedbackKind::Watch {
            message = hide_names(&message, &names);
        }
        // Everything else in the state is a count or a fixed word.
        if let Some(watch) = client_state.as_mut().and_then(|s| s.get_mut("watch")) {
            hide_names_in(watch, &names);
        }
    }

    let where_obj = parsed.get("where").and_then(Value::as_object);
    let view_fact = where_obj
        .and_then(|w| w.get("view").or_else(|| w.get("page")))
        .and_then(Value::as_str)
        .map(|s| one_line(&scrub_text(s), 120))
        .unwrap_or_default();
    let window_fact = where_obj
        .and_then(|w| w.get("window"))
        .and_then(Value::as_str)
        .map(|s| one_line(&scrub_text(s), 40))
        .unwrap_or_default();
    let browser_fact = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| one_line(&scrub_text(s), 300))
        .unwrap_or_default();

    let facts = [
        ("View", view_fact),
        ("Window", window_fact),
        ("Version", env!("CARGO_PKG_VERSION").to_string()),
        ("Browser", browser_fact),
    ];

    // Respect user opt-out: on a Bug Report where the user removed the state snapshot
    // (`client_state` is None), attach neither client nor server runtime state.
    let attach_state =
        kind == FeedbackKind::Watch || (kind == FeedbackKind::Bug && client_state.is_some());

    let mut lines = vec![
        kind.intro().to_string(),
        String::new(),
        fenced(&message),
        String::new(),
    ];
    for (name, val) in facts {
        if !val.is_empty() {
            lines.push(format!("- {name}: `{}`", val.replace('`', "'")));
        }
    }

    if attach_state {
        let server_state = collect_server_state(&rt).await;
        let mut combined = match client_state {
            Some(client) => json!({
                "client": client,
                "server": server_state,
            }),
            None => json!({
                "server": server_state,
            }),
        };
        scrub_json_value(&mut combined);
        if let Ok(pretty) = serde_json::to_string_pretty(&combined) {
            lines.push(String::new());
            lines.push(format!(
                "<details><summary>Sanitized state snapshot</summary>\n\n{}\n</details>",
                fenced_block(&pretty, '~', "json")
            ));
        }
    }

    let title = issue_title(kind, &message);
    let issue_body = lines.join("\n");

    match github::create_issue(&token, &repo, &title, &issue_body, kind.label_sets()).await {
        Ok(_) => reply(StatusCode::OK, json!({"ok": true})),
        Err(err) => {
            eprintln!(
                "feedback: GitHub issue creation failed ({})",
                one_line(&scrub_text(&err.code), 60)
            );
            reply(
                StatusCode::BAD_GATEWAY,
                json!({"ok": false, "error": "upstream"}),
            )
        }
    }
}
