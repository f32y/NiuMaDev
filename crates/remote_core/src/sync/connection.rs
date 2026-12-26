//! Pure reconnect backoff, preface-drop classification, LAN upgrade cadence, and relay URL ordering.

#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::protocol::RemoteRelayHint;
use crate::sync::ClientConnectionState;

pub const RECONNECT_BACKOFF_SECS: &[u64] = &[1, 2, 4, 8, 15, 30];
pub const OFFLINE_BACKOFF_SECS: &[u64] = &[15, 20, 30];
pub const PREFACE_DROP_REFUSED_THRESHOLD: u32 = 2;
pub const LAN_UPGRADE_INTERVAL_SECS: u64 = 120;
pub const HOST_READY_FALLBACK_DELAY_MS: u64 = 2_000;
pub const IDLE_HIDDEN_DETACH_MS: u64 = 5 * 60 * 1_000;

/// Returns the clamped delay in seconds from `table` for zero-based `attempt`.
pub fn backoff_delay_secs(table: &[u64], attempt: usize) -> u64 {
    if table.is_empty() {
        return 1;
    }

    table[attempt.min(table.len() - 1)]
}

/// Standard exponential reconnect backoff in milliseconds (`[1, 2, 4, 8, 15, 30]` seconds).
pub fn reconnect_backoff_ms(attempt: usize) -> u64 {
    backoff_delay_secs(RECONNECT_BACKOFF_SECS, attempt).saturating_mul(1_000)
}

/// Offline host backoff in milliseconds (`[15, 20, 30]` seconds).
pub fn offline_backoff_ms(attempt: usize) -> u64 {
    backoff_delay_secs(OFFLINE_BACKOFF_SECS, attempt).saturating_mul(1_000)
}

/// Returns deduplicated relay URLs from `relay`, moving `preferred_url` to index 0 when present.
pub fn ordered_relay_urls(relay: &RemoteRelayHint, preferred_url: Option<&str>) -> Vec<String> {
    let mut urls: Vec<String> = relay
        .all_urls()
        .into_iter()
        .map(ToString::to_string)
        .collect();

    if let Some(preferred) = preferred_url.map(str::trim).filter(|s| !s.is_empty())
        && let Some(pos) = urls.iter().position(|u| u == preferred)
        && pos > 0
    {
        let chosen = urls.remove(pos);
        urls.insert(0, chosen);
    }

    urls
}

/// Normalized dial failure fed into [`ConnectionRetryPolicy`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DialFailureKind {
    DeviceRevoked,
    VersionMismatch {
        #[serde(rename = "hostMajor")]
        host_major: u8,
    },
    ClosedAfterPreface,
    HostOffline,
    Unreachable {
        message: String,
    },
}

/// Output of [`ConnectionRetryPolicy::record_failure`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DialRetryDecision {
    pub next_state: Option<ClientConnectionState>,
    pub retry_after_ms: Option<u64>,
    pub consecutive_preface_drops: u32,
}

/// Pure retry counter and preface-drop escalation tracker shared by native and web clients.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectionRetryPolicy {
    attempt: usize,
    consecutive_preface_drops: u32,
}

impl ConnectionRetryPolicy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attempt(&self) -> usize {
        self.attempt
    }

    pub fn consecutive_preface_drops(&self) -> u32 {
        self.consecutive_preface_drops
    }

    /// Returns `Connecting` on the first attempt and `Reconnecting` on subsequent retries.
    pub fn dial_state(&self) -> ClientConnectionState {
        if self.attempt == 0 {
            ClientConnectionState::Connecting
        } else {
            ClientConnectionState::Reconnecting
        }
    }

    /// Resets attempt and preface-drop counters after a handshake succeeds.
    pub fn on_connected(&mut self) {
        self.attempt = 0;
        self.consecutive_preface_drops = 0;
    }

    /// Resets the backoff attempt counter on manual retry or network path changes.
    pub fn reset_attempt(&mut self) {
        self.attempt = 0;
    }

    /// Records a dial failure and returns the next connection state and optional retry delay.
    pub fn record_failure(&mut self, failure: DialFailureKind) -> DialRetryDecision {
        let (next_state, retry_after_ms) = match failure {
            DialFailureKind::DeviceRevoked => (Some(ClientConnectionState::Refused), None),
            DialFailureKind::VersionMismatch { host_major } => (
                Some(ClientConnectionState::VersionMismatch { host_major }),
                None,
            ),
            DialFailureKind::ClosedAfterPreface => {
                self.consecutive_preface_drops = self.consecutive_preface_drops.saturating_add(1);

                if self.consecutive_preface_drops >= PREFACE_DROP_REFUSED_THRESHOLD {
                    self.consecutive_preface_drops = 0;
                    (Some(ClientConnectionState::Refused), None)
                } else {
                    (None, Some(reconnect_backoff_ms(self.attempt)))
                }
            }
            DialFailureKind::HostOffline => {
                self.consecutive_preface_drops = 0;
                (
                    Some(ClientConnectionState::Offline),
                    Some(offline_backoff_ms(self.attempt)),
                )
            }
            DialFailureKind::Unreachable { message } => {
                self.consecutive_preface_drops = 0;
                (
                    Some(ClientConnectionState::Unreachable { message }),
                    Some(reconnect_backoff_ms(self.attempt)),
                )
            }
        };

        let consecutive_preface_drops = self.consecutive_preface_drops;

        self.attempt = retry_after_ms.map_or(0, |_| self.attempt.saturating_add(1));

        DialRetryDecision {
            next_state,
            retry_after_ms,
            consecutive_preface_drops,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_tables_clamp_at_maximum_delay() {
        let standard: Vec<u64> = (0..8).map(reconnect_backoff_ms).collect();
        assert_eq!(
            standard,
            vec![1_000, 2_000, 4_000, 8_000, 15_000, 30_000, 30_000, 30_000]
        );

        let offline: Vec<u64> = (0..5).map(offline_backoff_ms).collect();
        assert_eq!(offline, vec![15_000, 20_000, 30_000, 30_000, 30_000]);
        assert_eq!(LAN_UPGRADE_INTERVAL_SECS, 120);
    }

    #[test]
    fn two_consecutive_preface_drops_escalate_to_refused_and_stop_retrying() {
        let mut policy = ConnectionRetryPolicy::new();
        assert_eq!(policy.dial_state(), ClientConnectionState::Connecting);

        let first = policy.record_failure(DialFailureKind::ClosedAfterPreface);
        assert_eq!(first.next_state, None);
        assert_eq!(first.retry_after_ms, Some(1_000));
        assert_eq!(first.consecutive_preface_drops, 1);
        assert_eq!(policy.dial_state(), ClientConnectionState::Reconnecting);

        let second = policy.record_failure(DialFailureKind::ClosedAfterPreface);
        assert_eq!(second.next_state, Some(ClientConnectionState::Refused));
        assert_eq!(second.retry_after_ms, None);
        assert_eq!(second.consecutive_preface_drops, 0);
        assert_eq!(policy.attempt(), 0);
    }

    #[test]
    fn unrelated_failure_resets_preface_drop_streak() {
        let mut policy = ConnectionRetryPolicy::new();

        let _ = policy.record_failure(DialFailureKind::ClosedAfterPreface);
        assert_eq!(policy.consecutive_preface_drops(), 1);

        let offline = policy.record_failure(DialFailureKind::HostOffline);
        assert_eq!(offline.next_state, Some(ClientConnectionState::Offline));
        assert_eq!(offline.retry_after_ms, Some(20_000));
        assert_eq!(policy.consecutive_preface_drops(), 0);

        let drop_again = policy.record_failure(DialFailureKind::ClosedAfterPreface);
        assert_eq!(drop_again.next_state, None);
        assert_eq!(drop_again.consecutive_preface_drops, 1);

        policy.on_connected();
        assert_eq!(policy.attempt(), 0);
        assert_eq!(policy.consecutive_preface_drops(), 0);
    }

    #[test]
    fn ordered_relay_urls_deduplicates_and_promotes_preferred_winner() {
        let hint = RemoteRelayHint {
            url: " https://primary.example ".to_string(),
            access_key: "key".to_string(),
            fallback_urls: vec![
                "https://fallback.example".to_string(),
                "https://primary.example".to_string(),
                "".to_string(),
            ],
        };

        assert_eq!(
            ordered_relay_urls(&hint, None),
            vec!["https://primary.example", "https://fallback.example"]
        );
        assert_eq!(
            ordered_relay_urls(&hint, Some(" https://fallback.example ")),
            vec!["https://fallback.example", "https://primary.example"]
        );
        assert_eq!(
            ordered_relay_urls(&hint, Some("https://unknown.example")),
            vec!["https://primary.example", "https://fallback.example"]
        );
    }
}
