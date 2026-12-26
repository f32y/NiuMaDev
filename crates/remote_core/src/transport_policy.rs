//! Pure v3 remote transport policy: WebSocket close codes, timing constants,
//! dial error ranking, host endpoint merging, and monotonic `hello_ms` allocation.

#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::protocol::{RemoteHostHello, RemoteRelayHint};
use crate::sync::connection::DialFailureKind;

pub const WS_CLOSE_NORMAL: u16 = 1000;
pub const WS_CLOSE_GOING_AWAY: u16 = 1001;
pub const WS_CLOSE_PROTOCOL_ERROR: u16 = 1002;
pub const WS_CLOSE_VERSION_MISMATCH: u16 = 4400;
pub const WS_CLOSE_PAIRING_FAILED: u16 = 4401;
pub const WS_CLOSE_DEVICE_REVOKED: u16 = 4403;
pub const WS_CLOSE_HOST_OFFLINE: u16 = 4404;
pub const WS_CLOSE_KEEPALIVE_TIMEOUT: u16 = 4408;
pub const WS_CLOSE_RELAY_QUOTA: u16 = 4429;

pub const LAN_HEAD_START_MS: u64 = 300;
pub const RELAY_TICKET_PREFETCH_MS: u64 = 150;
pub const RELAY_STAGGER_DELAY_MS: u64 = 250;
pub const LAN_DIAL_TIMEOUT_MS: u64 = 3_000;
pub const RELAY_DIAL_TIMEOUT_MS: u64 = 12_000;
pub const RELAY_OPEN_TIMEOUT_MS: u64 = 15_000;
pub const WEB_DIAL_TIMEOUT_MS: u64 = 10_000;
pub const HANDSHAKE_TIMEOUT_MS: u64 = 10_000;
pub const RPC_TIMEOUT_MS: u64 = 20_000;
pub const KEEPALIVE_IDLE_MS: u64 = 25_000;
pub const KEEPALIVE_PONG_TIMEOUT_MS: u64 = 5_000;
pub const WAKEUP_PING_TIMEOUT_MS: u64 = 2_000;
pub const EARLY_BINARY_BUFFER_CAP: usize = 16;
pub const RELAY_TO_LAN_UPGRADE_INTERVAL_MS: u64 = 120_000;
pub const MAX_WT_MESSAGE_BYTES: usize = 65_535 + 1024;

/// Classified meaning of a WebSocket or WebTransport close code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WsCloseKind {
    Normal,
    VersionMismatch,
    PairingFailed,
    DeviceRevoked,
    HostOffline,
    KeepaliveTimeout,
    RelayQuotaExceeded,
    Transport,
}

impl WsCloseKind {
    /// Returns `true` when this close category represents a non-retriable rejection.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::VersionMismatch | Self::PairingFailed | Self::DeviceRevoked
        )
    }

    /// Maps a close category to its corresponding dial error ranking kind.
    pub const fn to_dial_error_kind(self, after_preface: bool) -> DialErrorKind {
        match self {
            Self::VersionMismatch => DialErrorKind::VersionMismatch,
            Self::DeviceRevoked => DialErrorKind::DeviceRevoked,
            Self::PairingFailed => DialErrorKind::Auth,
            Self::HostOffline => DialErrorKind::HostOffline,
            Self::RelayQuotaExceeded => DialErrorKind::RelayQuotaExceeded,
            Self::KeepaliveTimeout => DialErrorKind::Timeout,
            Self::Normal | Self::Transport if after_preface => DialErrorKind::ClosedAfterPreface,
            Self::Normal | Self::Transport => DialErrorKind::Transport,
        }
    }
}

/// Classifies a WebSocket or WebTransport close code into its protocol category.
pub const fn classify_ws_close_code(code: u16) -> WsCloseKind {
    match code {
        WS_CLOSE_NORMAL | WS_CLOSE_GOING_AWAY => WsCloseKind::Normal,
        WS_CLOSE_VERSION_MISMATCH => WsCloseKind::VersionMismatch,
        WS_CLOSE_PAIRING_FAILED => WsCloseKind::PairingFailed,
        WS_CLOSE_DEVICE_REVOKED => WsCloseKind::DeviceRevoked,
        WS_CLOSE_HOST_OFFLINE => WsCloseKind::HostOffline,
        WS_CLOSE_KEEPALIVE_TIMEOUT => WsCloseKind::KeepaliveTimeout,
        WS_CLOSE_RELAY_QUOTA => WsCloseKind::RelayQuotaExceeded,
        _ => WsCloseKind::Transport,
    }
}

/// Returns `true` for close codes that should stop automatic reconnect retries.
pub const fn is_terminal_ws_close_code(code: u16) -> bool {
    classify_ws_close_code(code).is_terminal()
}

/// Converts a WebSocket close code into the normalized [`DialFailureKind`] used by retry policy.
pub fn classify_ws_close_to_retry_failure(
    code: u16,
    reason: &str,
    after_preface: bool,
) -> DialFailureKind {
    match classify_ws_close_code(code) {
        WsCloseKind::VersionMismatch => DialFailureKind::VersionMismatch { host_major: 0 },
        WsCloseKind::DeviceRevoked => DialFailureKind::DeviceRevoked,
        WsCloseKind::HostOffline => DialFailureKind::HostOffline,
        WsCloseKind::PairingFailed => DialFailureKind::Unreachable {
            message: if reason.trim().is_empty() {
                "pairing failed".to_string()
            } else {
                reason.trim().to_string()
            },
        },
        WsCloseKind::RelayQuotaExceeded => DialFailureKind::Unreachable {
            message: "relay quota exceeded".to_string(),
        },
        WsCloseKind::KeepaliveTimeout => DialFailureKind::Unreachable {
            message: "keepalive timeout".to_string(),
        },
        WsCloseKind::Normal | WsCloseKind::Transport if after_preface => {
            DialFailureKind::ClosedAfterPreface
        }
        WsCloseKind::Normal => DialFailureKind::Unreachable {
            message: format!("ws close {code}"),
        },
        WsCloseKind::Transport => {
            let trimmed = reason.trim();

            let message = if trimmed.is_empty() {
                format!("ws close {code}")
            } else {
                format!("ws close {code}: {trimmed}")
            };

            DialFailureKind::Unreachable { message }
        }
    }
}

/// Combined WebSocket close classification bundling protocol kind, terminal flag,
/// retry-policy failure, and dial error ranking kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WsCloseClassification {
    pub ws_close_kind: WsCloseKind,
    pub is_terminal: bool,
    pub retry_failure_kind: DialFailureKind,
    pub dial_error_kind: DialErrorKind,
}

/// Classifies a WebSocket close code into its protocol category, terminal flag,
/// retry failure kind, and dial error ranking kind.
pub fn classify_ws_close(code: u16, reason: &str, after_preface: bool) -> WsCloseClassification {
    let ws_close_kind = classify_ws_close_code(code);

    WsCloseClassification {
        ws_close_kind,
        is_terminal: ws_close_kind.is_terminal(),
        retry_failure_kind: classify_ws_close_to_retry_failure(code, reason, after_preface),
        dial_error_kind: ws_close_kind.to_dial_error_kind(after_preface),
    }
}

/// Serializable bundle of all v3 remote transport close codes, timeouts, and buffer caps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TransportConstants {
    pub ws_close_version_mismatch: u16,
    pub ws_close_pairing_failed: u16,
    pub ws_close_device_revoked: u16,
    pub ws_close_host_offline: u16,
    pub ws_close_keepalive_timeout: u16,
    pub ws_close_relay_quota: u16,
    pub lan_head_start_ms: u64,
    pub relay_ticket_prefetch_ms: u64,
    pub relay_stagger_delay_ms: u64,
    pub lan_dial_timeout_ms: u64,
    pub relay_dial_timeout_ms: u64,
    pub relay_open_timeout_ms: u64,
    pub web_dial_timeout_ms: u64,
    pub handshake_timeout_ms: u64,
    pub rpc_timeout_ms: u64,
    pub keepalive_idle_ms: u64,
    pub keepalive_pong_timeout_ms: u64,
    pub wakeup_ping_timeout_ms: u64,
    pub early_binary_buffer_cap: u32,
    pub relay_to_lan_upgrade_interval_ms: u64,
    pub max_wt_message_bytes: u32,
}

impl TransportConstants {
    pub const DEFAULT: Self = Self {
        ws_close_version_mismatch: WS_CLOSE_VERSION_MISMATCH,
        ws_close_pairing_failed: WS_CLOSE_PAIRING_FAILED,
        ws_close_device_revoked: WS_CLOSE_DEVICE_REVOKED,
        ws_close_host_offline: WS_CLOSE_HOST_OFFLINE,
        ws_close_keepalive_timeout: WS_CLOSE_KEEPALIVE_TIMEOUT,
        ws_close_relay_quota: WS_CLOSE_RELAY_QUOTA,
        lan_head_start_ms: LAN_HEAD_START_MS,
        relay_ticket_prefetch_ms: RELAY_TICKET_PREFETCH_MS,
        relay_stagger_delay_ms: RELAY_STAGGER_DELAY_MS,
        lan_dial_timeout_ms: LAN_DIAL_TIMEOUT_MS,
        relay_dial_timeout_ms: RELAY_DIAL_TIMEOUT_MS,
        relay_open_timeout_ms: RELAY_OPEN_TIMEOUT_MS,
        web_dial_timeout_ms: WEB_DIAL_TIMEOUT_MS,
        handshake_timeout_ms: HANDSHAKE_TIMEOUT_MS,
        rpc_timeout_ms: RPC_TIMEOUT_MS,
        keepalive_idle_ms: KEEPALIVE_IDLE_MS,
        keepalive_pong_timeout_ms: KEEPALIVE_PONG_TIMEOUT_MS,
        wakeup_ping_timeout_ms: WAKEUP_PING_TIMEOUT_MS,
        early_binary_buffer_cap: EARLY_BINARY_BUFFER_CAP as u32,
        relay_to_lan_upgrade_interval_ms: RELAY_TO_LAN_UPGRADE_INTERVAL_MS,
        max_wt_message_bytes: MAX_WT_MESSAGE_BYTES as u32,
    };
}

impl Default for TransportConstants {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Dial failure category used to choose the most specific error across concurrent dial races.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DialErrorKind {
    VersionMismatch,
    DeviceRevoked,
    Auth,
    ClosedAfterPreface,
    HostOffline,
    RelayQuotaExceeded,
    Config,
    Timeout,
    LnaBlocked,
    MixedContent,
    Transport,
}

impl DialErrorKind {
    /// Converts a retry-policy [`DialFailureKind`] into a dial priority kind.
    pub fn from_retry_failure(failure: &DialFailureKind) -> Self {
        match failure {
            DialFailureKind::VersionMismatch { .. } => Self::VersionMismatch,
            DialFailureKind::DeviceRevoked => Self::DeviceRevoked,
            DialFailureKind::ClosedAfterPreface => Self::ClosedAfterPreface,
            DialFailureKind::HostOffline => Self::HostOffline,
            DialFailureKind::Unreachable { .. } => Self::Transport,
        }
    }
}

/// Returns the reporting priority for a dial error category (higher values take precedence).
pub const fn dial_error_priority(kind: DialErrorKind) -> u8 {
    match kind {
        DialErrorKind::VersionMismatch => 10,
        DialErrorKind::DeviceRevoked => 9,
        DialErrorKind::Auth => 8,
        DialErrorKind::ClosedAfterPreface => 7,
        DialErrorKind::HostOffline => 6,
        DialErrorKind::RelayQuotaExceeded => 5,
        DialErrorKind::Config => 4,
        DialErrorKind::Timeout => 3,
        DialErrorKind::LnaBlocked | DialErrorKind::MixedContent => 2,
        DialErrorKind::Transport => 1,
    }
}

/// Selects the higher-priority dial failure category, preserving `a` on equal priority.
pub const fn pick_higher_priority_failure(a: DialErrorKind, b: DialErrorKind) -> DialErrorKind {
    if dial_error_priority(a) >= dial_error_priority(b) {
        a
    } else {
        b
    }
}

/// Persisted endpoint fields for a paired host refreshed from `RemoteHostHello`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PairedHostEndpoints {
    #[serde(default)]
    pub lan_addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wt_cert_hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wss_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<RemoteRelayHint>,
}

/// Merges endpoints reported in `hello` into `existing` without wiping last-known endpoints
/// when a host temporarily reports no LAN, custom WSS, or relay routes.
pub fn merge_host_hello_endpoints(
    existing: &PairedHostEndpoints,
    hello: &RemoteHostHello,
) -> PairedHostEndpoints {
    let has_endpoints =
        !hello.lan_addresses.is_empty() || !hello.lan_wss_urls.is_empty() || hello.relay.is_some();

    PairedHostEndpoints {
        lan_addresses: if has_endpoints {
            hello.lan_addresses.clone()
        } else {
            existing.lan_addresses.clone()
        },
        lan_wt_cert_hashes: if !hello.lan_wt_cert_hashes.is_empty() {
            hello.lan_wt_cert_hashes.clone()
        } else {
            existing.lan_wt_cert_hashes.clone()
        },
        lan_wss_urls: if !hello.lan_wss_urls.is_empty() {
            hello.lan_wss_urls.clone()
        } else {
            existing.lan_wss_urls.clone()
        },
        relay: if has_endpoints {
            hello.relay.clone()
        } else {
            existing.relay.clone()
        },
    }
}

/// Allocates a strictly increasing `hello_ms` value relative to `last_sent_hello_ms`,
/// floored at `1` so backward clock skew cannot fail host anti-replay validation.
pub const fn allocate_monotonic_hello_ms(last_sent_hello_ms: u64, now_ms: u64) -> u64 {
    let min_next = last_sent_hello_ms.saturating_add(1);

    if now_ms >= min_next { now_ms } else { min_next }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::DeviceId;

    use super::*;
    use crate::protocol::{REMOTE_PROTOCOL_MAJOR, RemoteDevicePlatform};

    fn sample_host_hello(
        lan_addresses: Vec<String>,
        lan_wt_cert_hashes: Vec<String>,
        lan_wss_urls: Vec<String>,
        relay: Option<RemoteRelayHint>,
    ) -> RemoteHostHello {
        RemoteHostHello {
            host_id: DeviceId::from("0123456789abcdef"),
            host_name: "Desktop".to_string(),
            platform: RemoteDevicePlatform::Macos,
            app_version: "3.0.0".to_string(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses,
            lan_wt_cert_hashes,
            lan_wss_urls,
            relay,
        }
    }

    fn sample_relay(url: &str) -> RemoteRelayHint {
        RemoteRelayHint {
            url: url.to_string(),
            access_key: "secret".to_string(),
            fallback_urls: vec!["https://fallback.example".to_string()],
        }
    }

    #[test]
    fn classifies_all_ws_close_codes_and_terminal_status() {
        assert_eq!(classify_ws_close_code(1000), WsCloseKind::Normal);
        assert_eq!(classify_ws_close_code(1001), WsCloseKind::Normal);
        assert_eq!(
            classify_ws_close_code(WS_CLOSE_VERSION_MISMATCH),
            WsCloseKind::VersionMismatch
        );
        assert_eq!(
            classify_ws_close_code(WS_CLOSE_PAIRING_FAILED),
            WsCloseKind::PairingFailed
        );
        assert_eq!(
            classify_ws_close_code(WS_CLOSE_DEVICE_REVOKED),
            WsCloseKind::DeviceRevoked
        );
        assert_eq!(
            classify_ws_close_code(WS_CLOSE_HOST_OFFLINE),
            WsCloseKind::HostOffline
        );
        assert_eq!(
            classify_ws_close_code(WS_CLOSE_KEEPALIVE_TIMEOUT),
            WsCloseKind::KeepaliveTimeout
        );
        assert_eq!(
            classify_ws_close_code(WS_CLOSE_RELAY_QUOTA),
            WsCloseKind::RelayQuotaExceeded
        );
        assert_eq!(classify_ws_close_code(1006), WsCloseKind::Transport);

        assert!(is_terminal_ws_close_code(WS_CLOSE_VERSION_MISMATCH));
        assert!(is_terminal_ws_close_code(WS_CLOSE_PAIRING_FAILED));
        assert!(is_terminal_ws_close_code(WS_CLOSE_DEVICE_REVOKED));
        assert!(!is_terminal_ws_close_code(WS_CLOSE_HOST_OFFLINE));
        assert!(!is_terminal_ws_close_code(WS_CLOSE_KEEPALIVE_TIMEOUT));
        assert!(!is_terminal_ws_close_code(WS_CLOSE_RELAY_QUOTA));
        assert!(!is_terminal_ws_close_code(1000));
        assert!(!is_terminal_ws_close_code(1006));
    }

    #[test]
    fn maps_ws_close_codes_to_retry_failures_and_dial_error_kinds() {
        assert_eq!(
            classify_ws_close_to_retry_failure(WS_CLOSE_DEVICE_REVOKED, "revoked", false),
            DialFailureKind::DeviceRevoked
        );
        assert_eq!(
            classify_ws_close_to_retry_failure(WS_CLOSE_HOST_OFFLINE, "", false),
            DialFailureKind::HostOffline
        );
        assert_eq!(
            classify_ws_close_to_retry_failure(WS_CLOSE_VERSION_MISMATCH, "", false),
            DialFailureKind::VersionMismatch { host_major: 0 }
        );
        assert_eq!(
            classify_ws_close_to_retry_failure(1006, "", true),
            DialFailureKind::ClosedAfterPreface
        );
        assert_eq!(
            classify_ws_close_to_retry_failure(1006, "reset", false),
            DialFailureKind::Unreachable {
                message: "ws close 1006: reset".to_string(),
            }
        );

        assert_eq!(
            WsCloseKind::PairingFailed.to_dial_error_kind(false),
            DialErrorKind::Auth
        );
        assert_eq!(
            WsCloseKind::Transport.to_dial_error_kind(true),
            DialErrorKind::ClosedAfterPreface
        );
        assert_eq!(
            WsCloseKind::Transport.to_dial_error_kind(false),
            DialErrorKind::Transport
        );

        let revoked = classify_ws_close(WS_CLOSE_DEVICE_REVOKED, "", false);
        assert_eq!(revoked.ws_close_kind, WsCloseKind::DeviceRevoked);
        assert!(revoked.is_terminal);
        assert_eq!(revoked.retry_failure_kind, DialFailureKind::DeviceRevoked);
        assert_eq!(revoked.dial_error_kind, DialErrorKind::DeviceRevoked);

        let dropped = classify_ws_close(1006, "", true);
        assert_eq!(dropped.ws_close_kind, WsCloseKind::Transport);
        assert!(!dropped.is_terminal);
        assert_eq!(
            dropped.retry_failure_kind,
            DialFailureKind::ClosedAfterPreface
        );
        assert_eq!(dropped.dial_error_kind, DialErrorKind::ClosedAfterPreface);
    }

    #[test]
    fn transport_constants_default_matches_module_constants_and_serializes_camel_case() {
        let constants = TransportConstants::default();

        assert_eq!(constants.ws_close_version_mismatch, 4400);
        assert_eq!(constants.ws_close_pairing_failed, 4401);
        assert_eq!(constants.ws_close_device_revoked, 4403);
        assert_eq!(constants.ws_close_host_offline, 4404);
        assert_eq!(constants.ws_close_keepalive_timeout, 4408);
        assert_eq!(constants.ws_close_relay_quota, 4429);
        assert_eq!(constants.lan_dial_timeout_ms, LAN_DIAL_TIMEOUT_MS);
        assert_eq!(constants.relay_dial_timeout_ms, RELAY_DIAL_TIMEOUT_MS);
        assert_eq!(constants.rpc_timeout_ms, RPC_TIMEOUT_MS);
        assert_eq!(constants.keepalive_idle_ms, KEEPALIVE_IDLE_MS);
        assert_eq!(
            constants.keepalive_pong_timeout_ms,
            KEEPALIVE_PONG_TIMEOUT_MS
        );
        assert_eq!(
            constants.early_binary_buffer_cap,
            EARLY_BINARY_BUFFER_CAP as u32
        );
        assert_eq!(
            constants.relay_to_lan_upgrade_interval_ms,
            RELAY_TO_LAN_UPGRADE_INTERVAL_MS
        );

        let value = serde_json::to_value(constants).unwrap();
        assert_eq!(value["wsCloseVersionMismatch"], 4400);
        assert_eq!(value["earlyBinaryBufferCap"], 16);
        assert_eq!(value["relayToLanUpgradeIntervalMs"], 120_000);
    }

    #[test]
    fn dial_error_priority_orders_all_categories_strictly() {
        let ordered = [
            DialErrorKind::VersionMismatch,
            DialErrorKind::DeviceRevoked,
            DialErrorKind::Auth,
            DialErrorKind::ClosedAfterPreface,
            DialErrorKind::HostOffline,
            DialErrorKind::RelayQuotaExceeded,
            DialErrorKind::Config,
            DialErrorKind::Timeout,
            DialErrorKind::LnaBlocked,
            DialErrorKind::Transport,
        ];

        for pair in ordered.windows(2) {
            assert!(
                dial_error_priority(pair[0]) > dial_error_priority(pair[1]),
                "{:?} should outrank {:?}",
                pair[0],
                pair[1]
            );
            assert_eq!(pick_higher_priority_failure(pair[0], pair[1]), pair[0]);
            assert_eq!(pick_higher_priority_failure(pair[1], pair[0]), pair[0]);
        }

        assert_eq!(
            dial_error_priority(DialErrorKind::LnaBlocked),
            dial_error_priority(DialErrorKind::MixedContent)
        );
        assert_eq!(
            pick_higher_priority_failure(DialErrorKind::LnaBlocked, DialErrorKind::MixedContent),
            DialErrorKind::LnaBlocked
        );
    }

    #[test]
    fn merge_host_hello_endpoints_preserves_existing_when_hello_reports_nothing() {
        let existing = PairedHostEndpoints {
            lan_addresses: vec!["192.168.1.10:47470".to_string()],
            lan_wt_cert_hashes: vec!["hash-old".to_string()],
            lan_wss_urls: vec!["wss://old.example/v3".to_string()],
            relay: Some(sample_relay("https://relay-old.example")),
        };

        let empty_hello = sample_host_hello(Vec::new(), Vec::new(), Vec::new(), None);
        assert_eq!(
            merge_host_hello_endpoints(&existing, &empty_hello),
            existing
        );
    }

    #[test]
    fn merge_host_hello_endpoints_updates_reported_routes_and_keeps_omitted_hashes_and_wss() {
        let existing = PairedHostEndpoints {
            lan_addresses: vec!["192.168.1.10:47470".to_string()],
            lan_wt_cert_hashes: vec!["hash-old".to_string()],
            lan_wss_urls: vec!["wss://old.example/v3".to_string()],
            relay: Some(sample_relay("https://relay-old.example")),
        };

        let updated_hello = sample_host_hello(
            vec!["10.0.0.5:47470".to_string()],
            Vec::new(),
            Vec::new(),
            Some(sample_relay("https://relay-new.example")),
        );
        let merged = merge_host_hello_endpoints(&existing, &updated_hello);

        assert_eq!(merged.lan_addresses, vec!["10.0.0.5:47470"]);
        assert_eq!(merged.lan_wt_cert_hashes, vec!["hash-old"]);
        assert_eq!(merged.lan_wss_urls, vec!["wss://old.example/v3"]);
        assert_eq!(
            merged.relay,
            Some(sample_relay("https://relay-new.example"))
        );

        let full_hello = sample_host_hello(
            Vec::new(),
            vec!["hash-new".to_string()],
            vec!["wss://new.example/v3".to_string()],
            None,
        );
        let merged_full = merge_host_hello_endpoints(&existing, &full_hello);
        assert!(merged_full.lan_addresses.is_empty());
        assert_eq!(merged_full.lan_wt_cert_hashes, vec!["hash-new"]);
        assert_eq!(merged_full.lan_wss_urls, vec!["wss://new.example/v3"]);
        assert_eq!(merged_full.relay, None);
    }

    #[test]
    fn allocate_monotonic_hello_ms_never_regresses_or_returns_zero() {
        assert_eq!(allocate_monotonic_hello_ms(0, 0), 1);
        assert_eq!(allocate_monotonic_hello_ms(0, 500), 500);
        assert_eq!(allocate_monotonic_hello_ms(500, 500), 501);
        assert_eq!(allocate_monotonic_hello_ms(500, 100), 501);
        assert_eq!(allocate_monotonic_hello_ms(500, 800), 800);
        assert_eq!(allocate_monotonic_hello_ms(u64::MAX, 10), u64::MAX);
    }
}
