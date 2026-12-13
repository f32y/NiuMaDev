//! Pure-Rust UniFFI core for the NiuMaDev v3 iOS companion app.

pub use crate::chat::{
    BackgroundTaskHandle, ChatSessionHandle, SubagentSessionHandle, compute_tool_diff_json,
};
pub use crate::core::MobileCore;
pub use crate::diagnostics::{clear_diagnostic_log, diagnostic_log};
pub use crate::error::MobileError;
pub use crate::records::{
    AppPhase, ArtifactAction, BackgroundTaskObserver, BlobDownloadResult, ChatObserver,
    ChatSummaryRecord, CoreObserver, FeedBlockerKind, FeedEntryRecord, HostStatusKind, NetworkMode,
    PairedHostRecordView, PromptIntent, ProviderRecord, PushEnvironment, PushKind,
    PushRegistrationRecord, RewindScopeKind, SubagentObserver, UrlAction, WorkspaceRecord,
};

mod chat;
mod core;
mod diagnostics;
mod error;
mod records;

uniffi::setup_scaffolding!();
