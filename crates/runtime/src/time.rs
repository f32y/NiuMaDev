use std::time::{SystemTime, UNIX_EPOCH};

/// Returns the current Unix epoch timestamp in milliseconds.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}
