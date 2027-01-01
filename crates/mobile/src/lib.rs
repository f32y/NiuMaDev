//! Pure-Rust UniFFI core for the NiuMaDev v3 iOS companion app.

pub use crate::chat::{
    BackgroundTaskHandle, ChatSessionHandle, SubagentSessionHandle, compute_tool_diff_json,
};
pub use crate::core::{
    MobileCore, candidate_push_relay_urls, compute_push_fingerprint, decrypt_push_payload_json,
    is_inline_sigil_boundary, normalize_provider_logo_key, plan_push_registration_json,
    push_retry_delay_ms,
};
pub use crate::diagnostics::{clear_diagnostic_log, diagnostic_log};
pub use crate::error::MobileError;
pub use crate::records::{
    AppPhase, ArtifactAction, BlobDownloadResult, ChatSummaryRecord, CoreObserver,
    FileTransferSummaryRecord, NetworkMode, PromptIntent, ProviderRecord, PushEnvironment,
    PushRegistrationRecord, PushType, RewindScope, StateObserver, UrlAction, WorkspaceRecord,
};

#[macro_use]
mod records;
mod cache;
mod chat;
mod core;
mod diagnostics;
mod error;

uniffi::setup_scaffolding!();
