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
    if let Some(raw_origin) = headers.get(header::ORIGIN) {
        let Ok(origin) = raw_origin.to_str() else {
            return false;
        };
        let Some(origin_host) = parse_origin_host(origin) else {
            return false;
        };
        let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        if !origin_host.eq_ignore_ascii_case(host.trim()) {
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

fn client_rate_key(headers: &HeaderMap) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| clip_str(s, 80))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "loopback".to_string())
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
        )
}

/// Redact configured home directory and POSIX/Windows home prefixes by scanning `/` and `\` segments.
fn redact_home_paths(input: &str) -> String {
    let mut s = input.to_string();
    let home = config_env::home_dir();
    let trimmed_home = home.trim_end_matches(['/', '\\']);
    if trimmed_home.len() > 1 && trimmed_home != "." {
        s = replace_ascii_case_insensitive(&s, trimmed_home, "~");
    }

    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        // Windows drive prefix before `\users\<name>`
        if i + 3 < chars.len()
            && chars[i].is_ascii_alphabetic()
            && chars[i + 1] == ':'
            && (chars[i + 2] == '\\' || chars[i + 2] == '/')
        {
            if let Some(next_i) = consume_home_prefix(&chars, i + 2) {
                out.push('~');
                i = next_i;
                continue;
            }
        }
        if chars[i] == '/' || chars[i] == '\\' {
            let boundary_ok = i == 0
                || !chars[i - 1].is_ascii_alphanumeric()
                    && chars[i - 1] != '_'
                    && chars[i - 1] != '.';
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

/// If `chars[slash_idx..]` begins with `/<users|home>/<user_segment>`, returns the index
/// immediately after `<user_segment>` (leaving any trailing `/` intact so `/<root>/<name>/x` -> `~/x`).
fn consume_home_prefix(chars: &[char], slash_idx: usize) -> Option<usize> {
    let sep = chars[slash_idx];
    let start1 = slash_idx + 1;
    let mut end1 = start1;
    while end1 < chars.len() && chars[end1].is_ascii_alphabetic() {
        end1 += 1;
    }
    if end1 == start1 || end1 >= chars.len() || (chars[end1] != '/' && chars[end1] != '\\') {
        return None;
    }
    let seg1: String = chars[start1..end1].iter().collect();
    if !is_home_root_segment(&seg1) {
        return None;
    }
    let start2 = end1 + 1;
    let mut end2 = start2;
    while end2 < chars.len() && is_path_segment_char(chars[end2]) {
        end2 += 1;
    }
    if end2 == start2 {
        return None;
    }
    let _ = sep;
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
    if lower.starts_with("lastcorp-connect-") {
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
        "npm_",
    ];
    if prefixes.iter().any(|p| lower.starts_with(p)) && core.len() >= 10 {
        return true;
    }
    if (core.starts_with("AIza") || core.starts_with("AKIA") || core.starts_with("ASIA"))
        && core.len() >= 16
    {
        return true;
    }
    // JWT three-part base64url header prefix
    if core.starts_with("eyJ") && core.matches('.').count() >= 2 && core.len() >= 24 {
        return true;
    }
    false
}

fn looks_like_long_secret(core: &str) -> bool {
    if core.len() < 32 {
        return false;
    }
    if core.starts_with("http://") || core.starts_with("https://") {
        return false;
    }
    // 32+ pure hex chars (SHA hashes, hex API keys, bearer digests)
    if core.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    // High-entropy base64 / API key token: 32+ token chars mixing upper, lower, and digits/base64 symbols
    let valid_chars = core
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-'));
    if !valid_chars {
        return false;
    }
    let has_upper = core.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = core.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = core.chars().any(|c| c.is_ascii_digit());
    let has_b64_sym = core.chars().any(|c| matches!(c, '+' | '/' | '='));
    (has_upper && has_lower && has_digit) || (has_b64_sym && (has_upper || has_digit))
}

fn scrub_url_token(url: &str) -> String {
    let mut cleaned = url.to_string();
    // Redact `scheme://user:pass@host` credentials
    for scheme in ["https://", "http://"] {
        if let Some(rest) = cleaned.strip_prefix(scheme) {
            let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            if let Some(at_pos) = rest[..authority_end].find('@') {
                cleaned = format!("{scheme}<redacted>@{}", &rest[at_pos + 1..]);
                break;
            }
        }
    }
    // Redact content-addressed `/files/<64-hex>` hashes in URLs or paths
    if let Some(idx) = cleaned.find("/files/") {
        let after = &cleaned[idx + 7..];
        let hex_len = after.chars().take_while(|c| c.is_ascii_hexdigit()).count();
        if hex_len >= 32 {
            cleaned = format!("{}<redacted>{}", &cleaned[..idx + 7], &after[hex_len..]);
        }
    }
    // Redact sensitive query parameter values
    if let Some(q_idx) = cleaned.find('?') {
        let (base, query_and_frag) = cleaned.split_at(q_idx);
        let (query, frag) = match query_and_frag[1..].find('#') {
            Some(f) => (&query_and_frag[1..1 + f], &query_and_frag[1 + f..]),
            None => (&query_and_frag[1..], ""),
        };
        let parts: Vec<String> = query
            .split('&')
            .map(|pair| {
                if let Some((k, v)) = pair.split_once('=') {
                    let kl = k.to_ascii_lowercase();
                    if [
                        "token",
                        "access_token",
                        "key",
                        "api_key",
                        "apikey",
                        "secret",
                        "password",
                        "code",
                        "sig",
                        "signature",
                        "x-amz-signature",
                        "x-amz-credential",
                        "x-amz-security-token",
                    ]
                    .iter()
                    .any(|s| kl == *s || kl.ends_with(s))
                        || has_secret_prefix(v)
                        || looks_like_long_secret(v)
                    {
                        return format!("{k}=<redacted>");
                    }
                }
                pair.to_string()
            })
            .collect();
        cleaned = format!("{base}?{}{frag}", parts.join("&"));
    }
    cleaned
}

fn is_sensitive_key_name(key: &str) -> bool {
    let k = key
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .to_ascii_lowercase();
    matches!(
        k.as_str(),
        "token"
            | "gh_token"
            | "github_token"
            | "lastcorp_github_token"
            | "lastcorp_feedback_token"
            | "access_token"
            | "refresh_token"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "api_key"
            | "apikey"
            | "private_key"
            | "pairing_code"
            | "connect_code"
            | "recovery_phrase"
            | "mnemonic"
            | "seed"
    )
}

fn scrub_single_token(token: &str) -> String {
    let trim_start_char = |c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';'
        )
    };
    let trim_end_char = |c: char| trim_start_char(c) || matches!(c, '.' | ':' | '!' | '?');
    let start = token
        .char_indices()
        .find(|(_, c)| !trim_start_char(*c))
        .map(|(i, _)| i)
        .unwrap_or(token.len());
    let end = token[start..]
        .char_indices()
        .rev()
        .find(|(_, c)| !trim_end_char(*c))
        .map(|(i, c)| start + i + c.len_utf8())
        .unwrap_or(start);
    if start >= end {
        return token.to_string();
    }
    let prefix = &token[..start];
    let core = &token[start..end];
    let suffix = &token[end..];

    if core.starts_with("http://") || core.starts_with("https://") || core.starts_with("/files/") {
        return format!("{prefix}{}{suffix}", scrub_url_token(core));
    }

    // `key=value` or `key:value` inline assignments
    if let Some((k, v)) = core.split_once('=').or_else(|| core.split_once(':')) {
        if !v.is_empty()
            && (is_sensitive_key_name(k) || has_secret_prefix(v) || looks_like_long_secret(v))
        {
            let sep = if core.contains('=') && core.find('=') < core.find(':').or(Some(usize::MAX))
            {
                '='
            } else {
                ':'
            };
            return format!("{prefix}{k}{sep}<redacted>{suffix}");
        }
    }

    if has_secret_prefix(core) || looks_like_long_secret(core) {
        return format!("{prefix}<redacted>{suffix}");
    }
    if looks_like_email(core) {
        if prefix.ends_with('<') && suffix.starts_with('>') {
            return format!("{prefix}email{suffix}");
        }
        return format!("{prefix}<email>{suffix}");
    }
    token.to_string()
}

/// Words that can appear in a BIP-39 recovery phrase (standard BIP-39 English words are
/// strictly 3..=8 lowercase ASCII letters, without sentence punctuation, and exclude
/// non-BIP-39 English grammar/inflected words and LastCorp product terms below).
fn is_candidate_mnemonic_word(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ','));
    let word = trimmed
        .strip_prefix(|c: char| c.is_ascii_digit())
        .and_then(|rest| {
            rest.trim_start_matches(|c: char| c.is_ascii_digit())
                .strip_prefix(['.', ')'])
        })
        .unwrap_or(trimmed);
    if !(3..=8).contains(&word.len()) || !word.chars().all(|c| c.is_ascii_lowercase()) {
        return false;
    }
    !matches!(
        word,
        "the"
            | "and"
            | "for"
            | "are"
            | "but"
            | "not"
            | "was"
            | "has"
            | "had"
            | "his"
            | "her"
            | "him"
            | "she"
            | "its"
            | "our"
            | "out"
            | "who"
            | "how"
            | "did"
            | "does"
            | "from"
            | "with"
            | "were"
            | "been"
            | "got"
            | "let"
            | "too"
            | "said"
            | "went"
            | "came"
            | "made"
            | "took"
            | "gave"
            | "told"
            | "knew"
            | "felt"
            | "kept"
            | "sent"
            | "lastcorp"
            | "lastdb"
            | "charter"
            | "settings"
            | "feedback"
            | "snapshot"
            | "provider"
            | "inbox"
            | "boards"
            | "agents"
            | "github"
            | "claude"
            | "codex"
            | "grok"
            | "button"
            | "buttons"
            | "because"
            | "should"
            | "would"
            | "could"
            | "clicking"
            | "clicked"
            | "pressing"
            | "pressed"
            | "working"
            | "resting"
            | "loading"
            | "failing"
            | "waiting"
            | "opening"
            | "opened"
            | "closing"
            | "closed"
            | "sending"
            | "showing"
            | "stopped"
            | "started"
            | "messages"
            | "projects"
            | "workers"
    )
}

/// Redact Bearer/Authorization headers, `key: value` pairs, tokens, emails, home paths, and 12+ word recovery phrases.
pub(crate) fn scrub_text(raw: &str) -> String {
    let s = redact_pem_blocks(raw);
    let s = redact_home_paths(&s);

    // Tokenize preserving exact whitespace runs so formatting inside fenced blocks stays intact.
    let mut parts: Vec<(bool, String)> = Vec::new();
    let mut cur = String::new();
    let mut cur_ws: Option<bool> = None;
    for c in s.chars() {
        let ws = c.is_whitespace();
        if cur_ws == Some(ws) {
            cur.push(c);
        } else {
            if let Some(was_ws) = cur_ws {
                parts.push((was_ws, std::mem::take(&mut cur)));
            }
            cur.push(c);
            cur_ws = Some(ws);
        }
    }
    if let Some(was_ws) = cur_ws {
        parts.push((was_ws, cur));
    }

    // Collect indices of non-whitespace tokens for multi-token checks (Bearer, key: value, 12+ word mnemonic).
    let word_indices: Vec<usize> = parts
        .iter()
        .enumerate()
        .filter_map(|(idx, (ws, _))| (!*ws).then_some(idx))
        .collect();

    // 1. Redact 12+ consecutive mnemonic candidate words.
    let mut w = 0;
    while w < word_indices.len() {
        if is_candidate_mnemonic_word(&parts[word_indices[w]].1) {
            let mut end_w = w + 1;
            while end_w < word_indices.len()
                && is_candidate_mnemonic_word(&parts[word_indices[end_w]].1)
            {
                end_w += 1;
            }
            if end_w - w >= 12 {
                let first_part = word_indices[w];
                let last_part = word_indices[end_w - 1];
                parts[first_part].1 = "<redacted>".to_string();
                for p in parts.iter_mut().take(last_part + 1).skip(first_part + 1) {
                    p.1.clear();
                }
                w = end_w;
                continue;
            }
        }
        w += 1;
    }

    // 2. Redact `Bearer <secret>`, `<sensitive_key>: <secret>`, and `pairing/connect code: <secret>`.
    for idx in 0..word_indices.len().saturating_sub(1) {
        let first = parts[word_indices[idx]].1.clone();
        let lower = first
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase();
        let prev_lower = idx
            .checked_sub(1)
            .map(|p| {
                parts[word_indices[p]]
                    .1
                    .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        let code_label = (first.ends_with(':') || first.ends_with('='))
            && lower == "code"
            && matches!(prev_lower.as_str(), "pairing" | "connect" | "phone");
        let redact_next = (lower == "bearer" && !parts[word_indices[idx + 1]].1.is_empty())
            || ((first.ends_with(':') || first.ends_with('=')) && is_sensitive_key_name(&first))
            || code_label;
        if redact_next {
            parts[word_indices[idx + 1]].1 = "<redacted>".to_string();
        }
    }

    // 3. Scrub individual tokens (prefixes, long secrets, emails, URLs).
    for (ws, text) in &mut parts {
        if !*ws && !text.is_empty() {
            *text = scrub_single_token(text);
        }
    }

    parts.into_iter().map(|(_, t)| t).collect()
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
            for val in map.values_mut() {
                scrub_json_value(val);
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
    if too_many(&key) {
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
