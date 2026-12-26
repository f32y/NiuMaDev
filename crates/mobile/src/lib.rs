//! Pure-Rust UniFFI core for the NiuMaDev v3 iOS companion app.

pub use crate::chat::{
    BackgroundTaskHandle, ChatSessionHandle, SubagentSessionHandle, compute_tool_diff_json,
};
pub use crate::core::MobileCore;
pub use crate::diagnostics::{clear_diagnostic_log, diagnostic_log};
pub use crate::error::MobileError;
pub use crate::records::{
    AppPhase, ArtifactAction, BlobDownloadResult, ChatSummaryRecord, CoreObserver, NetworkMode,
    PromptIntent, ProviderRecord, PushEnvironment, PushRegistrationRecord, PushType, RewindScope,
    StateObserver, UrlAction, WorkspaceRecord,
};

#[macro_use]
mod records;
mod cache;
mod chat;
mod core;
mod diagnostics;
mod error;

uniffi::setup_scaffolding!();
