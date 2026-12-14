//! Wall-clock timestamp helpers shared across workspace crates.

use std::time::{SystemTime, UNIX_EPOCH};

/// Returns the current Unix epoch timestamp in milliseconds, saturating to `0` if the system
/// clock is set before the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}
