use std::time::{SystemTime, UNIX_EPOCH};

pub const INV_MAX_MS: u64 = 9_999_999_999_999;

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Howard Hinnant civil-from-days algorithm for exact UTC ISO-8601 / RFC 3339 formatting.
fn civil_from_days(z_days: i64) -> (i64, u32, u32) {
    let z = z_days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

pub fn format_rfc3339_secs(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hh, mm, ss
    )
}

/// UTC instant with milliseconds: `YYYY-MM-DDTHH:MM:SS.mmmZ` (fixed width, always three
/// fraction digits and a `Z`). The `sent_at` field of a CommMessage.
pub fn format_rfc3339_millis(epoch_ms: u64) -> String {
    let secs = format_rfc3339_secs(epoch_ms / 1000);
    format!("{}.{:03}Z", &secs[..19], epoch_ms % 1000)
}

pub fn now_rfc3339() -> String {
    format_rfc3339_secs(now_epoch_secs())
}

/// Inverse of `civil_from_days`: days since the Unix epoch for a given UTC calendar date.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parses the fixed `YYYY-MM-DDTHH:MM:SSZ` shape produced by `format_rfc3339_secs`.
pub fn parse_rfc3339_secs(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() != 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'Z'
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hh: u64 = s.get(11..13)?.parse().ok()?;
    let mm: u64 = s.get(14..16)?.parse().ok()?;
    let ss: u64 = s.get(17..19)?.parse().ok()?;
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    Some(days as u64 * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// Epoch milliseconds of the exact `YYYY-MM-DDTHH:MM:SS.mmmZ` shape that
/// `format_rfc3339_millis` writes. Any other text, or a date that does not exist, is `None`.
pub fn parse_rfc3339_millis(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() != 24 || b[19] != b'.' || b[23] != b'Z' {
        return None;
    }
    let secs = parse_rfc3339_secs(&format!("{}Z", s.get(..19)?))?;
    let ms: u64 = s.get(20..23)?.parse().ok()?;
    let epoch_ms = secs * 1000 + ms;
    (format_rfc3339_millis(epoch_ms) == s).then_some(epoch_ms)
}

/// Inverted millisecond key so ascending range reads return newest entries first.
pub fn inv_ts_range_key(epoch_ms: u64, suffix: &str) -> String {
    let inv = INV_MAX_MS.saturating_sub(epoch_ms);
    format!("{:015}#{}", inv, suffix)
}
