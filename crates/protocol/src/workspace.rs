use serde::{Deserialize, Serialize};

use crate::id::{ChatId, ExternalChatId, ProviderId, TerminalId, TranscriptItemId, WorkspaceId};
use crate::provider::ProviderKind;
use crate::trust::WorkspaceTrustPolicy;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalChatSource {
    Antigravity,
    Claude,
    Codex,
    Acp,
}

impl ExternalChatSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Acp => "acp",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "antigravity" => Self::Antigravity,
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            _ => Self::Acp,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceConfig {
    pub id: WorkspaceId,
    pub name: String,
    pub root_path: String,
    #[serde(default)]
    pub additional_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_policy: Option<WorkspaceTrustPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider_id: Option<ProviderId>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub temporary: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatLifecycle {
    #[default]
    Open,
    Closed,
    Archived,
}

impl ChatLifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Archived => "archived",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "closed" => Self::Closed,
            "archived" => Self::Archived,
            _ => Self::Open,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatKind {
    #[default]
    Main,
    Side,
}

impl ChatKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Side => "side",
        }
    }

    pub fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("side") => Self::Side,
            _ => Self::Main,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSummary {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider_id: ProviderId,
    #[serde(rename = "driver")]
    pub provider_kind: ProviderKind,
    #[serde(rename = "harnessId")]
    pub backend_id: String,
    #[serde(
        rename = "externalSessionId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub external_chat_id: Option<ExternalChatId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_from: Option<ExternalChatSource>,
    pub cwd: String,
    pub title: String,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<u64>,
    pub has_pending_permission: bool,
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hibernated: Option<bool>,
    pub lifecycle: ChatLifecycle,
    #[serde(
        rename = "sessionKind",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub chat_kind: Option<ChatKind>,
    #[serde(
        rename = "parentSessionId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_chat_id: Option<ChatId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_turn: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_item_id: Option<TranscriptItemId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_item_count: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum WorkspaceTab {
    Chat {
        #[serde(rename = "sessionId")]
        chat_id: ChatId,
    },
    Terminal {
        #[serde(rename = "terminalId")]
        terminal_id: TerminalId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceGitBranch {
    pub cwd: String,
    pub branch: Option<String>,
    pub detached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_short: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_full: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalChatPreviewRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChatPreviewMessage {
    pub role: ExternalChatPreviewRole,
    pub text: String,
    pub timestamp_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChatCandidate {
    pub source: ExternalChatSource,
    pub provider_kind: ProviderKind,
    #[serde(rename = "harnessId")]
    pub backend_id: String,
    #[serde(rename = "externalSessionId")]
    pub external_chat_id: ExternalChatId,
    pub title: String,
    pub cwd: Option<String>,
    pub cwd_matches_workspace: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub message_count: Option<u64>,
    pub preview_snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    pub file_path: Option<String>,
    pub file_size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_provider_ids: Option<Vec<ProviderId>>,
    pub already_imported: bool,
    #[serde(rename = "existingSessionId")]
    pub existing_chat_id: Option<ChatId>,
    pub existing_lifecycle: Option<ChatLifecycle>,
    pub was_deleted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_external_update: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalChatSyncState {
    NotImported,
    UpToDate,
    Modified,
    MissingSource,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChatSyncStatus {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub imported: bool,
    pub source: Option<ExternalChatSource>,
    pub file_path: Option<String>,
    pub status: ExternalChatSyncState,
    pub current_mtime_ms: Option<u64>,
    pub current_size_bytes: Option<u64>,
    pub synced_mtime_ms: Option<u64>,
    pub synced_size_bytes: Option<u64>,
    pub size_delta_bytes: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChatPreview {
    pub source: ExternalChatSource,
    #[serde(rename = "externalSessionId")]
    pub external_chat_id: ExternalChatId,
    pub title: String,
    pub cwd: Option<String>,
    pub message_count: u64,
    pub messages: Vec<ExternalChatPreviewMessage>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChatImportOutcome {
    pub chat_id: ChatId,
    pub already_existed: bool,
    pub restored_from_lifecycle: Option<ChatLifecycle>,
    pub imported_item_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChatBatchImportFailure {
    pub external_chat_id: ExternalChatId,
    pub title: String,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalChatBatchImportOutcome {
    pub imported_chat_ids: Vec<ChatId>,
    pub reopened_chat_ids: Vec<ChatId>,
    pub failed: Vec<ExternalChatBatchImportFailure>,
}

pub fn does_backend_require_cwd_match(backend_id: &str) -> bool {
    matches!(backend_id, "antigravity" | "claude")
}
