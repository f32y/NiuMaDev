pub use nmd_base::now_ms;

use chrono::{DateTime, NaiveDateTime};
use serde_json::Value;

/// Parses an ISO-8601 / RFC-3339 timestamp string or numeric epoch value into epoch milliseconds.
pub fn parse_timestamp_ms(value: &Value) -> Option<u64> {
    if let Some(num) = value.as_u64() {
        return Some(normalize_epoch_ms(num));
    }
    if let Some(num) = value.as_i64()
        && num > 0
    {
        return Some(normalize_epoch_ms(num as u64));
    }
    if let Some(num) = value.as_f64()
        && num.is_finite()
        && num > 0.0
    {
        return Some(normalize_epoch_ms(num as u64));
    }

    let raw = value.as_str()?.trim();

    if raw.is_empty() {
        return None;
    }
    if let Ok(num) = raw.parse::<u64>() {
        return Some(normalize_epoch_ms(num));
    }

    parse_rfc3339_ms(raw)
}

fn normalize_epoch_ms(raw: u64) -> u64 {
    if raw < 10_000_000_000 {
        raw.saturating_mul(1_000)
    } else if raw > 10_000_000_000_000_000 {
        raw / 1_000_000
    } else if raw > 10_000_000_000_000 {
        raw / 1_000
    } else {
        raw
    }
}

/// Parses an RFC-3339 (or UTC naive ISO-8601) timestamp string into epoch milliseconds.
pub fn parse_rfc3339_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();

    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return u64::try_from(dt.timestamp_millis()).ok();
    }

    // Handle compact `+HHMM` / `-HHMM` offsets accepted by some external logs.
    if let Ok(dt) = DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return u64::try_from(dt.timestamp_millis()).ok();
    }

    // Treat timezone-less timestamps as UTC.
    let naive = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()?;

    u64::try_from(naive.and_utc().timestamp_millis()).ok()
}
