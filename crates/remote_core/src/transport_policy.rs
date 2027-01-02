//! Pure v3 remote transport policy: WebSocket close codes, timing constants,
//! dial error ranking, host endpoint merging, and monotonic `hello_ms` allocation.

use std::str::from_utf8;

use nmd_base::id::DeviceId;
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
pub const KEEPALIVE_IDLE_MS: u64 = 15_000;
pub const KEEPALIVE_PONG_TIMEOUT_MS: u64 = 5_000;
pub const WAKEUP_PING_TIMEOUT_MS: u64 = 2_000;
pub const EARLY_BINARY_BUFFER_CAP: usize = 16;
pub const RELAY_TO_LAN_UPGRADE_INTERVAL_MS: u64 = 120_000;
pub const MAX_WT_MESSAGE_BYTES: usize = 65_535 + 1024;

/// ALPN protocol for native VPS Relay Raw QUIC connections supporting 0-RTT early data and
/// single-connection multi-host stream multiplexing alongside browser WebTransport (`h3`).
pub const RELAY_QUIC_MUX_ALPN: &[u8] = b"nmd-relay-v4";

/// HTTP Upgrade header holding a base64url-encoded initial `WsMuxFrame::Open` on `/v4/client/mux`
/// so cold mux connects achieve the same 2-RTT latency as `/v4/client/{hostId}`.
pub const WS_MUX_OPEN_HEADER: &str = "x-nmd-mux-open";

/// QUIC stream lane inside a single `nmd-relay-v4` host session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayQuicStreamLane {
    #[default]
    Control,
    Bulk,
}

/// Per-stream open header sent as the first length-prefixed frame on a `nmd-relay-v4` QUIC stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayQuicOpenHeader {
    pub host_id: String,
    pub authorization: String,
    #[serde(default)]
    pub lane: RelayQuicStreamLane,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
}

const WS_MUX_TAG_OPEN: u8 = 0x01;
const WS_MUX_TAG_DATA: u8 = 0x02;
const WS_MUX_TAG_CLOSE: u8 = 0x03;

/// Multiplexed frame sent as a WebSocket binary message on VPS Relay `/v4/client/mux`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsMuxFrame {
    Open {
        channel_id: u32,
        host_id: String,
        init_packet: Vec<u8>,
    },
    Data {
        channel_id: u32,
        payload: Vec<u8>,
    },
    Close {
        channel_id: u32,
        code: u16,
        reason: String,
    },
}

impl WsMuxFrame {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Open {
                channel_id,
                host_id,
                init_packet,
            } => {
                let host_bytes = host_id.as_bytes();
                let host_len = u16::try_from(host_bytes.len()).unwrap_or(u16::MAX);
                let mut out = Vec::with_capacity(7 + usize::from(host_len) + init_packet.len());
                out.push(WS_MUX_TAG_OPEN);
                out.extend_from_slice(&channel_id.to_le_bytes());
                out.extend_from_slice(&host_len.to_le_bytes());
                out.extend_from_slice(&host_bytes[..usize::from(host_len)]);
                out.extend_from_slice(init_packet);

                out
            }
            Self::Data {
                channel_id,
                payload,
            } => {
                let mut out = Vec::with_capacity(5 + payload.len());
                out.push(WS_MUX_TAG_DATA);
                out.extend_from_slice(&channel_id.to_le_bytes());
                out.extend_from_slice(payload);
                out
            }
            Self::Close {
                channel_id,
                code,
                reason,
            } => {
                let reason_bytes = reason.as_bytes();
                let mut out = Vec::with_capacity(7 + reason_bytes.len());
                out.push(WS_MUX_TAG_CLOSE);
                out.extend_from_slice(&channel_id.to_le_bytes());
                out.extend_from_slice(&code.to_le_bytes());
                out.extend_from_slice(reason_bytes);

                out
            }
        }
    }

    pub fn decode(raw: &[u8]) -> Result<Self, &'static str> {
        if raw.len() < 5 {
            return Err("ws mux frame too short");
        }

        let tag = raw[0];
        let channel_id = u32::from_le_bytes([raw[1], raw[2], raw[3], raw[4]]);
        let body = &raw[5..];

        match tag {
            WS_MUX_TAG_OPEN => {
                if body.len() < 2 {
                    return Err("ws mux open frame missing host_id length");
                }

                let host_len = u16::from_le_bytes([body[0], body[1]]) as usize;

                if body.len() < 2 + host_len {
                    return Err("ws mux open frame truncated host_id");
                }

                let host_id = from_utf8(&body[2..2 + host_len])
                    .map_err(|_| "ws mux open frame invalid utf-8 host_id")?
                    .to_string();
                let init_packet = body[2 + host_len..].to_vec();

                Ok(Self::Open {
                    channel_id,
                    host_id,
                    init_packet,
                })
            }
            WS_MUX_TAG_DATA => Ok(Self::Data {
                channel_id,
                payload: body.to_vec(),
            }),
            WS_MUX_TAG_CLOSE => {
                if body.len() < 2 {
                    return Err("ws mux close frame missing code");
                }

                let code = u16::from_le_bytes([body[0], body[1]]);
                let reason = String::from_utf8_lossy(&body[2..]).into_owned();

                Ok(Self::Close {
                    channel_id,
                    code,
                    reason,
                })
            }
            _ => Err("unknown ws mux frame tag"),
        }
    }
}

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

/// Deterministic tie-break when two desktop computers dial each other simultaneously on a
/// `duplex.v1` link: the peer with the lexicographically smaller `DeviceId` keeps its outbound
/// connection while the larger peer yields and reuses the single inbound full-duplex channel.
pub fn duplex_tie_break_keeps_outbound(local_id: &DeviceId, remote_id: &DeviceId) -> bool {
    local_id.as_str() < remote_id.as_str()
}

/// Returns `true` when a non-zero multiplexed stream ID belongs to the connection initiator's
/// odd-numbered ID space (`1, 3, 5, ...`), reserving even IDs (`2, 4, 6, ...`) for the responder.
pub const fn duplex_stream_id_is_initiator(stream_id: u32) -> bool {
    stream_id > 0 && (stream_id & 1) == 1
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
            capabilities: Vec::new(),
            mutual_accepted: false,
            session_id: None,
            resumed: false,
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
    fn duplex_tie_break_is_antisymmetric_and_stream_ids_split_space() {
        let a = DeviceId::from("000000000000000a");
        let b = DeviceId::from("000000000000000b");

        assert!(duplex_tie_break_keeps_outbound(&a, &b));
        assert!(!duplex_tie_break_keeps_outbound(&b, &a));
        assert!(!duplex_tie_break_keeps_outbound(&a, &a));

        assert!(!duplex_stream_id_is_initiator(0));
        assert!(duplex_stream_id_is_initiator(1));
        assert!(!duplex_stream_id_is_initiator(2));
        assert!(duplex_stream_id_is_initiator(3));
    }
}
