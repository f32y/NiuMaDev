//! Shared transcript window, delta application, and persistence planning for main chats and
//! subagent streams.

pub use self::delta::{DeltaApplyResult, SlotKind, WindowDelta, WindowItemEdit};
pub use self::persistence::{PersistencePlan, PersistenceTracker};
pub use self::window::{
    InitialTranscriptWindow, PagePrependRequest, PrependOutcome, PrependRejectReason,
    TranscriptStreamKey, TranscriptWindow, TruncateResult,
};

mod delta;
mod persistence;
mod window;
