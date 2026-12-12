//! Re-exports the pure GPUI streaming text fade engine from `nmd_ui`, specialized for
//! `TranscriptItemId` lookup tables.

pub use nmd_ui::{
    STREAM_FADE_SETTLE_GRACE_MS, StreamFadeConfig, StreamFadeElementState, StreamFadeItemState,
    StreamFadeParams, StreamFadeSpec, apply_stream_fade_to_highlights,
};

use nmd_protocol::id::TranscriptItemId;

/// Read-only view into `ChatView`'s active streaming fade table for a render pass.
pub type StreamFadeLookup<'a> = nmd_ui::StreamFadeLookup<'a, TranscriptItemId>;
