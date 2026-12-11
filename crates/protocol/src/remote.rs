use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::{
    BackgroundTaskOutputDelta, BlobRef, ChatPatch, ChatPhase, ChatSnapshot, FileReference,
    PermissionOption, RewindScope, SubagentSummary,
};
use crate::id::{
    BackgroundTaskId, BlobId, ChatId, DeviceId, HtmlRenderId, ProviderId, SubagentId, WorkspaceId,
};
use crate::provider::{ProviderKind, ProviderStatusSnapshot};
use crate::workspace::{ChatKind, ChatLifecycle};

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteDevicePlatform {
    Ios,
    Ipados,
    Macos,
    Windows,
    Linux,
    Web,
    #[default]
    Other,
}

impl RemoteDevicePlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Ipados => "ipados",
            Self::Macos => "macos",
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Web => "web",
            Self::Other => "other",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "ios" => Self::Ios,
            "ipados" => Self::Ipados,
            "macos" => Self::Macos,
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            "web" => Self::Web,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteConnectionPath {
    Lan,
    Relay,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemotePushKind {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
    ArtifactReviewNeeded,
}

impl RemotePushKind {
    pub const ALL: [Self; 5] = [
        Self::TurnFinished,
        Self::TurnFailed,
        Self::ApprovalNeeded,
        Self::QuestionAsked,
        Self::ArtifactReviewNeeded,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemotePushEnvironment {
    Sandbox,
    Production,
}

impl RemotePushEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Production => "production",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "sandbox" => Some(Self::Sandbox),
            "production" => Some(Self::Production),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRelayHint {
    pub url: String,
    pub access_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteClientHello {
    pub device_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub protocol_version: u32,
    pub hello_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[serde(rename_all = "camelCase")]
pub struct RemotePushPayload {
    pub v: u8,
    pub host: DeviceId,
    pub chat_id: ChatId,
    pub kind: RemotePushKind,
    pub title: String,
    pub body: String,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemotePushRegistration {
    pub endpoint: String,
    pub token: String,
    pub environment: RemotePushEnvironment,
    pub key_base64: String,
    pub kinds: Vec<RemotePushKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteRelayStatus {
    Disabled,
    Connecting,
    Connected,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRelayConfigSummary {
    pub url: Option<String>,
    pub has_access_key: bool,
    pub status: RemoteRelayStatus,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    pub push_kinds: Vec<RemotePushKind>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteActivePairing {
    pub pairing_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_pairing_url: Option<String>,
    pub expires_at_ms: u64,
    pub remaining_attempts: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteConfig {
    pub enabled: bool,
    pub device_name: String,
    pub lan_enabled: bool,
    pub lan_port: u16,
    pub lan_announce: bool,
    pub relay_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_app_url: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_access_key: Option<Option<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteProviderSummary {
    pub id: ProviderId,
    pub kind: ProviderKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_color: Option<String>,
    pub enabled: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[serde(rename_all = "camelCase")]
pub struct RemoteChatSummary {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider_id: ProviderId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    pub lifecycle: ChatLifecycle,
    pub kind: ChatKind,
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
        self.custom_title
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                let trimmed = self.title.trim();

                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            })
            .unwrap_or("Untitled chat")
    }

    pub fn needs_attention(&self) -> bool {
        self.has_pending_permission
            || self.has_pending_question
            || self.has_pending_url_elicitation
            || self.has_artifact_review
            || self.phase == ChatPhase::AwaitingPermission
    }

    pub fn is_working(&self) -> bool {
        matches!(
            self.phase,
            ChatPhase::Starting
                | ChatPhase::Replaying
                | ChatPhase::Prompting
                | ChatPhase::Cancelling
        ) || self.active_subagent_count > 0
            || self.active_bg_task_count > 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteFeedBucket {
    NeedsYou,
    Working,
    Unread,
    Earlier,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[serde(rename_all = "camelCase")]
pub struct RemoteFeedEntry {
    pub chat: RemoteChatSummary,
    pub workspace_name: String,
    pub provider_name: String,
    pub bucket: RemoteFeedBucket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<RemoteFeedBlocker>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    pub chats: Vec<RemoteChatSummary>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
#[serde(rename_all = "snake_case")]
pub enum PromptSubmitIntent {
    #[default]
    Auto,
    Queue,
    Steer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactReviewAction {
    Approve,
    Dismiss,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UrlElicitationAction {
    Accept,
    Decline,
    Cancel,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
#[serde(rename_all = "camelCase")]
pub struct RemoteBinaryTransferMeta {
    pub transfer_id: u64,
    pub media_type: String,
    pub byte_length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteResponseResult {
    Ok { data: Value },
    Err { error: RemoteError },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
