//! Pure v4 remote protocol primitives shared across the desktop host, mobile, and web cores.

pub use crate::base32::{decode_crockford, encode_crockford_lower, format_grouped_device_id};
pub use crate::error::RemoteCoreError;
pub use crate::frame::{
    COMPRESS_MIN_BYTES, DEFAULT_STREAM_WINDOW_BYTES, FLAG_COMPRESSED, FLAG_MORE, FRAME_HEADER_LEN,
    FrameReassembler, FrameType, LengthPrefixedFrameReader, MAX_BINARY_TRANSFER_BYTES,
    MAX_FRAGMENTS_PER_MESSAGE, MAX_FRAME_PAYLOAD, MAX_MESSAGE_BYTES, MAX_PENDING_STREAMS,
    MAX_TOTAL_PENDING_BYTES, RELAY_STREAM_WINDOW_BYTES, RELAY_STREAM_WINDOW_REFILL_THRESHOLD,
    RawFrame, ReassembledFrame, STREAM_CLOSE_CANCELLED, STREAM_CLOSE_ERROR,
    STREAM_CLOSE_MAX_REASON_BYTES, STREAM_CLOSE_OK, STREAM_WINDOW_REFILL_THRESHOLD,
    STREAM_WINDOW_UPDATE_LEN, StreamClosePayload, StreamFlowController, decode_frame,
    decode_stream_window_update, decompress_payload_bounded, encode_frames,
    encode_frames_with_flags, encode_stream_window_update, maybe_compress_payload,
};
pub use crate::grouper::{
    BackgroundTaskGroupRow, DiffLine, DiffLineType, FileDiffSummary, GroupedRow, SubagentGroupRow,
    TurnDiffRollup, WorkGroupRow, WorkStep, compute_diff_lines, format_unified_patch,
    group_transcript, group_transcript_with_focus,
};
pub use crate::identity::{
    DeviceKey, decode_public_key_b64, derive_device_id, encode_public_key_b64,
};
pub use crate::noise::{
    MAX_NOISE_MESSAGE, MAX_NOISE_PLAINTEXT, NOISE_PATTERN_IK, NOISE_PATTERN_IKPSK1, NoiseHandshake,
    NoiseTransport, TRANSPORT_LANE_BULK, TRANSPORT_LANE_CONTROL, TransportLane,
    derive_pairing_sas_code,
};
pub use crate::pairing::{PAIRING_PSK_LEN, PairingUri};
pub use crate::preface::{
    PREFACE_LEN, PREFACE_MAGIC, Preface, PrefaceType, build_noise_prologue, decode_init_packet,
    encode_init_packet, negotiate_preface,
};
pub use crate::push::{
    MAX_SEALED_PUSH_B64_LEN, build_bounded_push_payload, derive_collapse_id, open_push_payload,
    seal_push_payload,
};
pub use crate::push_coordinator::{
    HostPushRegistrationState, PUSH_MAX_AUTO_RETRIES, PUSH_RETRY_BASE_DELAY_MS,
    PUSH_RETRY_MAX_DELAY_MS, PushRegistrationCoordinator, PushRegistrationPlan,
    PushRegistrationPlanInput, candidate_push_relay_urls, compute_push_registration_fingerprint,
    plan_push_registration, push_retry_delay_ms,
};
pub use crate::render_payload::{
    ChatRenderPayload, DerivedChatSlots, DiffPayloadError, DiffResultPayload,
    SubagentRenderPayload, active_turn_for_replica, compute_diff_payload_json, group_replica_rows,
    normalize_view_slots, render_chat_payload_json, render_subagent_payload_json,
};
pub use crate::replica::{
    ChatViewReplica, DeltaApplyOutcome, PagePrependRequest, PrependOutcome, PrependRejectReason,
    TranscriptStreamKey,
};
pub use crate::session_codec::{
    ClientHandshakeMachine, DecodedTransportPacket, EncryptedFrameCodec, HandshakeError,
};
pub use crate::transport_policy::{
    DialErrorKind, EARLY_BINARY_BUFFER_CAP, HANDSHAKE_TIMEOUT_MS, KEEPALIVE_IDLE_MS,
    KEEPALIVE_PONG_TIMEOUT_MS, LAN_DIAL_TIMEOUT_MS, LAN_HEAD_START_MS, MAX_WT_MESSAGE_BYTES,
    PairedHostEndpoints, RELAY_DIAL_TIMEOUT_MS, RELAY_OPEN_TIMEOUT_MS, RELAY_QUIC_MUX_ALPN,
    RELAY_STAGGER_DELAY_MS, RELAY_TICKET_PREFETCH_MS, RELAY_TO_LAN_UPGRADE_INTERVAL_MS,
    RPC_TIMEOUT_MS, RelayQuicOpenHeader, RelayQuicStreamLane, TransportConstants,
    WAKEUP_PING_TIMEOUT_MS, WEB_DIAL_TIMEOUT_MS, WS_CLOSE_DEVICE_REVOKED, WS_CLOSE_GOING_AWAY,
    WS_CLOSE_HOST_OFFLINE, WS_CLOSE_KEEPALIVE_TIMEOUT, WS_CLOSE_NORMAL, WS_CLOSE_PAIRING_FAILED,
    WS_CLOSE_PROTOCOL_ERROR, WS_CLOSE_RELAY_QUOTA, WS_CLOSE_VERSION_MISMATCH, WS_MUX_OPEN_HEADER,
    WsCloseClassification, WsCloseKind, WsMuxFrame, allocate_monotonic_hello_ms, classify_ws_close,
    classify_ws_close_code, classify_ws_close_to_retry_failure, dial_error_priority,
    duplex_stream_id_is_initiator, duplex_tie_break_keeps_outbound, is_terminal_ws_close_code,
    merge_host_hello_endpoints, pick_higher_priority_failure,
};

pub mod base32;
pub mod error;
pub mod frame;
pub mod grouper;
pub mod identity;
pub mod noise;
pub mod pairing;
pub mod preface;
pub mod protocol;
pub mod push;
pub mod push_coordinator;
pub mod render_payload;
pub mod replica;
pub mod session_codec;
pub mod sync;
pub mod transport_policy;
