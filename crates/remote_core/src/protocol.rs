//! v4 remote control protocol messages shared between desktop host, mobile, and web clients.

pub use nmd_protocol::chat::ChatFeedBucket as RemoteFeedBucket;
pub use nmd_protocol::remote::{
    RemoteCapabilityScope, RemoteCapabilityScopes, RemoteDevicePlatform, RemotePushEnvironment,
    RemotePushType,
};

use std::collections::BTreeMap;
use std::sync::Arc;

use nmd_base::format::truncate_utf8_bytes;
use nmd_base::id::{
    BackgroundTaskId, BlobId, BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId,
    DeviceId, HtmlRenderId, McpServerId, ProviderId, SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_base::utils::{FieldUpdate, is_false, is_zero_u32, is_zero_u64};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPipeline, BotAutomationPrecheck, BotAutomationPrecheckResult,
    BotAutomationRecord, BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationSchedule,
    BotAutomationTargetMode, BotAutomationTriggerType, BotItemEventRecord, BotItemLink,
    BotItemQuestion, BotItemRecord, BotItemStatus, BotMemoryHistoryEntry, BotPipelineItemRun,
    BotSummary,
};
use nmd_protocol::chat::{
    BackgroundTaskOutputChunk, BackgroundTaskOutputDelta, BlobRef, ChatConfigOption, ChatDelta,
    ChatPhase, ChatSnapshot, FileReference, PermissionOption, RewindScope, SlashCommand,
    SubagentSummary, ToolDiff, effective_chat_title,
};
use nmd_protocol::json_de::{
    deserialize_with_map, take_default, take_opt, take_req, take_req_string, take_tag,
    unknown_variant,
};
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderStatusSnapshot, ProviderType};
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

pub const REMOTE_PROTOCOL_MAJOR: u32 = 4;
pub const REMOTE_PAIRING_MAJOR: u32 = 4;
pub const REMOTE_PUSH_PAYLOAD_VERSION: u8 = 3;
pub const REMOTE_DEFAULT_LAN_PORT: u16 = 47470;
pub const REMOTE_DEFAULT_WEB_APP_URL: &str = "https://nmd.f32.io";
pub const REMOTE_PAIRING_SCHEME: &str = "nmd";
pub const REMOTE_MDNS_SERVICE_TYPE: &str = "_niumadev._tcp.local.";

/// Relay WebSocket subprotocol and upgrade piggyback token prefixes for v4.
pub const RELAY_WS_SUBPROTOCOL_V4: &str = "nmd.v4";

pub const RELAY_WS_TICKET_PREFIX: &str = "nmd-ticket.";
pub const RELAY_WS_HANDSHAKE_PREFIX: &str = "nmd-hs.";
pub const RELAY_HANDSHAKE_HEADER: &str = "x-nmd-handshake";
pub const RELAY_MAX_PIGGYBACK_BYTES: usize = 4096;

/// Negotiated remote feature capability flags exchanged in `RemoteClientHello` / `RemoteHostHello`.
pub const REMOTE_CAP_MUX_V1: &str = "mux.v1";

pub const REMOTE_CAP_MUTUAL_V1: &str = "mutual.v1";
pub const REMOTE_CAP_FS_V1: &str = "fs.v1";
pub const REMOTE_CAP_GIT_V1: &str = "git.v1";
pub const REMOTE_CAP_WORKBENCH_V1: &str = "workbench.v1";
pub const REMOTE_CAP_DUPLEX_V1: &str = "duplex.v1";

/// Reserved capability flag for future interactive PTY remote streaming.
pub const REMOTE_CAP_TERMINAL_V1: &str = "terminal.v1";

pub fn is_valid_remote_device_id(value: &str) -> bool {
    value.len() == 16
        && value.bytes().all(|byte| {
            matches!(
                byte,
                b'0'..=b'9' | b'a'..=b'h' | b'j' | b'k' | b'm' | b'n' | b'p'..=b't' | b'v'..=b'z'
            )
        })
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RemotePairingMode {
    /// Standard one-way pairing (e.g. mobile/web client pairing with a desktop host).
    #[default]
    Unidirectional,
    /// Symmetric desktop-to-desktop pairing where both sides persist each other atomically.
    Mutual,
}

/// Initiator's own host endpoint offer included in `RemoteClientHello` during mutual pairing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostOffer {
    pub host_id: DeviceId,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wt_cert_hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wss_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<RemoteRelayHint>,
}

/// Content hashes and chat watermarks used for incremental catalog sync on reconnect.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteCatalogCursor {
    pub workspaces_hash: String,
    pub providers_hash: String,
    pub bots_hash: String,
    pub chats_max_updated_at_ms: u64,
    pub total_open_chats: u32,
}

/// Short-disconnect session resume cursor presented in `RemoteClientHello`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteResumeCursor {
    pub session_id: String,
    pub last_acked_seq: u64,
}

/// Optional read-only chat subscription intent piggybacked inside `RemoteClientHello` (`Noise msg1`)
/// so the host emits initial chat state in the first response burst with zero extra RTT.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteInitialChatAttach {
    pub chat_id: ChatId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_size: Option<u32>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_offer: Option<RemoteHostOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_cursor: Option<RemoteCatalogCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<RemoteResumeCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_attach: Option<RemoteInitialChatAttach>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mutual_accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resumed: bool,
}

/// Encrypted final decision frame sent by the host over Noise_XX transport after the user
/// approves or rejects a direct pairing request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteDirectPairOutcome {
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_hello: Option<RemoteHostHello>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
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
    #[serde(default)]
    pub scopes: RemoteCapabilityScopes,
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
    #[serde(default)]
    pub mode: RemotePairingMode,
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
pub struct RemoteHostConfigUpdate {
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
    #[serde(default, skip_serializing_if = "FieldUpdate::is_unchanged")]
    pub web_app_url: FieldUpdate<String>,
    #[serde(default, skip_serializing_if = "FieldUpdate::is_unchanged")]
    pub relay_url: FieldUpdate<String>,
    #[serde(default, skip_serializing_if = "FieldUpdate::is_unchanged")]
    pub relay_fallback_url: FieldUpdate<String>,
    #[serde(default, skip_serializing_if = "FieldUpdate::is_unchanged")]
    pub relay_access_key: FieldUpdate<String>,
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
    #[serde(default)]
    pub model_count: u32,
}

/// On-demand discovered provider model catalogs returned by `RemoteCommand::ProviderGetModels`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteProviderModelsPayload {
    pub models: BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_files_count: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub temporary: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
    pub updated_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RemoteFsEntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteFsEntry {
    pub name: String,
    pub relative_path: String,
    pub kind: RemoteFsEntryKind,
    pub byte_length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub readonly: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteFsListPayload {
    pub workspace_id: WorkspaceId,
    pub relative_path: String,
    pub entries: Vec<RemoteFsEntry>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub total_entries: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteFsReadTextPayload {
    pub relative_path: String,
    pub text: String,
    pub byte_length: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub offset_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteFsWriteTextResult {
    pub relative_path: String,
    pub byte_length: u64,
    pub sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RemoteFileTransferDirection {
    Download,
    Upload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteFileTransferOpenResult {
    pub stream_id: u32,
    pub direction: RemoteFileTransferDirection,
    pub relative_path: String,
    pub byte_length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub window_bytes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteGitFileStatus {
    pub path: String,
    pub index_status: String,
    pub worktree_status: String,
    pub staged: bool,
    pub unstaged: bool,
    pub untracked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteGitStatusPayload {
    pub workspace_id: WorkspaceId,
    pub is_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_short: Option<String>,
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
    #[serde(default)]
    pub files: Vec<RemoteGitFileStatus>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub total_files: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteGitDiffPayload {
    pub workspace_id: WorkspaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub staged: bool,
    pub diff: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub offset_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteGitBranchEntry {
    pub name: String,
    pub current: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteGitBranchesPayload {
    pub workspace_id: WorkspaceId,
    pub branches: Vec<RemoteGitBranchEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RemoteGitActionKind {
    Stage,
    Unstage,
    Commit,
    Checkout,
    Pull,
    Push,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteGitActionResult {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteChatSearchHit {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub workspace_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<ProviderId>,
    pub provider_type: ProviderType,
    pub lifecycle: ChatLifecycle,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_turn: Option<u32>,
    pub match_count: u32,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteGlobalSearchPayload {
    pub query: String,
    #[serde(default)]
    pub hits: Vec<RemoteChatSearchHit>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub backfill_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteRepoScriptTrustSummary {
    pub workspace_id: WorkspaceId,
    pub target_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_hash: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub always_trust: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_files: Vec<String>,
    pub approved_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RemoteBotFileKind {
    Soul,
    Memory,
    Agents,
}

/// Lightweight metadata for one Bot memory history audit entry without full markdown snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotMemoryHistoryMeta {
    pub id: i64,
    pub bot_id: BotId,
    pub author_type: BotActorType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_chat_id: Option<ChatId>,
    pub summary: String,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub created_at_ms: u64,
}

impl From<&BotMemoryHistoryEntry> for RemoteBotMemoryHistoryMeta {
    fn from(entry: &BotMemoryHistoryEntry) -> Self {
        Self {
            id: entry.id,
            bot_id: entry.bot_id.clone(),
            author_type: entry.author_type,
            author_chat_id: entry.author_chat_id.clone(),
            summary: entry.summary.clone(),
            before_bytes: entry.before_text.len() as u64,
            after_bytes: entry.after_text.len() as u64,
            created_at_ms: entry.created_at_ms,
        }
    }
}

/// L1 metadata for a Bot's managed files and memory history returned by `BotGetFilesMeta`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotFilesMetaPayload {
    pub bot_id: BotId,
    pub soul_bytes: u64,
    pub memory_bytes: u64,
    pub agents_bytes: u64,
    pub history_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<RemoteBotMemoryHistoryMeta>,
}

/// L2 single Bot file content (optionally chunked) returned by `BotReadFile`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotFilePayload {
    pub bot_id: BotId,
    pub file: RemoteBotFileKind,
    pub content: String,
    pub byte_length: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub offset_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset_bytes: Option<u64>,
}

/// Paginated L1 metadata list returned by `BotListMemoryHistory`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotMemoryHistoryPage {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<RemoteBotMemoryHistoryMeta>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_id: Option<i64>,
}

/// Paginated L1 Bot work items returned by `BotListItems`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotItemsPage {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<RemoteBotItemSummary>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_updated_at_ms: Option<u64>,
}

/// Paginated L1 Bot automation runs returned by `BotListRuns`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotRunsPage {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<RemoteBotAutomationRunSummary>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_created_at_ms: Option<u64>,
}

/// L2 composer metadata (full `configOptions` choices + slash `commands`) returned by `ChatGetComposerMeta`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteComposerMetaPayload {
    pub chat_id: ChatId,
    pub composer_meta_hash: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_options: Vec<ChatConfigOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<SlashCommand>,
}

/// Earlier byte-window chunk returned by `BackgroundTaskLoadOutput`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBackgroundTaskOutputPage {
    pub chat_id: ChatId,
    pub task_id: BackgroundTaskId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<BackgroundTaskOutputChunk>,
    pub window_start_bytes: u64,
    pub window_end_bytes: u64,
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_earlier: bool,
}

/// Field selector for L2 transcript item detail loading RPCs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RemoteItemDetailField {
    Input,
    Output,
    Diffs,
    Thought,
    Text,
}

impl RemoteItemDetailField {
    /// Parses a case-insensitive field name (`input`, `output`, `diffs`, `thought`, `text`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "input" => Some(Self::Input),
            "output" => Some(Self::Output),
            "diffs" => Some(Self::Diffs),
            "thought" => Some(Self::Thought),
            "text" => Some(Self::Text),
            _ => None,
        }
    }
}

/// Loaded L2 fields returned by `ChatGetItemDetails` and `SubagentGetItemDetails`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteTranscriptItemDetail {
    pub item_id: TranscriptItemId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_text: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diffs: Option<Vec<ToolDiff>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Response returned by `RemoteCommand::BotWriteFile` (backward-compatible with `{ "ok": true }`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotWriteFileResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_entry: Option<BotMemoryHistoryEntry>,
}

/// Combined work item detail and event timeline returned by `RemoteCommand::BotGetItemDetail`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotItemDetailPayload {
    pub item: RemoteBotItemSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<BotItemEventRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum RemoteMcpServerScope {
    Global,
    Workspace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum RemoteMcpTransportKind {
    Stdio,
    Http,
    Sse,
}

/// Redacted MCP server projection for remote clients (never exposes plaintext env or header secrets).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteMcpServerSummary {
    pub id: McpServerId,
    pub name: String,
    pub scope: RemoteMcpServerScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
    pub transport: RemoteMcpTransportKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub secret_entry_count: u32,
    pub enabled: bool,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteWorkbenchDiagnosticsPayload {
    pub host_id: DeviceId,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub protocol_version: u32,
    pub workspace_count: u32,
    pub active_chat_count: u32,
    pub total_chat_count: u32,
    pub provider_count: u32,
    pub mcp_server_count: u32,
    pub bot_count: u32,
    pub paired_device_count: u32,
    pub connected_device_count: u32,
    pub search_backfill_pending: bool,
    pub collected_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemotePairedPeerSummary {
    pub device_id: DeviceId,
    pub device_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub scopes: RemoteCapabilityScopes,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_path: Option<RemoteConnectionPath>,
    pub paired_at_ms: u64,
    pub last_seen_at_ms: u64,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<BotId>,
    pub phase: ChatPhase,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<RemoteFeedBlocker>,
}

impl RemoteChatSummary {
    pub fn display_title(&self) -> &str {
        effective_chat_title(self.custom_title.as_deref(), &self.title).unwrap_or("Untitled chat")
    }

    pub fn has_content(&self) -> bool {
        self.last_activity_at_ms.is_some()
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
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

impl RemoteFeedBlocker {
    #[inline(never)]
    fn from_json_map(mut map: Map<String, Value>) -> Result<Self, serde_json::Error> {
        let kind = take_tag(&mut map, "kind")?;

        match kind.as_str() {
            "permission" => Ok(Self::Permission {
                request_id: take_req_string(&mut map, "requestId")?,
                tool_name: take_req_string(&mut map, "toolName")?,
                title: take_req_string(&mut map, "title")?,
                options: take_req(&mut map, "options")?,
            }),
            "question" => Ok(Self::Question {
                request_id: take_req_string(&mut map, "requestId")?,
                title: take_req_string(&mut map, "title")?,
            }),
            "url_elicitation" => Ok(Self::UrlElicitation {
                request_id: take_req_string(&mut map, "requestId")?,
                display_host: take_req_string(&mut map, "displayHost")?,
                message: take_req_string(&mut map, "message")?,
            }),
            "artifact_review" => Ok(Self::ArtifactReview {
                artifact_id: take_req_string(&mut map, "artifactId")?,
                title: take_req_string(&mut map, "title")?,
            }),
            other => Err(unknown_variant(
                other,
                &[
                    "permission",
                    "question",
                    "url_elicitation",
                    "artifact_review",
                ],
            )),
        }
    }
}

impl<'de> Deserialize<'de> for RemoteFeedBlocker {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_map(deserializer, Self::from_json_map)
    }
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

/// Lightweight remote projection of one persistent Bot for mobile and web clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotSummary {
    pub bot_id: BotId,
    pub name: String,
    pub slug: String,
    pub workspace_id: WorkspaceId,
    pub provider_id: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_level_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_emoji: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_chat_id: Option<ChatId>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specialty_preview: Option<String>,
    #[serde(default)]
    pub needs_you_count: u32,
    #[serde(default)]
    pub active_run_count: u32,
    pub updated_at_ms: u64,
}

impl From<&BotSummary> for RemoteBotSummary {
    fn from(summary: &BotSummary) -> Self {
        Self {
            bot_id: summary.bot.id.clone(),
            name: summary.bot.name.clone(),
            slug: summary.bot.slug.clone(),
            workspace_id: summary.bot.workspace_id.clone(),
            provider_id: summary.bot.provider_id.clone(),
            model_override: summary.bot.model_override.clone(),
            thought_level_override: summary.bot.thought_level_override.clone(),
            permission_mode: summary.bot.permission_mode.clone(),
            avatar_emoji: summary.bot.avatar_emoji.clone(),
            avatar_color: summary.bot.avatar_color.clone(),
            home_chat_id: summary.bot.home_chat_id.clone(),
            paused: summary.bot.paused,
            specialty_preview: summary.specialty_preview.clone(),
            needs_you_count: summary.needs_you_count,
            active_run_count: summary.active_run_count,
            updated_at_ms: summary.bot.updated_at_ms,
        }
    }
}

/// Lightweight remote projection of a Bot work item for mobile and web detail sheets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotItemSummary {
    pub item_id: BotItemId,
    pub bot_id: BotId,
    pub number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_chat_id: Option<ChatId>,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub done_means: String,
    pub status: BotItemStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<BotItemQuestion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<BotItemLink>,
    pub version: u64,
    pub last_activity_at_ms: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detail_omitted: bool,
}

impl RemoteBotItemSummary {
    /// Builds an L1 summary omitting large free-form descriptions, completion criteria, and links.
    pub fn to_l1_summary(item: &BotItemRecord) -> Self {
        let detail_omitted =
            !item.description.is_empty() || !item.done_means.is_empty() || !item.links.is_empty();

        Self {
            item_id: item.id.clone(),
            bot_id: item.bot_id.clone(),
            number: item.number,
            origin_chat_id: item.origin_chat_id.clone(),
            title: item.title.clone(),
            description: String::new(),
            done_means: String::new(),
            status: item.status,
            wait_note: item.wait_note.clone(),
            question: item.question.clone(),
            links: Vec::new(),
            version: item.version,
            last_activity_at_ms: item.last_activity_at_ms,
            created_at_ms: item.created_at_ms,
            updated_at_ms: item.updated_at_ms,
            detail_omitted,
        }
    }
}

impl From<&BotItemRecord> for RemoteBotItemSummary {
    fn from(item: &BotItemRecord) -> Self {
        Self {
            item_id: item.id.clone(),
            bot_id: item.bot_id.clone(),
            number: item.number,
            origin_chat_id: item.origin_chat_id.clone(),
            title: item.title.clone(),
            description: item.description.clone(),
            done_means: item.done_means.clone(),
            status: item.status,
            wait_note: item.wait_note.clone(),
            question: item.question.clone(),
            links: item.links.clone(),
            version: item.version,
            last_activity_at_ms: item.last_activity_at_ms,
            created_at_ms: item.created_at_ms,
            updated_at_ms: item.updated_at_ms,
            detail_omitted: false,
        }
    }
}

/// Lightweight remote projection of a Bot scheduled automation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotAutomationSummary {
    pub automation_id: BotAutomationId,
    pub bot_id: BotId,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt: String,
    pub schedule: BotAutomationSchedule,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default)]
    pub target_mode: BotAutomationTargetMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precheck: Option<BotAutomationPrecheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<BotAutomationPipeline>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub once: bool,
    #[serde(default)]
    pub missed_run_grace_ms: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_precheck: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_pipeline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at_ms: Option<u64>,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detail_omitted: bool,
}

impl RemoteBotAutomationSummary {
    /// Builds an L1 summary omitting prompt, precheck script, and pipeline configuration bodies.
    pub fn to_l1_summary(auto: &BotAutomationRecord) -> Self {
        let detail_omitted =
            !auto.prompt.is_empty() || auto.precheck.is_some() || auto.pipeline.is_some();

        Self {
            automation_id: auto.id.clone(),
            bot_id: auto.bot_id.clone(),
            name: auto.name.clone(),
            prompt: String::new(),
            schedule: auto.schedule.clone(),
            timezone: auto.timezone.clone(),
            target_mode: auto.target_mode.clone(),
            precheck: None,
            pipeline: None,
            enabled: auto.enabled,
            once: auto.once,
            missed_run_grace_ms: auto.missed_run_grace_ms,
            has_precheck: auto.precheck.is_some(),
            has_pipeline: auto.pipeline.is_some(),
            next_run_at_ms: auto.next_run_at_ms,
            last_run_at_ms: auto.last_run_at_ms,
            updated_at_ms: auto.updated_at_ms,
            detail_omitted,
        }
    }
}

impl From<&BotAutomationRecord> for RemoteBotAutomationSummary {
    fn from(auto: &BotAutomationRecord) -> Self {
        Self {
            automation_id: auto.id.clone(),
            bot_id: auto.bot_id.clone(),
            name: auto.name.clone(),
            prompt: auto.prompt.clone(),
            schedule: auto.schedule.clone(),
            timezone: auto.timezone.clone(),
            target_mode: auto.target_mode.clone(),
            precheck: auto.precheck.clone(),
            pipeline: auto.pipeline.clone(),
            enabled: auto.enabled,
            once: auto.once,
            missed_run_grace_ms: auto.missed_run_grace_ms,
            has_precheck: auto.precheck.is_some(),
            has_pipeline: auto.pipeline.is_some(),
            next_run_at_ms: auto.next_run_at_ms,
            last_run_at_ms: auto.last_run_at_ms,
            updated_at_ms: auto.updated_at_ms,
            detail_omitted: false,
        }
    }
}

/// Lightweight remote projection of one Bot automation execution record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotAutomationRunSummary {
    pub run_id: BotAutomationRunId,
    pub automation_id: BotAutomationId,
    pub bot_id: BotId,
    pub trigger_type: BotAutomationTriggerType,
    pub status: BotAutomationRunStatus,
    pub scheduled_for_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<ChatId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precheck: Option<BotAutomationPrecheckResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub item_runs: Vec<BotPipelineItemRun>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub item_run_count: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub script_error_count: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub detail_omitted: bool,
}

fn preview_opt_text(raw: Option<&str>, max_bytes: usize) -> (Option<String>, bool) {
    let Some(text) = raw else {
        return (None, false);
    };

    let preview = truncate_utf8_bytes(text, max_bytes);

    (Some(preview.to_string()), preview.len() < text.len())
}

impl RemoteBotAutomationRunSummary {
    /// Builds an L1 run summary omitting per-item runs, full precheck output, and script error lists.
    pub fn to_l1_summary(run: &BotAutomationRunRecord) -> Self {
        let (summary_text, summary_trimmed) = preview_opt_text(run.summary_text.as_deref(), 200);
        let (error_text, error_trimmed) = preview_opt_text(run.error_text.as_deref(), 200);

        let detail_omitted = run.precheck.is_some()
            || !run.item_runs.is_empty()
            || !run.script_errors.is_empty()
            || summary_trimmed
            || error_trimmed;

        Self {
            run_id: run.id.clone(),
            automation_id: run.automation_id.clone(),
            bot_id: run.bot_id.clone(),
            trigger_type: run.trigger_type,
            status: run.status,
            scheduled_for_ms: run.scheduled_for_ms,
            started_at_ms: run.started_at_ms,
            finished_at_ms: run.finished_at_ms,
            chat_id: run.chat_id.clone(),
            precheck: None,
            item_runs: Vec::new(),
            script_errors: Vec::new(),
            summary_text,
            error_text,
            created_at_ms: run.created_at_ms,
            item_run_count: run.item_runs.len() as u32,
            script_error_count: run.script_errors.len() as u32,
            detail_omitted,
        }
    }
}

impl From<&BotAutomationRunRecord> for RemoteBotAutomationRunSummary {
    fn from(run: &BotAutomationRunRecord) -> Self {
        Self {
            run_id: run.id.clone(),
            automation_id: run.automation_id.clone(),
            bot_id: run.bot_id.clone(),
            trigger_type: run.trigger_type,
            status: run.status,
            scheduled_for_ms: run.scheduled_for_ms,
            started_at_ms: run.started_at_ms,
            finished_at_ms: run.finished_at_ms,
            chat_id: run.chat_id.clone(),
            precheck: run.precheck.clone(),
            item_runs: run.item_runs.clone(),
            script_errors: run.script_errors.clone(),
            summary_text: run.summary_text.clone(),
            error_text: run.error_text.clone(),
            created_at_ms: run.created_at_ms,
            item_run_count: run.item_runs.len() as u32,
            script_error_count: run.script_errors.len() as u32,
            detail_omitted: false,
        }
    }
}

/// Combined detail snapshot returned by `RemoteCommand::BotGetDetail`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBotDetailPayload {
    pub bot: RemoteBotSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<RemoteBotItemSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automations: Vec<RemoteBotAutomationSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_runs: Vec<RemoteBotAutomationRunSummary>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub total_items: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_more_items: bool,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub total_runs: u32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_more_runs: bool,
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
    pub chats: Vec<RemoteChatSummary>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_more_chats: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bots_enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bots: Vec<RemoteBotSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_cursor: Option<RemoteCatalogCursor>,
}

/// Incremental host catalog delta pushed on reconnect when the client sent `catalog_cursor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostDelta {
    pub host_id: DeviceId,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub protocol_version: u32,
    pub lan_addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspaces: Option<Vec<RemoteWorkspaceSummary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<Vec<RemoteProviderSummary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chats: Option<Vec<RemoteChatSummary>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub chats_full_replace: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_more_chats: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bots_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bots: Option<Vec<RemoteBotSummary>>,
    pub catalog_cursor: RemoteCatalogCursor,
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

#[derive(Clone, Debug, PartialEq, Serialize)]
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
    ProviderGetModels {
        #[serde(
            default,
            rename = "providerId",
            skip_serializing_if = "Option::is_none"
        )]
        provider_id: Option<ProviderId>,
    },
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
    ChatList {
        #[serde(
            default,
            rename = "workspaceId",
            skip_serializing_if = "Option::is_none"
        )]
        workspace_id: Option<WorkspaceId>,
        #[serde(default, rename = "includeClosed", skip_serializing_if = "is_false")]
        include_closed: bool,
        #[serde(default, rename = "includeArchived", skip_serializing_if = "is_false")]
        include_archived: bool,
        #[serde(
            default,
            rename = "beforeUpdatedAtMs",
            skip_serializing_if = "Option::is_none"
        )]
        before_updated_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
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
    ChatGetItemDetails {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "itemIds")]
        item_ids: Vec<TranscriptItemId>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<RemoteItemDetailField>,
    },
    ChatGetToolDiff {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "itemId")]
        item_id: TranscriptItemId,
        path: String,
        #[serde(default, rename = "includeFullTexts", skip_serializing_if = "is_false")]
        include_full_texts: bool,
    },
    ChatGetComposerMeta {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatDetach {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatOutline {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(
            default,
            rename = "beforeTurn",
            skip_serializing_if = "Option::is_none"
        )]
        before_turn: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    ChatRename {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        title: String,
    },
    ChatSetPinned {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        pinned: bool,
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
    SubagentGetItemDetails {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "subagentId")]
        subagent_id: SubagentId,
        #[serde(rename = "itemIds")]
        item_ids: Vec<TranscriptItemId>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<RemoteItemDetailField>,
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
        #[serde(default, rename = "tailBytes", skip_serializing_if = "Option::is_none")]
        tail_bytes: Option<u32>,
    },
    BackgroundTaskLoadOutput {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "taskId")]
        task_id: BackgroundTaskId,
        #[serde(rename = "beforeOffsetBytes")]
        before_offset_bytes: u64,
        #[serde(default, rename = "maxBytes", skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u32>,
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
    BotList,
    BotOpenHomeChat {
        #[serde(rename = "botId")]
        bot_id: BotId,
    },
    BotSetPaused {
        #[serde(rename = "botId")]
        bot_id: BotId,
        paused: bool,
    },
    BotGetDetail {
        #[serde(rename = "botId")]
        bot_id: BotId,
    },
    BotAnswerItem {
        #[serde(rename = "itemId")]
        item_id: BotItemId,
        #[serde(rename = "answerText")]
        answer_text: String,
        #[serde(
            default,
            rename = "expectedVersion",
            skip_serializing_if = "Option::is_none"
        )]
        expected_version: Option<u64>,
    },
    BotUpdateItemStatus {
        #[serde(rename = "itemId")]
        item_id: BotItemId,
        status: BotItemStatus,
        #[serde(
            default,
            rename = "expectedVersion",
            skip_serializing_if = "Option::is_none"
        )]
        expected_version: Option<u64>,
    },
    BotSetAutomationEnabled {
        #[serde(rename = "automationId")]
        automation_id: BotAutomationId,
        enabled: bool,
    },
    BotRunAutomationNow {
        #[serde(rename = "automationId")]
        automation_id: BotAutomationId,
    },
    BotCancelAutomationRun {
        #[serde(rename = "runId")]
        run_id: BotAutomationRunId,
    },
    PushRegister {
        registration: RemotePushRegistration,
    },
    PushUnregister,
    FsListDir {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(
            default,
            rename = "relativePath",
            skip_serializing_if = "Option::is_none"
        )]
        relative_path: Option<String>,
        #[serde(
            default,
            rename = "showHidden",
            skip_serializing_if = "Option::is_none"
        )]
        show_hidden: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    FsStat {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(rename = "relativePath")]
        relative_path: String,
    },
    FsReadText {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(rename = "relativePath")]
        relative_path: String,
        #[serde(default, rename = "maxBytes", skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u32>,
        #[serde(
            default,
            rename = "offsetBytes",
            skip_serializing_if = "Option::is_none"
        )]
        offset_bytes: Option<u64>,
    },
    FsWriteText {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(rename = "relativePath")]
        relative_path: String,
        content: String,
        #[serde(
            default,
            rename = "expectedSha256",
            skip_serializing_if = "Option::is_none"
        )]
        expected_sha256: Option<String>,
    },
    FsMkdir {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(rename = "relativePath")]
        relative_path: String,
    },
    FsRename {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(rename = "fromPath")]
        from_path: String,
        #[serde(rename = "toPath")]
        to_path: String,
    },
    FsDelete {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(rename = "relativePath")]
        relative_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permanent: Option<bool>,
    },
    FileTransferOpen {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(rename = "relativePath")]
        relative_path: String,
        direction: RemoteFileTransferDirection,
        #[serde(
            default,
            rename = "byteLength",
            skip_serializing_if = "Option::is_none"
        )]
        byte_length: Option<u64>,
        #[serde(
            default,
            rename = "expectedSha256",
            skip_serializing_if = "Option::is_none"
        )]
        expected_sha256: Option<String>,
    },
    WorkspaceGitStatus {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        #[serde(
            default,
            rename = "includeNumstat",
            skip_serializing_if = "Option::is_none"
        )]
        include_numstat: Option<bool>,
    },
    WorkspaceGitDiff {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        staged: Option<bool>,
        #[serde(default, rename = "maxBytes", skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u32>,
        #[serde(
            default,
            rename = "offsetBytes",
            skip_serializing_if = "Option::is_none"
        )]
        offset_bytes: Option<u64>,
    },
    WorkspaceGitBranches {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
    },
    WorkspaceGitAction {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        action: RemoteGitActionKind,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    SideChatList {
        #[serde(rename = "parentChatId")]
        parent_chat_id: ChatId,
    },
    SideChatCreate {
        #[serde(rename = "parentChatId")]
        parent_chat_id: ChatId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    SideChatPromote {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    SideChatDelete {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    ChatsSearch {
        query: String,
        #[serde(
            default,
            rename = "workspaceId",
            skip_serializing_if = "Option::is_none"
        )]
        workspace_id: Option<WorkspaceId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    WorkspaceAdd {
        name: String,
        #[serde(rename = "rootPath")]
        root_path: String,
        #[serde(
            default,
            rename = "defaultProviderId",
            skip_serializing_if = "Option::is_none"
        )]
        default_provider_id: Option<ProviderId>,
    },
    WorkspaceUpdate {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(
            default,
            rename = "defaultProviderId",
            skip_serializing_if = "Option::is_none"
        )]
        default_provider_id: Option<ProviderId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pinned: Option<bool>,
    },
    WorkspaceRemove {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(default, rename = "keepData", skip_serializing_if = "Option::is_none")]
        keep_data: Option<bool>,
    },
    WorkspaceHibernateAll {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
    },
    WorkspaceCloseTabs {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(
            default,
            rename = "keepChatId",
            skip_serializing_if = "Option::is_none"
        )]
        keep_chat_id: Option<ChatId>,
    },
    WorkspaceListRemoved,
    WorkspaceRestore {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
    },
    WorkspaceTrustList {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
    },
    WorkspaceTrustApprove {
        #[serde(rename = "workspaceId")]
        workspace_id: WorkspaceId,
        #[serde(rename = "targetKey")]
        target_key: String,
        #[serde(
            default,
            rename = "latestHash",
            skip_serializing_if = "Option::is_none"
        )]
        latest_hash: Option<String>,
        #[serde(
            default,
            rename = "alwaysTrust",
            skip_serializing_if = "Option::is_none"
        )]
        always_trust: Option<bool>,
        #[serde(
            default,
            rename = "approvedFiles",
            skip_serializing_if = "Vec::is_empty"
        )]
        approved_files: Vec<String>,
    },
    BotCreate {
        name: String,
        #[serde(rename = "providerId")]
        provider_id: ProviderId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(
            default,
            rename = "modelOverride",
            skip_serializing_if = "Option::is_none"
        )]
        model_override: Option<String>,
        #[serde(
            default,
            rename = "thoughtLevelOverride",
            skip_serializing_if = "Option::is_none"
        )]
        thought_level_override: Option<String>,
        #[serde(
            default,
            rename = "permissionMode",
            skip_serializing_if = "Option::is_none"
        )]
        permission_mode: Option<String>,
        #[serde(
            default,
            rename = "avatarEmoji",
            skip_serializing_if = "Option::is_none"
        )]
        avatar_emoji: Option<String>,
        #[serde(
            default,
            rename = "avatarColor",
            skip_serializing_if = "Option::is_none"
        )]
        avatar_color: Option<String>,
    },
    BotUpdate {
        #[serde(rename = "botId")]
        bot_id: BotId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paused: Option<bool>,
        #[serde(
            default,
            rename = "providerId",
            skip_serializing_if = "Option::is_none"
        )]
        provider_id: Option<ProviderId>,
        #[serde(
            default,
            rename = "modelOverride",
            skip_serializing_if = "Option::is_none"
        )]
        model_override: Option<String>,
        #[serde(
            default,
            rename = "thoughtLevelOverride",
            skip_serializing_if = "Option::is_none"
        )]
        thought_level_override: Option<String>,
        #[serde(
            default,
            rename = "permissionMode",
            skip_serializing_if = "Option::is_none"
        )]
        permission_mode: Option<String>,
        #[serde(
            default,
            rename = "avatarEmoji",
            skip_serializing_if = "Option::is_none"
        )]
        avatar_emoji: Option<String>,
        #[serde(
            default,
            rename = "avatarColor",
            skip_serializing_if = "Option::is_none"
        )]
        avatar_color: Option<String>,
    },
    BotDelete {
        #[serde(rename = "botId")]
        bot_id: BotId,
        #[serde(
            default,
            rename = "removeHomeDir",
            skip_serializing_if = "Option::is_none"
        )]
        remove_home_dir: Option<bool>,
    },
    BotCreateItem {
        #[serde(rename = "botId")]
        bot_id: BotId,
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
        #[serde(
            default,
            rename = "doneMeans",
            skip_serializing_if = "String::is_empty"
        )]
        done_means: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<BotItemStatus>,
        #[serde(
            default,
            rename = "originChatId",
            skip_serializing_if = "Option::is_none"
        )]
        origin_chat_id: Option<ChatId>,
    },
    BotGetItemDetail {
        #[serde(rename = "itemId")]
        item_id: BotItemId,
    },
    BotListItems {
        #[serde(rename = "botId")]
        bot_id: BotId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<BotItemStatus>,
        #[serde(
            default,
            rename = "beforeUpdatedAtMs",
            skip_serializing_if = "Option::is_none"
        )]
        before_updated_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    BotGetAutomationDetail {
        #[serde(rename = "automationId")]
        automation_id: BotAutomationId,
    },
    BotGetRunDetail {
        #[serde(rename = "runId")]
        run_id: BotAutomationRunId,
    },
    BotListRuns {
        #[serde(rename = "botId")]
        bot_id: BotId,
        #[serde(
            default,
            rename = "automationId",
            skip_serializing_if = "Option::is_none"
        )]
        automation_id: Option<BotAutomationId>,
        #[serde(
            default,
            rename = "beforeCreatedAtMs",
            skip_serializing_if = "Option::is_none"
        )]
        before_created_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    BotGetFilesMeta {
        #[serde(rename = "botId")]
        bot_id: BotId,
    },
    BotReadFile {
        #[serde(rename = "botId")]
        bot_id: BotId,
        file: RemoteBotFileKind,
        #[serde(
            default,
            rename = "offsetBytes",
            skip_serializing_if = "Option::is_none"
        )]
        offset_bytes: Option<u64>,
        #[serde(default, rename = "maxBytes", skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u32>,
    },
    BotListMemoryHistory {
        #[serde(rename = "botId")]
        bot_id: BotId,
        #[serde(default, rename = "beforeId", skip_serializing_if = "Option::is_none")]
        before_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    BotGetMemoryHistoryDetail {
        #[serde(rename = "botId")]
        bot_id: BotId,
        #[serde(rename = "historyId")]
        history_id: i64,
    },
    BotWriteFile {
        #[serde(rename = "botId")]
        bot_id: BotId,
        file: RemoteBotFileKind,
        content: String,
    },
    BotUndoMemoryHistory {
        #[serde(rename = "botId")]
        bot_id: BotId,
        #[serde(rename = "historyId")]
        history_id: i64,
    },
    BotAutomationUpsert {
        #[serde(
            default,
            rename = "automationId",
            skip_serializing_if = "Option::is_none"
        )]
        automation_id: Option<BotAutomationId>,
        #[serde(rename = "botId")]
        bot_id: BotId,
        name: String,
        prompt: String,
        schedule: BotAutomationSchedule,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        #[serde(
            default,
            rename = "targetMode",
            skip_serializing_if = "Option::is_none"
        )]
        target_mode: Option<BotAutomationTargetMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precheck: Option<BotAutomationPrecheck>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pipeline: Option<BotAutomationPipeline>,
        #[serde(default, rename = "clearPrecheck", skip_serializing_if = "is_false")]
        clear_precheck: bool,
        #[serde(default, rename = "clearPipeline", skip_serializing_if = "is_false")]
        clear_pipeline: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(
            default,
            rename = "missedRunGraceMs",
            skip_serializing_if = "Option::is_none"
        )]
        missed_run_grace_ms: Option<u64>,
    },
    BotAutomationDelete {
        #[serde(rename = "automationId")]
        automation_id: BotAutomationId,
    },
    BotDryRunAutomationScript {
        #[serde(rename = "botId")]
        bot_id: BotId,
        precheck: BotAutomationPrecheck,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pipeline: Option<BotAutomationPipeline>,
    },
    ProviderSetEnabled {
        #[serde(rename = "providerId")]
        provider_id: ProviderId,
        enabled: bool,
    },
    ProviderProbe {
        #[serde(rename = "providerId")]
        provider_id: ProviderId,
    },
    McpServerList {
        #[serde(
            default,
            rename = "workspaceId",
            skip_serializing_if = "Option::is_none"
        )]
        workspace_id: Option<WorkspaceId>,
    },
    McpServerUpsert {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<McpServerId>,
        name: String,
        scope: RemoteMcpServerScope,
        #[serde(
            default,
            rename = "workspaceId",
            skip_serializing_if = "Option::is_none"
        )]
        workspace_id: Option<WorkspaceId>,
        transport: RemoteMcpTransportKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },
    McpServerDelete {
        #[serde(rename = "serverId")]
        server_id: McpServerId,
    },
    WorkbenchDiagnostics,
    RemotePeersList,
    RemotePeerSetScopes {
        #[serde(rename = "deviceId")]
        device_id: DeviceId,
        scopes: RemoteCapabilityScopes,
    },
    RemotePeerRevoke {
        #[serde(rename = "deviceId")]
        device_id: DeviceId,
    },
}

impl RemoteCommand {
    /// Returns the capability scope required to execute this command, or `None` for read-only
    /// inspection, live stream attachment, and per-device push lifecycle commands.
    pub const fn required_scope(&self) -> Option<RemoteCapabilityScope> {
        match self {
            Self::Ping
            | Self::HostInfo
            | Self::WorkspaceList
            | Self::ProviderList
            | Self::ProviderGetModels { .. }
            | Self::ProviderGetQuotas
            | Self::ProviderRefreshQuota { .. }
            | Self::ChatList { .. }
            | Self::ChatLoad { .. }
            | Self::ChatGetCachedView { .. }
            | Self::ChatAttach { .. }
            | Self::ChatLoadPage { .. }
            | Self::ChatGetItemDetails { .. }
            | Self::ChatGetToolDiff { .. }
            | Self::ChatGetComposerMeta { .. }
            | Self::ChatDetach { .. }
            | Self::ChatOutline { .. }
            | Self::SubagentAttach { .. }
            | Self::SubagentLoadPage { .. }
            | Self::SubagentGetItemDetails { .. }
            | Self::SubagentDetach { .. }
            | Self::BackgroundTaskAttach { .. }
            | Self::BackgroundTaskLoadOutput { .. }
            | Self::BackgroundTaskDetach { .. }
            | Self::BlobGet { .. }
            | Self::HtmlRenderGet { .. }
            | Self::BotList
            | Self::BotGetDetail { .. }
            | Self::BotGetItemDetail { .. }
            | Self::BotListItems { .. }
            | Self::BotGetAutomationDetail { .. }
            | Self::BotGetRunDetail { .. }
            | Self::BotListRuns { .. }
            | Self::BotGetFilesMeta { .. }
            | Self::BotReadFile { .. }
            | Self::BotListMemoryHistory { .. }
            | Self::BotGetMemoryHistoryDetail { .. }
            | Self::SideChatList { .. }
            | Self::ChatsSearch { .. }
            | Self::WorkspaceListRemoved
            | Self::WorkspaceTrustList { .. }
            | Self::McpServerList { .. }
            | Self::WorkbenchDiagnostics
            | Self::RemotePeersList
            | Self::PushRegister { .. }
            | Self::PushUnregister => None,

            Self::WorkspaceSearchFiles { .. }
            | Self::FsListDir { .. }
            | Self::FsStat { .. }
            | Self::FsReadText { .. }
            | Self::FileTransferOpen {
                direction: RemoteFileTransferDirection::Download,
                ..
            }
            | Self::WorkspaceGitStatus { .. }
            | Self::WorkspaceGitDiff { .. }
            | Self::WorkspaceGitBranches { .. } => Some(RemoteCapabilityScope::WorkspaceFsRead),
            Self::FsWriteText { .. }
            | Self::FsMkdir { .. }
            | Self::FsRename { .. }
            | Self::FsDelete { .. }
            | Self::FileTransferOpen {
                direction: RemoteFileTransferDirection::Upload,
                ..
            }
            | Self::WorkspaceGitAction { .. } => Some(RemoteCapabilityScope::WorkspaceFsWrite),
            Self::HostRename { .. }
            | Self::WorkspaceAdd { .. }
            | Self::WorkspaceUpdate { .. }
            | Self::WorkspaceRemove { .. }
            | Self::WorkspaceRestore { .. }
            | Self::WorkspaceTrustApprove { .. }
            | Self::ProviderSetEnabled { .. }
            | Self::ProviderProbe { .. }
            | Self::McpServerUpsert { .. }
            | Self::McpServerDelete { .. }
            | Self::RemotePeerSetScopes { .. }
            | Self::RemotePeerRevoke { .. } => Some(RemoteCapabilityScope::WorkbenchAdmin),

            Self::ChatCreate { .. }
            | Self::ChatRename { .. }
            | Self::ChatSetPinned { .. }
            | Self::ChatHibernate { .. }
            | Self::ChatClose { .. }
            | Self::ChatArchive { .. }
            | Self::ChatUnarchive { .. }
            | Self::ChatDelete { .. }
            | Self::ChatFork { .. }
            | Self::ChatRewind { .. }
            | Self::ChatMarkRead { .. }
            | Self::WorkspaceHibernateAll { .. }
            | Self::WorkspaceCloseTabs { .. }
            | Self::SideChatCreate { .. }
            | Self::SideChatPromote { .. }
            | Self::SideChatDelete { .. }
            | Self::PromptSubmit { .. }
            | Self::TurnCancel { .. }
            | Self::QueueSteer { .. }
            | Self::QueueRemove { .. }
            | Self::QueueUpdate { .. }
            | Self::QueueReorder { .. }
            | Self::QueueSetEditing { .. }
            | Self::QueuePause { .. }
            | Self::QueueResume { .. }
            | Self::QueueClear { .. }
            | Self::ConfigSet { .. }
            | Self::ModeSet { .. }
            | Self::DraftSet { .. }
            | Self::PermissionRespond { .. }
            | Self::QuestionRespond { .. }
            | Self::UrlElicitationRespond { .. }
            | Self::ArtifactReview { .. }
            | Self::SubagentStop { .. }
            | Self::BackgroundTaskStop { .. }
            | Self::BlobPutInit { .. } => Some(RemoteCapabilityScope::ChatControl),

            Self::BotOpenHomeChat { .. }
            | Self::BotSetPaused { .. }
            | Self::BotAnswerItem { .. }
            | Self::BotUpdateItemStatus { .. }
            | Self::BotSetAutomationEnabled { .. }
            | Self::BotRunAutomationNow { .. }
            | Self::BotCancelAutomationRun { .. }
            | Self::BotCreate { .. }
            | Self::BotUpdate { .. }
            | Self::BotDelete { .. }
            | Self::BotCreateItem { .. }
            | Self::BotWriteFile { .. }
            | Self::BotUndoMemoryHistory { .. }
            | Self::BotAutomationUpsert { .. }
            | Self::BotAutomationDelete { .. }
            | Self::BotDryRunAutomationScript { .. } => Some(RemoteCapabilityScope::BotControl),
        }
    }

    #[inline(never)]
    fn from_json_map(mut map: Map<String, Value>) -> Result<Self, serde_json::Error> {
        let op = take_tag(&mut map, "op")?;

        match op.as_str() {
            "ping" => Ok(Self::Ping),
            "host_info" => Ok(Self::HostInfo),
            "host_rename" => Ok(Self::HostRename {
                name: take_req_string(&mut map, "name")?,
            }),
            "workspace_list" => Ok(Self::WorkspaceList),
            "workspace_search_files" => Ok(Self::WorkspaceSearchFiles {
                workspace_id: take_req(&mut map, "workspaceId")?,
                query: take_req_string(&mut map, "query")?,
                limit: take_opt(&mut map, "limit")?,
            }),
            "provider_list" => Ok(Self::ProviderList),
            "provider_get_models" => Ok(Self::ProviderGetModels {
                provider_id: take_opt(&mut map, "providerId")?,
            }),
            "provider_get_quotas" => Ok(Self::ProviderGetQuotas),
            "provider_refresh_quota" => Ok(Self::ProviderRefreshQuota {
                provider_id: take_opt(&mut map, "providerId")?,
                force: take_default(&mut map, "force")?,
            }),
            "chat_list" => Ok(Self::ChatList {
                workspace_id: take_opt(&mut map, "workspaceId")?,
                include_closed: take_default(&mut map, "includeClosed")?,
                include_archived: take_default(&mut map, "includeArchived")?,
                before_updated_at_ms: take_opt(&mut map, "beforeUpdatedAtMs")?,
                limit: take_opt(&mut map, "limit")?,
            }),
            "chat_create" => Ok(Self::ChatCreate {
                workspace_id: take_req(&mut map, "workspaceId")?,
                provider_id: take_req(&mut map, "providerId")?,
                title: take_opt(&mut map, "title")?,
            }),
            "chat_load" => Ok(Self::ChatLoad {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "chat_get_cached_view" => Ok(Self::ChatGetCachedView {
                chat_id: take_req(&mut map, "chatId")?,
                page_size: take_opt(&mut map, "pageSize")?,
            }),
            "chat_attach" => Ok(Self::ChatAttach {
                chat_id: take_req(&mut map, "chatId")?,
                since_revision: take_opt(&mut map, "sinceRevision")?,
                page_size: take_opt(&mut map, "pageSize")?,
            }),
            "chat_load_page" => Ok(Self::ChatLoadPage {
                chat_id: take_req(&mut map, "chatId")?,
                before_index: take_req(&mut map, "beforeIndex")?,
                page_size: take_opt(&mut map, "pageSize")?,
            }),
            "chat_get_item_details" => Ok(Self::ChatGetItemDetails {
                chat_id: take_req(&mut map, "chatId")?,
                item_ids: take_req(&mut map, "itemIds")?,
                fields: take_default(&mut map, "fields")?,
            }),
            "chat_get_tool_diff" => Ok(Self::ChatGetToolDiff {
                chat_id: take_req(&mut map, "chatId")?,
                item_id: take_req(&mut map, "itemId")?,
                path: take_req_string(&mut map, "path")?,
                include_full_texts: take_default(&mut map, "includeFullTexts")?,
            }),
            "chat_get_composer_meta" => Ok(Self::ChatGetComposerMeta {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "chat_detach" => Ok(Self::ChatDetach {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "chat_outline" => Ok(Self::ChatOutline {
                chat_id: take_req(&mut map, "chatId")?,
                before_turn: take_opt(&mut map, "beforeTurn")?,
                limit: take_opt(&mut map, "limit")?,
            }),
            "chat_rename" => Ok(Self::ChatRename {
                chat_id: take_req(&mut map, "chatId")?,
                title: take_req_string(&mut map, "title")?,
            }),
            "chat_set_pinned" => Ok(Self::ChatSetPinned {
                chat_id: take_req(&mut map, "chatId")?,
                pinned: take_req(&mut map, "pinned")?,
            }),
            "chat_hibernate" => Ok(Self::ChatHibernate {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "chat_close" => Ok(Self::ChatClose {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "chat_archive" => Ok(Self::ChatArchive {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "chat_unarchive" => Ok(Self::ChatUnarchive {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "chat_delete" => Ok(Self::ChatDelete {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "chat_fork" => Ok(Self::ChatFork {
                chat_id: take_req(&mut map, "chatId")?,
                target_turn: take_opt(&mut map, "targetTurn")?,
            }),
            "chat_rewind" => Ok(Self::ChatRewind {
                chat_id: take_req(&mut map, "chatId")?,
                target_turn: take_req(&mut map, "targetTurn")?,
                scope: take_req(&mut map, "scope")?,
            }),
            "chat_mark_read" => Ok(Self::ChatMarkRead {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "prompt_submit" => Ok(Self::PromptSubmit {
                chat_id: take_req(&mut map, "chatId")?,
                text: take_req_string(&mut map, "text")?,
                attachments: take_default(&mut map, "attachments")?,
                references: take_default(&mut map, "references")?,
                intent: take_default(&mut map, "intent")?,
            }),
            "turn_cancel" => Ok(Self::TurnCancel {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "queue_steer" => Ok(Self::QueueSteer {
                chat_id: take_req(&mut map, "chatId")?,
                item_id: take_req_string(&mut map, "itemId")?,
            }),
            "queue_remove" => Ok(Self::QueueRemove {
                chat_id: take_req(&mut map, "chatId")?,
                item_id: take_req_string(&mut map, "itemId")?,
            }),
            "queue_update" => Ok(Self::QueueUpdate {
                chat_id: take_req(&mut map, "chatId")?,
                item_id: take_req_string(&mut map, "itemId")?,
                text: take_req_string(&mut map, "text")?,
            }),
            "queue_reorder" => Ok(Self::QueueReorder {
                chat_id: take_req(&mut map, "chatId")?,
                item_id: take_req_string(&mut map, "itemId")?,
                target_index: take_req(&mut map, "targetIndex")?,
            }),
            "queue_set_editing" => Ok(Self::QueueSetEditing {
                chat_id: take_req(&mut map, "chatId")?,
                item_id: take_opt(&mut map, "itemId")?,
            }),
            "queue_pause" => Ok(Self::QueuePause {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "queue_resume" => Ok(Self::QueueResume {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "queue_clear" => Ok(Self::QueueClear {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "config_set" => Ok(Self::ConfigSet {
                chat_id: take_req(&mut map, "chatId")?,
                config_id: take_req_string(&mut map, "configId")?,
                value: take_req_string(&mut map, "value")?,
            }),
            "mode_set" => Ok(Self::ModeSet {
                chat_id: take_req(&mut map, "chatId")?,
                mode_id: take_req_string(&mut map, "modeId")?,
            }),
            "draft_set" => Ok(Self::DraftSet {
                chat_id: take_req(&mut map, "chatId")?,
                text: take_req_string(&mut map, "text")?,
                attachments: take_default(&mut map, "attachments")?,
                references: take_default(&mut map, "references")?,
            }),
            "permission_respond" => Ok(Self::PermissionRespond {
                chat_id: take_req(&mut map, "chatId")?,
                request_id: take_req_string(&mut map, "requestId")?,
                option_id: take_opt(&mut map, "optionId")?,
            }),
            "question_respond" => Ok(Self::QuestionRespond {
                chat_id: take_req(&mut map, "chatId")?,
                request_id: take_req_string(&mut map, "requestId")?,
                answers: take_opt(&mut map, "answers")?,
            }),
            "url_elicitation_respond" => Ok(Self::UrlElicitationRespond {
                chat_id: take_req(&mut map, "chatId")?,
                request_id: take_req_string(&mut map, "requestId")?,
                action: take_req(&mut map, "action")?,
            }),
            "artifact_review" => Ok(Self::ArtifactReview {
                chat_id: take_req(&mut map, "chatId")?,
                artifact_id: take_req_string(&mut map, "artifactId")?,
                action: take_req(&mut map, "action")?,
            }),
            "subagent_attach" => Ok(Self::SubagentAttach {
                chat_id: take_req(&mut map, "chatId")?,
                subagent_id: take_req(&mut map, "subagentId")?,
                page_size: take_opt(&mut map, "pageSize")?,
            }),
            "subagent_load_page" => Ok(Self::SubagentLoadPage {
                chat_id: take_req(&mut map, "chatId")?,
                subagent_id: take_req(&mut map, "subagentId")?,
                before_index: take_req(&mut map, "beforeIndex")?,
                page_size: take_opt(&mut map, "pageSize")?,
            }),
            "subagent_get_item_details" => Ok(Self::SubagentGetItemDetails {
                chat_id: take_req(&mut map, "chatId")?,
                subagent_id: take_req(&mut map, "subagentId")?,
                item_ids: take_req(&mut map, "itemIds")?,
                fields: take_default(&mut map, "fields")?,
            }),
            "subagent_detach" => Ok(Self::SubagentDetach {
                chat_id: take_req(&mut map, "chatId")?,
                subagent_id: take_req(&mut map, "subagentId")?,
            }),
            "subagent_stop" => Ok(Self::SubagentStop {
                chat_id: take_req(&mut map, "chatId")?,
                subagent_id: take_req(&mut map, "subagentId")?,
            }),
            "background_task_attach" => Ok(Self::BackgroundTaskAttach {
                chat_id: take_req(&mut map, "chatId")?,
                task_id: take_req(&mut map, "taskId")?,
                tail_bytes: take_opt(&mut map, "tailBytes")?,
            }),
            "background_task_load_output" => Ok(Self::BackgroundTaskLoadOutput {
                chat_id: take_req(&mut map, "chatId")?,
                task_id: take_req(&mut map, "taskId")?,
                before_offset_bytes: take_req(&mut map, "beforeOffsetBytes")?,
                max_bytes: take_opt(&mut map, "maxBytes")?,
            }),
            "background_task_detach" => Ok(Self::BackgroundTaskDetach {
                chat_id: take_req(&mut map, "chatId")?,
                task_id: take_req(&mut map, "taskId")?,
            }),
            "background_task_stop" => Ok(Self::BackgroundTaskStop {
                chat_id: take_req(&mut map, "chatId")?,
                task_id: take_req(&mut map, "taskId")?,
            }),
            "blob_put_init" => Ok(Self::BlobPutInit {
                media_type: take_req_string(&mut map, "mediaType")?,
                byte_length: take_req(&mut map, "byteLength")?,
                sha256: take_req_string(&mut map, "sha256")?,
            }),
            "blob_get" => Ok(Self::BlobGet {
                blob_id: take_req(&mut map, "blobId")?,
            }),
            "html_render_get" => Ok(Self::HtmlRenderGet {
                render_id: take_req(&mut map, "renderId")?,
            }),
            "bot_list" => Ok(Self::BotList),
            "bot_open_home_chat" => Ok(Self::BotOpenHomeChat {
                bot_id: take_req(&mut map, "botId")?,
            }),
            "bot_set_paused" => Ok(Self::BotSetPaused {
                bot_id: take_req(&mut map, "botId")?,
                paused: take_req(&mut map, "paused")?,
            }),
            "bot_get_detail" => Ok(Self::BotGetDetail {
                bot_id: take_req(&mut map, "botId")?,
            }),
            "bot_answer_item" => Ok(Self::BotAnswerItem {
                item_id: take_req(&mut map, "itemId")?,
                answer_text: take_req_string(&mut map, "answerText")?,
                expected_version: take_opt(&mut map, "expectedVersion")?,
            }),
            "bot_update_item_status" => Ok(Self::BotUpdateItemStatus {
                item_id: take_req(&mut map, "itemId")?,
                status: take_req(&mut map, "status")?,
                expected_version: take_opt(&mut map, "expectedVersion")?,
            }),
            "bot_set_automation_enabled" => Ok(Self::BotSetAutomationEnabled {
                automation_id: take_req(&mut map, "automationId")?,
                enabled: take_req(&mut map, "enabled")?,
            }),
            "bot_run_automation_now" => Ok(Self::BotRunAutomationNow {
                automation_id: take_req(&mut map, "automationId")?,
            }),
            "bot_cancel_automation_run" => Ok(Self::BotCancelAutomationRun {
                run_id: take_req(&mut map, "runId")?,
            }),
            "push_register" => Ok(Self::PushRegister {
                registration: take_req(&mut map, "registration")?,
            }),
            "push_unregister" => Ok(Self::PushUnregister),
            "fs_list_dir" => Ok(Self::FsListDir {
                workspace_id: take_req(&mut map, "workspaceId")?,
                relative_path: take_opt(&mut map, "relativePath")?,
                show_hidden: take_opt(&mut map, "showHidden")?,
                offset: take_opt(&mut map, "offset")?,
                limit: take_opt(&mut map, "limit")?,
            }),
            "fs_stat" => Ok(Self::FsStat {
                workspace_id: take_req(&mut map, "workspaceId")?,
                relative_path: take_req_string(&mut map, "relativePath")?,
            }),
            "fs_read_text" => Ok(Self::FsReadText {
                workspace_id: take_req(&mut map, "workspaceId")?,
                relative_path: take_req_string(&mut map, "relativePath")?,
                max_bytes: take_opt(&mut map, "maxBytes")?,
                offset_bytes: take_opt(&mut map, "offsetBytes")?,
            }),
            "fs_write_text" => Ok(Self::FsWriteText {
                workspace_id: take_req(&mut map, "workspaceId")?,
                relative_path: take_req_string(&mut map, "relativePath")?,
                content: take_req_string(&mut map, "content")?,
                expected_sha256: take_opt(&mut map, "expectedSha256")?,
            }),
            "fs_mkdir" => Ok(Self::FsMkdir {
                workspace_id: take_req(&mut map, "workspaceId")?,
                relative_path: take_req_string(&mut map, "relativePath")?,
            }),
            "fs_rename" => Ok(Self::FsRename {
                workspace_id: take_req(&mut map, "workspaceId")?,
                from_path: take_req_string(&mut map, "fromPath")?,
                to_path: take_req_string(&mut map, "toPath")?,
            }),
            "fs_delete" => Ok(Self::FsDelete {
                workspace_id: take_req(&mut map, "workspaceId")?,
                relative_path: take_req_string(&mut map, "relativePath")?,
                permanent: take_opt(&mut map, "permanent")?,
            }),
            "file_transfer_open" => Ok(Self::FileTransferOpen {
                workspace_id: take_req(&mut map, "workspaceId")?,
                relative_path: take_req_string(&mut map, "relativePath")?,
                direction: take_req(&mut map, "direction")?,
                byte_length: take_opt(&mut map, "byteLength")?,
                expected_sha256: take_opt(&mut map, "expectedSha256")?,
            }),
            "workspace_git_status" => Ok(Self::WorkspaceGitStatus {
                workspace_id: take_req(&mut map, "workspaceId")?,
                limit: take_opt(&mut map, "limit")?,
                include_numstat: take_opt(&mut map, "includeNumstat")?,
            }),
            "workspace_git_diff" => Ok(Self::WorkspaceGitDiff {
                workspace_id: take_req(&mut map, "workspaceId")?,
                path: take_opt(&mut map, "path")?,
                staged: take_opt(&mut map, "staged")?,
                max_bytes: take_opt(&mut map, "maxBytes")?,
                offset_bytes: take_opt(&mut map, "offsetBytes")?,
            }),
            "workspace_git_branches" => Ok(Self::WorkspaceGitBranches {
                workspace_id: take_req(&mut map, "workspaceId")?,
            }),
            "workspace_git_action" => Ok(Self::WorkspaceGitAction {
                workspace_id: take_req(&mut map, "workspaceId")?,
                action: take_req(&mut map, "action")?,
                paths: take_default(&mut map, "paths")?,
                message: take_opt(&mut map, "message")?,
                branch: take_opt(&mut map, "branch")?,
            }),
            "side_chat_list" => Ok(Self::SideChatList {
                parent_chat_id: take_req(&mut map, "parentChatId")?,
            }),
            "side_chat_create" => Ok(Self::SideChatCreate {
                parent_chat_id: take_req(&mut map, "parentChatId")?,
                title: take_opt(&mut map, "title")?,
            }),
            "side_chat_promote" => Ok(Self::SideChatPromote {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "side_chat_delete" => Ok(Self::SideChatDelete {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "chats_search" => Ok(Self::ChatsSearch {
                query: take_req_string(&mut map, "query")?,
                workspace_id: take_opt(&mut map, "workspaceId")?,
                limit: take_opt(&mut map, "limit")?,
            }),
            "workspace_add" => Ok(Self::WorkspaceAdd {
                name: take_req_string(&mut map, "name")?,
                root_path: take_req_string(&mut map, "rootPath")?,
                default_provider_id: take_opt(&mut map, "defaultProviderId")?,
            }),
            "workspace_update" => Ok(Self::WorkspaceUpdate {
                workspace_id: take_req(&mut map, "workspaceId")?,
                name: take_opt(&mut map, "name")?,
                default_provider_id: take_opt(&mut map, "defaultProviderId")?,
                pinned: take_opt(&mut map, "pinned")?,
            }),
            "workspace_remove" => Ok(Self::WorkspaceRemove {
                workspace_id: take_req(&mut map, "workspaceId")?,
                keep_data: take_opt(&mut map, "keepData")?,
            }),
            "workspace_hibernate_all" => Ok(Self::WorkspaceHibernateAll {
                workspace_id: take_req(&mut map, "workspaceId")?,
            }),
            "workspace_close_tabs" => Ok(Self::WorkspaceCloseTabs {
                workspace_id: take_req(&mut map, "workspaceId")?,
                keep_chat_id: take_opt(&mut map, "keepChatId")?,
            }),
            "workspace_list_removed" => Ok(Self::WorkspaceListRemoved),
            "workspace_restore" => Ok(Self::WorkspaceRestore {
                workspace_id: take_req(&mut map, "workspaceId")?,
            }),
            "workspace_trust_list" => Ok(Self::WorkspaceTrustList {
                workspace_id: take_req(&mut map, "workspaceId")?,
            }),
            "workspace_trust_approve" => Ok(Self::WorkspaceTrustApprove {
                workspace_id: take_req(&mut map, "workspaceId")?,
                target_key: take_req_string(&mut map, "targetKey")?,
                latest_hash: take_opt(&mut map, "latestHash")?,
                always_trust: take_opt(&mut map, "alwaysTrust")?,
                approved_files: take_default(&mut map, "approvedFiles")?,
            }),
            "bot_create" => Ok(Self::BotCreate {
                name: take_req_string(&mut map, "name")?,
                provider_id: take_req(&mut map, "providerId")?,
                description: take_opt(&mut map, "description")?,
                model_override: take_opt(&mut map, "modelOverride")?,
                thought_level_override: take_opt(&mut map, "thoughtLevelOverride")?,
                permission_mode: take_opt(&mut map, "permissionMode")?,
                avatar_emoji: take_opt(&mut map, "avatarEmoji")?,
                avatar_color: take_opt(&mut map, "avatarColor")?,
            }),
            "bot_update" => Ok(Self::BotUpdate {
                bot_id: take_req(&mut map, "botId")?,
                name: take_opt(&mut map, "name")?,
                paused: take_opt(&mut map, "paused")?,
                provider_id: take_opt(&mut map, "providerId")?,
                model_override: take_opt(&mut map, "modelOverride")?,
                thought_level_override: take_opt(&mut map, "thoughtLevelOverride")?,
                permission_mode: take_opt(&mut map, "permissionMode")?,
                avatar_emoji: take_opt(&mut map, "avatarEmoji")?,
                avatar_color: take_opt(&mut map, "avatarColor")?,
            }),
            "bot_delete" => Ok(Self::BotDelete {
                bot_id: take_req(&mut map, "botId")?,
                remove_home_dir: take_opt(&mut map, "removeHomeDir")?,
            }),
            "bot_create_item" => Ok(Self::BotCreateItem {
                bot_id: take_req(&mut map, "botId")?,
                title: take_req_string(&mut map, "title")?,
                description: take_default(&mut map, "description")?,
                done_means: take_default(&mut map, "doneMeans")?,
                status: take_opt(&mut map, "status")?,
                origin_chat_id: take_opt(&mut map, "originChatId")?,
            }),
            "bot_get_item_detail" => Ok(Self::BotGetItemDetail {
                item_id: take_req(&mut map, "itemId")?,
            }),
            "bot_list_items" => Ok(Self::BotListItems {
                bot_id: take_req(&mut map, "botId")?,
                status: take_opt(&mut map, "status")?,
                before_updated_at_ms: take_opt(&mut map, "beforeUpdatedAtMs")?,
                limit: take_opt(&mut map, "limit")?,
            }),
            "bot_get_automation_detail" => Ok(Self::BotGetAutomationDetail {
                automation_id: take_req(&mut map, "automationId")?,
            }),
            "bot_get_run_detail" => Ok(Self::BotGetRunDetail {
                run_id: take_req(&mut map, "runId")?,
            }),
            "bot_list_runs" => Ok(Self::BotListRuns {
                bot_id: take_req(&mut map, "botId")?,
                automation_id: take_opt(&mut map, "automationId")?,
                before_created_at_ms: take_opt(&mut map, "beforeCreatedAtMs")?,
                limit: take_opt(&mut map, "limit")?,
            }),
            "bot_get_files_meta" => Ok(Self::BotGetFilesMeta {
                bot_id: take_req(&mut map, "botId")?,
            }),
            "bot_read_file" => Ok(Self::BotReadFile {
                bot_id: take_req(&mut map, "botId")?,
                file: take_req(&mut map, "file")?,
                offset_bytes: take_opt(&mut map, "offsetBytes")?,
                max_bytes: take_opt(&mut map, "maxBytes")?,
            }),
            "bot_list_memory_history" => Ok(Self::BotListMemoryHistory {
                bot_id: take_req(&mut map, "botId")?,
                before_id: take_opt(&mut map, "beforeId")?,
                limit: take_opt(&mut map, "limit")?,
            }),
            "bot_get_memory_history_detail" => Ok(Self::BotGetMemoryHistoryDetail {
                bot_id: take_req(&mut map, "botId")?,
                history_id: take_req(&mut map, "historyId")?,
            }),
            "bot_write_file" => Ok(Self::BotWriteFile {
                bot_id: take_req(&mut map, "botId")?,
                file: take_req(&mut map, "file")?,
                content: take_req_string(&mut map, "content")?,
            }),
            "bot_undo_memory_history" => Ok(Self::BotUndoMemoryHistory {
                bot_id: take_req(&mut map, "botId")?,
                history_id: take_req(&mut map, "historyId")?,
            }),
            "bot_automation_upsert" => Ok(Self::BotAutomationUpsert {
                automation_id: take_opt(&mut map, "automationId")?,
                bot_id: take_req(&mut map, "botId")?,
                name: take_req_string(&mut map, "name")?,
                prompt: take_req_string(&mut map, "prompt")?,
                schedule: take_req(&mut map, "schedule")?,
                timezone: take_opt(&mut map, "timezone")?,
                target_mode: take_opt(&mut map, "targetMode")?,
                precheck: take_opt(&mut map, "precheck")?,
                pipeline: take_opt(&mut map, "pipeline")?,
                clear_precheck: take_default(&mut map, "clearPrecheck")?,
                clear_pipeline: take_default(&mut map, "clearPipeline")?,
                enabled: take_opt(&mut map, "enabled")?,
                missed_run_grace_ms: take_opt(&mut map, "missedRunGraceMs")?,
            }),
            "bot_automation_delete" => Ok(Self::BotAutomationDelete {
                automation_id: take_req(&mut map, "automationId")?,
            }),
            "bot_dry_run_automation_script" => Ok(Self::BotDryRunAutomationScript {
                bot_id: take_req(&mut map, "botId")?,
                precheck: take_req(&mut map, "precheck")?,
                pipeline: take_opt(&mut map, "pipeline")?,
            }),
            "provider_set_enabled" => Ok(Self::ProviderSetEnabled {
                provider_id: take_req(&mut map, "providerId")?,
                enabled: take_req(&mut map, "enabled")?,
            }),
            "provider_probe" => Ok(Self::ProviderProbe {
                provider_id: take_req(&mut map, "providerId")?,
            }),
            "mcp_server_list" => Ok(Self::McpServerList {
                workspace_id: take_opt(&mut map, "workspaceId")?,
            }),
            "mcp_server_upsert" => Ok(Self::McpServerUpsert {
                id: take_opt(&mut map, "id")?,
                name: take_req_string(&mut map, "name")?,
                scope: take_req(&mut map, "scope")?,
                workspace_id: take_opt(&mut map, "workspaceId")?,
                transport: take_req(&mut map, "transport")?,
                command: take_opt(&mut map, "command")?,
                args: take_default(&mut map, "args")?,
                url: take_opt(&mut map, "url")?,
                enabled: take_opt(&mut map, "enabled")?,
            }),
            "mcp_server_delete" => Ok(Self::McpServerDelete {
                server_id: take_req(&mut map, "serverId")?,
            }),
            "workbench_diagnostics" => Ok(Self::WorkbenchDiagnostics),
            "remote_peers_list" => Ok(Self::RemotePeersList),
            "remote_peer_set_scopes" => Ok(Self::RemotePeerSetScopes {
                device_id: take_req(&mut map, "deviceId")?,
                scopes: take_req(&mut map, "scopes")?,
            }),
            "remote_peer_revoke" => Ok(Self::RemotePeerRevoke {
                device_id: take_req(&mut map, "deviceId")?,
            }),
            other => Err(unknown_variant(other, &[])),
        }
    }
}

impl<'de> Deserialize<'de> for RemoteCommand {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_map(deserializer, Self::from_json_map)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RemoteAttachResult {
    Snapshot {
        snapshot: Box<ChatSnapshot>,
    },
    Catchup {
        deltas: Vec<ChatDelta>,
        #[serde(rename = "currentRevision")]
        current_revision: u64,
    },
}

impl RemoteAttachResult {
    #[inline(never)]
    fn from_json_map(mut map: Map<String, Value>) -> Result<Self, serde_json::Error> {
        let mode = take_tag(&mut map, "mode")?;

        match mode.as_str() {
            "snapshot" => Ok(Self::Snapshot {
                snapshot: Box::new(take_req(&mut map, "snapshot")?),
            }),
            "catchup" => Ok(Self::Catchup {
                deltas: take_req(&mut map, "deltas")?,
                current_revision: take_req(&mut map, "currentRevision")?,
            }),
            other => Err(unknown_variant(other, &["snapshot", "catchup"])),
        }
    }
}

impl<'de> Deserialize<'de> for RemoteAttachResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_map(deserializer, Self::from_json_map)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteBlobPutResult {
    AlreadyPresent {
        blob: BlobRef,
    },
    UploadReady {
        #[serde(rename = "streamId")]
        stream_id: u32,
        #[serde(rename = "windowBytes")]
        window_bytes: u32,
    },
}

impl RemoteBlobPutResult {
    #[inline(never)]
    fn from_json_map(mut map: Map<String, Value>) -> Result<Self, serde_json::Error> {
        let status = take_tag(&mut map, "status")?;

        match status.as_str() {
            "already_present" => Ok(Self::AlreadyPresent {
                blob: take_req(&mut map, "blob")?,
            }),
            "upload_ready" => Ok(Self::UploadReady {
                stream_id: take_req(&mut map, "streamId")?,
                window_bytes: take_req(&mut map, "windowBytes")?,
            }),
            other => Err(unknown_variant(other, &["already_present", "upload_ready"])),
        }
    }
}

impl<'de> Deserialize<'de> for RemoteBlobPutResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_map(deserializer, Self::from_json_map)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RemoteBinaryTransferMeta {
    pub stream_id: u32,
    pub media_type: String,
    pub byte_length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub window_bytes: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RemoteEvent {
    HostReady {
        info: Box<RemoteHostInfo>,
    },
    HostDelta {
        delta: Box<RemoteHostDelta>,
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
    ChatDelta {
        delta: ChatDelta,
    },
    ChatSummaryChanged {
        summary: Box<RemoteChatSummary>,
    },
    ChatDeleted {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
    },
    SubagentDelta {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        #[serde(rename = "subagentId")]
        subagent_id: SubagentId,
        delta: ChatDelta,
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
    BotsChanged {
        #[serde(rename = "botsEnabled")]
        bots_enabled: bool,
        bots: Vec<RemoteBotSummary>,
    },
    BotDetailChanged {
        #[serde(default, rename = "botId", skip_serializing_if = "Option::is_none")]
        bot_id: Option<BotId>,
    },
    InitialChatAttached {
        #[serde(rename = "chatId")]
        chat_id: ChatId,
        result: Box<RemoteAttachResult>,
    },
}

impl RemoteEvent {
    #[inline(never)]
    fn from_json_map(mut map: Map<String, Value>) -> Result<Self, serde_json::Error> {
        let kind = take_tag(&mut map, "type")?;

        match kind.as_str() {
            "host_ready" => Ok(Self::HostReady {
                info: Box::new(take_req(&mut map, "info")?),
            }),
            "host_delta" => Ok(Self::HostDelta {
                delta: Box::new(take_req(&mut map, "delta")?),
            }),
            "host_renamed" => Ok(Self::HostRenamed {
                host_name: take_req_string(&mut map, "hostName")?,
            }),
            "workspaces_changed" => Ok(Self::WorkspacesChanged {
                workspaces: take_req(&mut map, "workspaces")?,
            }),
            "providers_changed" => Ok(Self::ProvidersChanged {
                providers: take_req(&mut map, "providers")?,
            }),
            "provider_status" => Ok(Self::ProviderStatus {
                status: Box::new(take_req(&mut map, "status")?),
            }),
            "provider_quotas" => Ok(Self::ProviderQuotas {
                quotas: take_req(&mut map, "quotas")?,
            }),
            "chat_snapshot" => Ok(Self::ChatSnapshot {
                snapshot: Box::new(take_req(&mut map, "snapshot")?),
            }),
            "chat_delta" => Ok(Self::ChatDelta {
                delta: take_req(&mut map, "delta")?,
            }),
            "chat_summary_changed" => Ok(Self::ChatSummaryChanged {
                summary: Box::new(take_req(&mut map, "summary")?),
            }),
            "chat_deleted" => Ok(Self::ChatDeleted {
                chat_id: take_req(&mut map, "chatId")?,
            }),
            "subagent_delta" => Ok(Self::SubagentDelta {
                chat_id: take_req(&mut map, "chatId")?,
                subagent_id: take_req(&mut map, "subagentId")?,
                delta: take_req(&mut map, "delta")?,
            }),
            "subagent_summary_updated" => Ok(Self::SubagentSummaryUpdated {
                chat_id: take_req(&mut map, "chatId")?,
                summary: Box::new(take_req(&mut map, "summary")?),
            }),
            "subagent_rebound" => Ok(Self::SubagentRebound {
                chat_id: take_req(&mut map, "chatId")?,
                old_id: take_req(&mut map, "oldId")?,
                new_id: take_req(&mut map, "newId")?,
            }),
            "background_task_output" => Ok(Self::BackgroundTaskOutput {
                chat_id: take_req(&mut map, "chatId")?,
                delta: Box::new(take_req(&mut map, "delta")?),
            }),
            "bots_changed" => Ok(Self::BotsChanged {
                bots_enabled: take_default(&mut map, "botsEnabled")?,
                bots: take_default(&mut map, "bots")?,
            }),
            "bot_detail_changed" => Ok(Self::BotDetailChanged {
                bot_id: take_opt(&mut map, "botId")?,
            }),
            "initial_chat_attached" => Ok(Self::InitialChatAttached {
                chat_id: take_req(&mut map, "chatId")?,
                result: Box::new(take_req(&mut map, "result")?),
            }),
            other => Err(unknown_variant(other, &[])),
        }
    }
}

impl<'de> Deserialize<'de> for RemoteEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_map(deserializer, Self::from_json_map)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteResponseResult {
    Ok { data: Value },
    Err { error: RemoteError },
}

impl RemoteResponseResult {
    #[inline(never)]
    fn from_json_map(mut map: Map<String, Value>) -> Result<Self, serde_json::Error> {
        let status = take_tag(&mut map, "status")?;

        match status.as_str() {
            "ok" => Ok(Self::Ok {
                data: map
                    .remove("data")
                    .ok_or_else(|| serde_json::Error::missing_field("data"))?,
            }),
            "err" => Ok(Self::Err {
                error: take_req(&mut map, "error")?,
            }),
            other => Err(unknown_variant(other, &["ok", "err"])),
        }
    }
}

impl<'de> Deserialize<'de> for RemoteResponseResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_map(deserializer, Self::from_json_map)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        event: Box<RemoteEvent>,
    },
}

impl RemoteControlMessage {
    #[inline(never)]
    fn from_json_map(mut map: Map<String, Value>) -> Result<Self, serde_json::Error> {
        let kind = take_tag(&mut map, "kind")?;

        match kind.as_str() {
            "request" => Ok(Self::Request {
                id: take_req_string(&mut map, "id")?,
                command: Box::new(take_req(&mut map, "command")?),
            }),
            "response" => Ok(Self::Response {
                id: take_req_string(&mut map, "id")?,
                result: take_req(&mut map, "result")?,
            }),
            "event" => Ok(Self::Event {
                seq: take_opt(&mut map, "seq")?,
                event: Box::new(take_req(&mut map, "event")?),
            }),
            other => Err(unknown_variant(other, &["request", "response", "event"])),
        }
    }

    /// Decodes a `RemoteControlMessage` from UTF-8 JSON bytes through a single monomorphized entry.
    #[inline(never)]
    pub fn from_json_slice(payload: &[u8]) -> Result<Self, serde_json::Error> {
        let map: Map<String, Value> = serde_json::from_slice(payload)?;
        Self::from_json_map(map)
    }
}

impl<'de> Deserialize<'de> for RemoteControlMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_map(deserializer, Self::from_json_map)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn remote_control_messages_roundtrip_manual_deserialize() {
        use super::*;
        use nmd_base::id::TranscriptItemId;
        use nmd_protocol::chat::{
            ArtifactItem, ArtifactStatus, ArtifactType, ChatPhase, NoticeItem, NoticeLevel,
            NoticeType, TranscriptItem, ViewOp, ViewSlotDelta,
        };

        let samples: Vec<RemoteControlMessage> = vec![
            RemoteControlMessage::Request {
                id: "req-1".into(),
                command: Box::new(RemoteCommand::Ping),
            },
            RemoteControlMessage::Request {
                id: "req-2".into(),
                command: Box::new(RemoteCommand::PromptSubmit {
                    chat_id: ChatId::from("c-1"),
                    text: "hello".into(),
                    attachments: vec![],
                    references: vec![],
                    intent: PromptSubmitIntent::Auto,
                }),
            },
            RemoteControlMessage::Request {
                id: "req-3".into(),
                command: Box::new(RemoteCommand::ChatAttach {
                    chat_id: ChatId::from("c-1"),
                    since_revision: Some(5),
                    page_size: None,
                }),
            },
            RemoteControlMessage::Response {
                id: "req-1".into(),
                result: RemoteResponseResult::Ok {
                    data: serde_json::json!({"ok": true}),
                },
            },
            RemoteControlMessage::Event {
                seq: Some(1),
                event: Box::new(RemoteEvent::ChatDelta {
                    delta: ChatDelta {
                        chat_id: ChatId::from("c-1"),
                        from_revision: 1,
                        to_revision: 2,
                        ops: vec![
                            ViewOp::ReplaceSlot {
                                slot: ViewSlotDelta::Phase(ChatPhase::default()),
                            },
                            ViewOp::ReplaceSlot {
                                slot: ViewSlotDelta::LastError(None),
                            },
                            ViewOp::SpliceItems {
                                from_index: 0,
                                delete_count: 0,
                                items: vec![
                                    TranscriptItem::Notice(Box::new(NoticeItem {
                                        id: TranscriptItemId::from("n-1"),
                                        turn: 1,
                                        level: NoticeLevel::Info,
                                        notice_type: NoticeType::default(),
                                        message: "hi".into(),
                                        created_at_ms: 100,
                                    })),
                                    TranscriptItem::Artifact(Box::new(ArtifactItem {
                                        id: TranscriptItemId::from("a-1"),
                                        turn: 1,
                                        artifact_id: "art-1".into(),
                                        artifact_type: ArtifactType::Plan,
                                        title: "plan".into(),
                                        summary: None,
                                        path: None,
                                        request_feedback: false,
                                        status: ArtifactStatus::Approved,
                                        created_at_ms: 101,
                                    })),
                                ],
                            },
                        ],
                    },
                }),
            },
        ];

        for msg in samples {
            let bytes = serde_json::to_vec(&msg).expect("serialize remote control message");
            let decoded =
                RemoteControlMessage::from_json_slice(&bytes).expect("deserialize control msg");
            assert_eq!(decoded, msg);
        }

        let blocker = RemoteFeedBlocker::Question {
            request_id: "q-1".into(),
            title: "Choose".into(),
        };
        let b_json = serde_json::to_string(&blocker).expect("serialize blocker");
        assert_eq!(
            serde_json::from_str::<RemoteFeedBlocker>(&b_json).expect("deserialize blocker"),
            blocker
        );

        let blob_res = RemoteBlobPutResult::UploadReady {
            stream_id: 42,
            window_bytes: 1024 * 1024,
        };
        let br_json = serde_json::to_string(&blob_res).expect("serialize blob result");
        assert_eq!(
            serde_json::from_str::<RemoteBlobPutResult>(&br_json).expect("deserialize blob result"),
            blob_res
        );

        let fs_git_samples = [
            RemoteCommand::FsListDir {
                workspace_id: WorkspaceId::from("ws-1"),
                relative_path: Some("src".into()),
                show_hidden: Some(true),
                offset: None,
                limit: None,
            },
            RemoteCommand::FsWriteText {
                workspace_id: WorkspaceId::from("ws-1"),
                relative_path: "src/lib.rs".into(),
                content: "pub fn ok() {}\n".into(),
                expected_sha256: Some("abc".into()),
            },
            RemoteCommand::FileTransferOpen {
                workspace_id: WorkspaceId::from("ws-1"),
                relative_path: "archive.bin".into(),
                direction: RemoteFileTransferDirection::Upload,
                byte_length: Some(1024),
                expected_sha256: Some("deadbeef".into()),
            },
            RemoteCommand::WorkspaceGitAction {
                workspace_id: WorkspaceId::from("ws-1"),
                action: RemoteGitActionKind::Commit,
                paths: vec!["src/lib.rs".into()],
                message: Some("feat: test".into()),
                branch: None,
            },
            RemoteCommand::SideChatCreate {
                parent_chat_id: ChatId::from("chat-1"),
                title: Some("Side topic".into()),
            },
            RemoteCommand::ChatsSearch {
                query: "needle".into(),
                workspace_id: Some(WorkspaceId::from("ws-1")),
                limit: Some(25),
            },
            RemoteCommand::WorkspaceAdd {
                name: "Repo".into(),
                root_path: "/tmp/repo".into(),
                default_provider_id: Some(ProviderId::from("claude")),
            },
            RemoteCommand::WorkspaceTrustApprove {
                workspace_id: WorkspaceId::from("ws-1"),
                target_key: "script:check".into(),
                latest_hash: Some("abc".into()),
                always_trust: Some(true),
                approved_files: vec!["scripts/check.sh".into()],
            },
            RemoteCommand::BotCreate {
                name: "Ops Bot".into(),
                provider_id: ProviderId::from("claude"),
                description: Some("Handles ops".into()),
                model_override: Some("claude-sonnet-4-5".into()),
                thought_level_override: Some("high".into()),
                permission_mode: None,
                avatar_emoji: None,
                avatar_color: None,
            },
            RemoteCommand::BotCreateItem {
                bot_id: BotId::from("bot-1"),
                title: "Check logs".into(),
                description: "Verify error rate".into(),
                done_means: String::new(),
                status: Some(BotItemStatus::Planned),
                origin_chat_id: None,
            },
            RemoteCommand::BotGetItemDetail {
                item_id: BotItemId::from("item-1"),
            },
            RemoteCommand::BotUndoMemoryHistory {
                bot_id: BotId::from("bot-1"),
                history_id: 7,
            },
            RemoteCommand::BotWriteFile {
                bot_id: BotId::from("bot-1"),
                file: RemoteBotFileKind::Soul,
                content: "# Soul\n".into(),
            },
            RemoteCommand::McpServerUpsert {
                id: None,
                name: "docs".into(),
                scope: RemoteMcpServerScope::Global,
                workspace_id: None,
                transport: RemoteMcpTransportKind::Stdio,
                command: Some("npx".into()),
                args: vec!["-y".into(), "mcp-docs".into()],
                url: None,
                enabled: Some(true),
            },
            RemoteCommand::WorkbenchDiagnostics,
            RemoteCommand::RemotePeerSetScopes {
                device_id: DeviceId::from("0123456789abcdef"),
                scopes: RemoteCapabilityScopes::read_only(),
            },
        ];

        for cmd in fs_git_samples {
            let msg = RemoteControlMessage::Request {
                id: "req-fs".into(),
                command: Box::new(cmd),
            };
            let bytes = serde_json::to_vec(&msg).expect("serialize fs/git command");
            let decoded =
                RemoteControlMessage::from_json_slice(&bytes).expect("deserialize fs/git command");
            assert_eq!(decoded, msg);
        }

        assert_eq!(
            RemoteCommand::ChatsSearch {
                query: "hi".into(),
                workspace_id: None,
                limit: None,
            }
            .required_scope(),
            None
        );
        assert_eq!(
            RemoteCommand::SideChatPromote {
                chat_id: ChatId::from("c-1"),
            }
            .required_scope(),
            Some(RemoteCapabilityScope::ChatControl)
        );
        assert_eq!(
            RemoteCommand::BotWriteFile {
                bot_id: BotId::from("b-1"),
                file: RemoteBotFileKind::Memory,
                content: String::new(),
            }
            .required_scope(),
            Some(RemoteCapabilityScope::BotControl)
        );
        assert_eq!(
            RemoteCommand::McpServerDelete {
                server_id: McpServerId::from("m-1"),
            }
            .required_scope(),
            Some(RemoteCapabilityScope::WorkbenchAdmin)
        );

        assert_eq!(
            RemoteCommand::FileTransferOpen {
                workspace_id: WorkspaceId::from("ws-1"),
                relative_path: "a".into(),
                direction: RemoteFileTransferDirection::Download,
                byte_length: None,
                expected_sha256: None,
            }
            .required_scope(),
            Some(RemoteCapabilityScope::WorkspaceFsRead)
        );
        assert_eq!(
            RemoteCommand::FileTransferOpen {
                workspace_id: WorkspaceId::from("ws-1"),
                relative_path: "a".into(),
                direction: RemoteFileTransferDirection::Upload,
                byte_length: None,
                expected_sha256: None,
            }
            .required_scope(),
            Some(RemoteCapabilityScope::WorkspaceFsWrite)
        );
    }
}
