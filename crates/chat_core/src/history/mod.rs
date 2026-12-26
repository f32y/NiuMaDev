//! Shared transcript window, patch application, and persistence planning for main chats and
//! subagent streams.

pub use self::patch::{PatchApplyResult, SlotKind, WindowItemEdit, WindowPatchDelta};
pub use self::persistence::{PersistencePlan, PersistenceTracker};
pub use self::window::{
    InitialTranscriptWindow, PagePrependRequest, PrependOutcome, PrependRejectReason,
    TranscriptStreamKey, TranscriptWindow, TruncateResult,
};

mod patch;
mod persistence;
mod window;
