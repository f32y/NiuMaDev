//! v3 remote control protocol messages shared between desktop host, mobile, and web clients.

pub use nmd_protocol::chat::ChatFeedBucket as RemoteFeedBucket;
pub use nmd_protocol::remote::{RemoteDevicePlatform, RemotePushEnvironment, RemotePushType};

use std::collections::BTreeMap;

use nmd_base::id::{
    BackgroundTaskId, BlobId, ChatId, DeviceId, HtmlRenderId, ProviderId, SubagentId, WorkspaceId,
};
use nmd_base::utils::{FieldPatch, is_false};
use nmd_protocol::chat::{
    BackgroundTaskOutputDelta, BlobRef, ChatPatch, ChatPhase, ChatSnapshot, FileReference,
    PermissionOption, RewindScope, SubagentSummary, effective_chat_title,
};
use nmd_protocol::provider::{ProviderStatusSnapshot, ProviderType};
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const REMOTE_PROTOCOL_MAJOR: u32 = 3;
pub const REMOTE_PAIRING_MAJOR: u32 = 3;
pub const REMOTE_PUSH_PAYLOAD_VERSION: u8 = 3;
pub const REMOTE_DEFAULT_LAN_PORT: u16 = 47470;
pub const REMOTE_DEFAULT_WEB_APP_URL: &str = "https://nmd.f32.io";
pub const REMOTE_PAIRING_SCHEME: &str = "nmd";
pub const REMOTE_MDNS_SERVICE_TYPE: &str = "_niumadev._tcp.local.";

pub fn is_valid_remote_device_id(value: &str) -> bool {
    value.len() == 16
        && value.bytes().all(|byte| {
            matches!(
                byte,
                b'0'..=b'9' | b'a'..=b'h' | b'j' | b'k' | b'm' | b'n' | b'p'..=b't' | b'v'..=b'z'
            )
        })
}

/// Resolves a canonical provider logo key from a provider type, icon hint, or display name.
///
/// Returned keys match the bundled provider SVG basenames (`claudecode`, `codex`, `antigravity`,
/// `deepseek`, `geminicli`, `githubcopilot`, `opencode`, `cursor`, `kiro`, `goose`, `amp`,
/// `cline`, `roocode`, `windsurf`).
pub fn normalize_provider_logo_key(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    let compact: String = trimmed
        .chars()
        .filter(|ch| !matches!(ch, '-' | '_') && !ch.is_whitespace())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();

    let exact = match compact.as_str() {
        "amp" => Some("amp"),
        "antigravity" | "agy" => Some("antigravity"),
        "claudecode" | "claude" => Some("claudecode"),
        "cline" => Some("cline"),
        "codex" | "openai" => Some("codex"),
        "cursor" => Some("cursor"),
        "deepseek" | "dsh" => Some("deepseek"),
        "geminicli" | "gemini" => Some("geminicli"),
        "githubcopilot" | "copilot" => Some("githubcopilot"),
        "goose" => Some("goose"),
        "kiro" => Some("kiro"),
        "opencode" => Some("opencode"),
        "roocode" | "roo" => Some("roocode"),
        "windsurf" => Some("windsurf"),
        _ => None,
    };

    if exact.is_some() {
        return exact;
    }

    let lower = trimmed.to_ascii_lowercase();

    if compact.contains("antigravity") {
        Some("antigravity")
    } else if compact.contains("claude") {
        Some("claudecode")
    } else if compact.contains("codex") || compact.contains("openai") {
        Some("codex")
    } else if compact.contains("deepseek") {
        Some("deepseek")
    } else if compact.contains("gemini") {
        Some("geminicli")
    } else if compact.contains("opencode") {
        Some("opencode")
    } else if compact.contains("cursor") {
        Some("cursor")
    } else if compact.contains("copilot") {
        Some("githubcopilot")
    } else if compact.contains("kiro") {
        Some("kiro")
    } else if compact.contains("goose") {
        Some("goose")
    } else if lower.contains("amp-") {
        Some("amp")
    } else if compact.contains("cline") {
        Some("cline")
    } else if compact.contains("roo") {
        Some("roocode")
    } else if compact.contains("windsurf") {
        Some("windsurf")
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum RemoteConnectionPath {
    Lan,
    Relay,
    Offline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteRelayHint {
    pub url: String,
    pub access_key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_urls: Vec<String>,
}

impl RemoteRelayHint {
    /// Returns all unique non-empty relay URLs in preference order (primary first, then fallbacks).
    pub fn all_urls(&self) -> Vec<&str> {
        let mut out = Vec::with_capacity(1 + self.fallback_urls.len());
        let primary = self.url.trim();

        if !primary.is_empty() {
            out.push(primary);
        }

        for candidate in &self.fallback_urls {
            let trimmed = candidate.trim();
            if !trimmed.is_empty() && !out.contains(&trimmed) {
                out.push(trimmed);
            }
        }

        out
    }

    /// Returns owned unique non-empty relay URLs in preference order (primary first, then fallbacks).
    pub fn candidate_urls(&self) -> Vec<String> {
        self.all_urls().into_iter().map(str::to_string).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteClientHello {
    pub device_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub protocol_version: u32,
    pub hello_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostHello {
    pub host_id: DeviceId,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub protocol_version: u32,
    pub lan_addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wt_cert_hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wss_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<RemoteRelayHint>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemotePushPayload {
    pub v: u8,
    pub host: DeviceId,
    pub chat_id: ChatId,
    pub push_type: RemotePushType,
    pub title: String,
    pub body: String,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemotePushRegistration {
    pub endpoint: String,
    pub token: String,
    pub environment: RemotePushEnvironment,
    pub key_base64: String,
    pub push_types: Vec<RemotePushType>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum RemoteRelayStatus {
    #[default]
    Disabled,
    Connecting,
    Connected,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteRelayConfigSummary {
    pub url: Option<String>,
    pub has_access_key: bool,
    pub status: RemoteRelayStatus,
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_url: Option<String>,
    #[serde(default)]
    pub fallback_status: RemoteRelayStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemotePairedDeviceSummary {
    pub device_id: DeviceId,
    pub name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub paired_at_ms: u64,
    pub last_seen_at_ms: u64,
    pub connection_path: RemoteConnectionPath,
    #[serde(default)]
    pub active_connections: u32,
    pub push_enabled: bool,
    pub push_kinds: Vec<RemotePushType>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteActivePairing {
    pub pairing_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_pairing_url: Option<String>,
    pub expires_at_ms: u64,
    pub remaining_attempts: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostStatus {
    pub enabled: bool,
    pub host_id: DeviceId,
    pub device_name: String,
    pub lan_enabled: bool,
    pub lan_port: u16,
    pub lan_announce: bool,
    pub lan_addresses: Vec<String>,
    #[serde(default)]
    pub lan_wt_active: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wt_cert_hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wss_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_app_url: Option<String>,
    pub relay: RemoteRelayConfigSummary,
    pub paired_devices: Vec<RemotePairedDeviceSummary>,
    pub active_pairing: Option<RemoteActivePairing>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostConfigPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_announce: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_wss_urls: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub web_app_url: FieldPatch<String>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub relay_url: FieldPatch<String>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub relay_fallback_url: FieldPatch<String>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub relay_access_key: FieldPatch<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteProviderSummary {
    pub id: ProviderId,
    pub provider_type: ProviderType,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_color: Option<String>,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteWorkspaceSummary {
    pub id: WorkspaceId,
    pub name: String,
    pub root_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider_id: Option<ProviderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub temporary: bool,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteChatSummary {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider_id: ProviderId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    pub lifecycle: ChatLifecycle,
    pub chat_type: ChatType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_chat_id: Option<ChatId>,
    pub phase: ChatPhase,
    pub is_hibernated: bool,
    pub has_pending_permission: bool,
    pub has_pending_question: bool,
    pub has_pending_url_elicitation: bool,
    pub has_artifact_review: bool,
    pub has_unread: bool,
    pub active_subagent_count: u32,
    pub active_bg_task_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_preview: Option<String>,
    pub plan_completed: u32,
    pub plan_total: u32,
    pub changed_files_count: u32,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl RemoteChatSummary {
    pub fn display_title(&self) -> &str {
        effective_chat_title(self.custom_title.as_deref(), &self.title).unwrap_or("Untitled chat")
    }

    pub fn needs_attention(&self) -> bool {
        self.has_pending_permission
            || self.has_pending_question
            || self.has_pending_url_elicitation
            || self.has_artifact_review
            || self.phase == ChatPhase::AwaitingPermission
    }

    pub fn is_working(&self) -> bool {
        (!self.is_hibernated && self.phase.is_working())
            || self.active_subagent_count > 0
            || self.active_bg_task_count > 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteFeedBlocker {
    Permission {
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "toolName")]
        tool_name: String,
        title: String,
        options: Vec<PermissionOption>,
    },
    Question {
        #[serde(rename = "requestId")]
        request_id: String,
        title: String,
    },
    UrlElicitation {
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "displayHost")]
        display_host: String,
        message: String,
    },
    ArtifactReview {
        #[serde(rename = "artifactId")]
        artifact_id: String,
        title: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteFeedEntry {
    pub chat: RemoteChatSummary,
    pub workspace_name: String,
    pub provider_name: String,
    pub bucket: RemoteFeedBucket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<RemoteFeedBlocker>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostInfo {
    pub host_id: DeviceId,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub protocol_version: u32,
    pub lan_addresses: Vec<String>,
    pub workspaces: Vec<RemoteWorkspaceSummary>,
    pub providers: Vec<RemoteProviderSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_quotas: Vec<ProviderQuotaSnapshot>,
    pub chats: Vec<RemoteChatSummary>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RemoteErrorCode {
    BadRequest,
    NotFound,
    Forbidden,
    Conflict,
    AlreadyResolved,
    Unavailable,
    PayloadTooLarge,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteError {
    pub code: RemoteErrorCode,
    pub message: String,
}

impl RemoteError {
    pub fn new(code: RemoteErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PromptSubmitIntent {
    #[default]
    Auto,
    Queue,
    Steer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ArtifactReviewAction {
    Approve,
    Dismiss,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum UrlElicitationAction {
    Accept,
    Decline,
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RemoteCommand {
    Ping,
    HostInfo,
    HostRename {
        name: String,
    },
    WorkspaceList,
    WorkspaceSearchFiles {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    ProviderList,
    ProviderGetQuotas,
    ProviderRefreshQuota {
        #[serde(
            default,
            rename = "providerId",
            skip_serializing_if = "Option::is_none"
        )]
        provider_id: Option<ProviderId>,
        #[serde(default)]
        force: bool,
    },
    FeedSnapshot,
    ChatList {
        #[serde(
            default,
            rename = "workspaceId",
            skip_serializing_if = "Option::is_none"
        )]
        workspace_id: Option<WorkspaceId>,
    },
    ChatCreate {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(rename = "providerId")]
        provider_id: ProviderId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    ChatLoad {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatGetCachedView {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(default, rename = "pageSize", skip_serializing_if = "Option::is_none")]
        page_size: Option<u32>,
    },
    ChatAttach {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(
            default,
            rename = "sinceRevision",
            skip_serializing_if = "Option::is_none"
        )]
        since_revision: Option<u64>,
        #[serde(default, rename = "pageSize", skip_serializing_if = "Option::is_none")]
        page_size: Option<u32>,
    },
    ChatLoadPage {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "beforeIndex")]
        before_index: u32,
        #[serde(default, rename = "pageSize", skip_serializing_if = "Option::is_none")]
        page_size: Option<u32>,
    },
    ChatDetach {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatOutline {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatRename {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        title: String,
    },
    ChatHibernate {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatClose {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatArchive {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatUnarchive {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatDelete {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatFork {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(
            default,
            rename = "targetTurn",
            skip_serializing_if = "Option::is_none"
        )]
        target_turn: Option<u32>,
    },
    ChatRewind {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "targetTurn")]
        target_turn: u32,
        scope: RewindScope,
    },
    ChatMarkRead {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    PromptSubmit {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        text: String,
        #[serde(default)]
        attachments: Vec<BlobRef>,
        #[serde(default)]
        references: Vec<FileReference>,
        #[serde(default)]
        intent: PromptSubmitIntent,
    },
    TurnCancel {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    QueueSteer {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "itemId")]
        item_id: String,
    },
    QueueRemove {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "itemId")]
        item_id: String,
    },
    QueueUpdate {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "itemId")]
        item_id: String,
        text: String,
    },
    QueueReorder {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "itemId")]
        item_id: String,
        #[serde(rename = "targetIndex")]
        target_index: u32,
    },
    QueueSetEditing {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "itemId")]
        item_id: Option<String>,
    },
    QueuePause {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    QueueResume {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    QueueClear {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ConfigSet {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "configId")]
        config_id: String,
        value: String,
    },
    ModeSet {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "modeId")]
        mode_id: String,
    },
    DraftSet {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        text: String,
        #[serde(default)]
        attachments: Vec<BlobRef>,
        #[serde(default)]
        references: Vec<FileReference>,
    },
    PermissionRespond {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "requestId")]
        request_id: String,
        #[serde(rename = "optionId")]
        option_id: Option<String>,
    },
    QuestionRespond {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "requestId")]
        request_id: String,
        answers: Option<BTreeMap<String, Value>>,
    },
    UrlElicitationRespond {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "requestId")]
        request_id: String,
        action: UrlElicitationAction,
    },
    ArtifactReview {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "artifactId")]
        artifact_id: String,
        action: ArtifactReviewAction,
    },
    SubagentAttach {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "subagentId")]
        subagent_id: SubagentId,
        #[serde(default, rename = "pageSize", skip_serializing_if = "Option::is_none")]
        page_size: Option<u32>,
    },
    SubagentLoadPage {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "subagentId")]
        subagent_id: SubagentId,
        #[serde(rename = "beforeIndex")]
        before_index: u32,
        #[serde(default, rename = "pageSize", skip_serializing_if = "Option::is_none")]
        page_size: Option<u32>,
    },
    SubagentDetach {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "subagentId")]
        subagent_id: SubagentId,
    },
    SubagentStop {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "subagentId")]
        subagent_id: SubagentId,
    },
    BackgroundTaskAttach {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "taskId")]
        task_id: BackgroundTaskId,
    },
    BackgroundTaskDetach {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "taskId")]
        task_id: BackgroundTaskId,
    },
    BackgroundTaskStop {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "taskId")]
        task_id: BackgroundTaskId,
    },
    BlobPutInit {
        #[serde(rename = "mediaType")]
        media_type: String,
        #[serde(rename = "byteLength")]
        byte_length: u64,
        sha256: String,
    },
    BlobGet {
        #[serde(rename = "blobId")]
        blob_id: BlobId,
    },
    HtmlRenderGet {
        #[serde(rename = "renderId")]
        render_id: HtmlRenderId,
    },
    PushRegister {
        registration: RemotePushRegistration,
    },
    PushUnregister,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RemoteAttachResult {
    Snapshot {
        snapshot: Box<ChatSnapshot>,
    },
    Catchup {
        patches: Vec<ChatPatch>,
        #[serde(rename = "currentRevision")]
        current_revision: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteBlobPutResult {
    AlreadyPresent {
        blob: BlobRef,
    },
    UploadReady {
        #[serde(rename = "transferId")]
        transfer_id: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBinaryTransferMeta {
    pub transfer_id: u64,
    pub media_type: String,
    pub byte_length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RemoteEvent {
    HostReady {
        info: Box<RemoteHostInfo>,
    },
    HostRenamed {
        #[serde(rename = "hostName")]
        host_name: String,
    },
    WorkspacesChanged {
        workspaces: Vec<RemoteWorkspaceSummary>,
    },
    ProvidersChanged {
        providers: Vec<RemoteProviderSummary>,
    },
    ProviderStatus {
        status: Box<ProviderStatusSnapshot>,
    },
    ProviderQuotas {
        quotas: Vec<ProviderQuotaSnapshot>,
    },
    ChatSnapshot {
        snapshot: Box<ChatSnapshot>,
    },
    ChatPatch {
        patch: ChatPatch,
    },
    ChatSummaryChanged {
        summary: Box<RemoteChatSummary>,
    },
    ChatDeleted {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    SubagentPatch {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "subagentId")]
        subagent_id: SubagentId,
        patch: ChatPatch,
    },
    SubagentSummaryUpdated {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        summary: Box<SubagentSummary>,
    },
    SubagentRebound {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "oldId")]
        old_id: SubagentId,
        #[serde(rename = "newId")]
        new_id: SubagentId,
    },
    BackgroundTaskOutput {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        delta: Box<BackgroundTaskOutputDelta>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteResponseResult {
    Ok { data: Value },
    Err { error: RemoteError },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteControlMessage {
    Request {
        id: String,
        command: Box<RemoteCommand>,
    },
    Response {
        id: String,
        result: RemoteResponseResult,
    },
    Event {
        event: Box<RemoteEvent>,
    },
}

#[cfg(test)]
mod tests {
    use super::normalize_provider_logo_key;

    #[test]
    fn normalizes_canonical_and_display_provider_logo_keys() {
        assert_eq!(
            normalize_provider_logo_key("antigravity"),
            Some("antigravity")
        );
        assert_eq!(normalize_provider_logo_key("AGY"), Some("antigravity"));
        assert_eq!(
            normalize_provider_logo_key("claude-code"),
            Some("claudecode")
        );
        assert_eq!(
            normalize_provider_logo_key("Claude Code (Work)"),
            Some("claudecode")
        );
        assert_eq!(normalize_provider_logo_key("codex"), Some("codex"));
        assert_eq!(normalize_provider_logo_key("OpenAI CLI"), Some("codex"));
        assert_eq!(normalize_provider_logo_key("dsh"), Some("deepseek"));
        assert_eq!(normalize_provider_logo_key("DeepSeek"), Some("deepseek"));
        assert_eq!(normalize_provider_logo_key("gemini-cli"), Some("geminicli"));
        assert_eq!(
            normalize_provider_logo_key("GitHub Copilot"),
            Some("githubcopilot")
        );
        assert_eq!(normalize_provider_logo_key("opencode"), Some("opencode"));
        assert_eq!(normalize_provider_logo_key("cursor"), Some("cursor"));
        assert_eq!(normalize_provider_logo_key("kiro"), Some("kiro"));
        assert_eq!(normalize_provider_logo_key("goose"), Some("goose"));
        assert_eq!(normalize_provider_logo_key("amp"), Some("amp"));
        assert_eq!(normalize_provider_logo_key("amp-cli"), Some("amp"));
        assert_eq!(normalize_provider_logo_key("example"), None);
        assert_eq!(normalize_provider_logo_key("cline"), Some("cline"));
        assert_eq!(normalize_provider_logo_key("roo-code"), Some("roocode"));
        assert_eq!(normalize_provider_logo_key("windsurf"), Some("windsurf"));
        assert_eq!(normalize_provider_logo_key("  "), None);
        assert_eq!(normalize_provider_logo_key("unknown-agent"), None);
    }
}
