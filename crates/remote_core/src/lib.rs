//! Pure v3 remote protocol primitives shared across the desktop host and mobile core.

pub use crate::base32::{decode_crockford, encode_crockford_lower, format_grouped_device_id};
pub use crate::error::RemoteCoreError;
pub use crate::frame::{
    BINARY_CHUNK_HEADER_LEN, BinaryChunkHeader, BinaryTransferAssembler, FLAG_MORE,
    FRAME_HEADER_LEN, FrameReassembler, FrameType, MAX_BINARY_TRANSFER_BYTES,
    MAX_FRAGMENTS_PER_MESSAGE, MAX_FRAME_PAYLOAD, MAX_MESSAGE_BYTES, MAX_PENDING_STREAMS,
    MAX_TOTAL_PENDING_BYTES, RawFrame, decode_binary_chunk, decode_frame, encode_binary_chunks,
    encode_frames,
};
pub use crate::grouper::{
    BackgroundTaskGroupRow, DiffLine, DiffLineType, FileDiffSummary, GroupedRow, SubagentGroupRow,
    TurnDiffRollup, WorkGroupRow, WorkStep, compute_diff_lines, format_unified_patch,
    group_transcript,
};
pub use crate::identity::{
    DeviceKey, decode_public_key_b64, derive_device_id, encode_public_key_b64,
};
pub use crate::noise::{
    MAX_NOISE_MESSAGE, MAX_NOISE_PLAINTEXT, NOISE_PATTERN_IK, NOISE_PATTERN_IKPSK1, NoiseHandshake,
    NoiseTransport,
};
pub use crate::pairing::{PAIRING_PSK_LEN, PairingUri};
pub use crate::preface::{
    PREFACE_LEN, PREFACE_MAGIC, Preface, PrefaceType, build_noise_prologue, negotiate_preface,
};
pub use crate::push::{
    MAX_SEALED_PUSH_B64_LEN, build_bounded_push_payload, derive_collapse_id, open_push_payload,
    seal_push_payload,
};
pub use crate::render_payload::{
    ChatRenderPayload, DiffPayloadError, DiffResultPayload, SubagentRenderPayload,
    active_turn_for_replica, compute_diff_payload_json, group_replica_rows, normalize_view_slots,
    render_chat_payload_json, render_subagent_payload_json, render_subagent_rows_json,
};
pub use crate::replica::{
    ChatViewReplica, PagePrependRequest, PatchApplyOutcome, PrependOutcome, PrependRejectReason,
    TranscriptStreamKey,
};
pub use crate::session_codec::{
    ClientHandshakeMachine, DecodedTransportPacket, EncryptedFrameCodec, HandshakeError,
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
pub mod render_payload;
pub mod replica;
pub mod session_codec;
pub mod sync;
