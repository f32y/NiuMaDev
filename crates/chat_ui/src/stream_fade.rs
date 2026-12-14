//! Re-exports the pure GPUI streaming text fade engine from `nmd_ui`, specialized for
//! `TranscriptItemId` lookup tables and persistent per-segment state stores.

pub use nmd_ui::{
    STREAM_FADE_SETTLE_GRACE_MS, StreamFadeItemState, StreamFadeSegmentKey,
    apply_stream_fade_to_highlights,
};

use nmd_base::id::TranscriptItemId;

/// Persistent per-item, per-segment fade state store owned by `ChatView`.
pub type StreamFadeStateStore = nmd_ui::StreamFadeStateStore<TranscriptItemId>;

/// Read-only view into `ChatView`'s active streaming fade table for a render pass.
pub type StreamFadeLookup<'a> = nmd_ui::StreamFadeLookup<'a, TranscriptItemId>;

/// Borrowed per-item streaming fade context bound to `ChatView`'s persistent segment store.
pub type StreamFadeBinding<'a> = nmd_ui::StreamFadeBinding<'a, TranscriptItemId>;

/// Fade specification attached to a `SelectableTextElement`.
pub type StreamFadeSpec<'a> = nmd_ui::StreamFadeSpec<'a, TranscriptItemId>;

/// Resolved fade configuration bound to `ChatView`'s persistent segment store.
pub type StreamFadeConfig = nmd_ui::StreamFadeConfig<TranscriptItemId>;
