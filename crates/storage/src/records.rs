use std::ops::Range;
use std::path::PathBuf;

use nmd_base::FieldUpdate;
use nmd_base::id::{
    BotId, ChatId, DeviceId, ExternalChatId, ProviderId, SubagentId, TerminalId, TerminalProfileId,
    TranscriptItemId, WorkspaceId,
};
use nmd_base::utils::is_false;
use nmd_chat_core::TranscriptStreamKey;
use nmd_protocol::chat::{
    BackgroundTask, ChatBackendMeta, ContextUsage, PlanStep, SubagentSummary, TranscriptItem,
    effective_chat_title,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::remote::{
    RemoteCapabilityScopes, RemoteDevicePlatform, RemotePushEnvironment, RemotePushType,
};
use nmd_protocol::trust::{RepoScriptFileDigest, WorkspaceTrustPolicy};
use nmd_protocol::workspace::{ChatLifecycle, ChatType, ExternalChatSource, WorkspaceType};
use serde::{Deserialize, Serialize};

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
    #[serde(default)]
    pub workspace_type: WorkspaceType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<BotId>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub temporary: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[cfg(any(test, feature = "test-support"))]
impl WorkspaceConfig {
    pub fn test(
        id: impl Into<WorkspaceId>,
        name: impl Into<String>,
        root_path: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            root_path: root_path.into(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: false,
            pinned: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TerminalPlacement {
    WorkspaceTab,
    ChatDrawer { chat_id: ChatId, open: bool },
}

impl TerminalPlacement {
    pub fn chat_id(&self) -> Option<&ChatId> {
        match self {
            Self::WorkspaceTab => None,
            Self::ChatDrawer { chat_id, .. } => Some(chat_id),
        }
    }

    pub fn is_drawer_open(&self) -> bool {
        match self {
            Self::WorkspaceTab => false,
            Self::ChatDrawer { open, .. } => *open,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalRecord {
    pub id: TerminalId,
    pub workspace_id: WorkspaceId,
    pub placement: TerminalPlacement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<TerminalProfileId>,
    pub cwd: String,
    pub shell: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    #[serde(default)]
    pub hibernated: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl TerminalRecord {
    pub fn display_title<'a>(&'a self, profile_name: Option<&'a str>) -> &'a str {
        if let Some(custom) = self
            .custom_title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return custom;
        }

        let osc_title = self.title.trim();

        if !osc_title.is_empty() {
            return osc_title;
        }
        if let Some(profile) = profile_name
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return profile;
        }

        let shell = self.shell.trim();

        if !shell.is_empty() {
            return shell;
        }

        "Terminal"
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test(
        id: impl Into<TerminalId>,
        workspace_id: impl Into<WorkspaceId>,
        placement: TerminalPlacement,
        cwd: impl Into<String>,
        shell: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            workspace_id: workspace_id.into(),
            placement,
            profile_id: None,
            cwd: cwd.into(),
            shell: shell.into(),
            title: title.into(),
            custom_title: None,
            hibernated: false,
            created_at_ms: 100,
            updated_at_ms: 100,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatRecord {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider_id: Option<ProviderId>,
    pub provider_type: ProviderType,
    pub external_chat_id: ExternalChatId,
    pub cwd: String,
    pub title: String,
    pub custom_title: Option<String>,
    pub lifecycle: ChatLifecycle,
    pub hibernated: bool,
    pub pinned: bool,
    pub chat_type: ChatType,
    pub parent_chat_id: Option<ChatId>,
    pub forked_from_turn: Option<u32>,
    pub forked_from_item_id: Option<TranscriptItemId>,
    pub pending_handoff_text: Option<String>,
    pub tab_order: i64,
    pub last_mode_id: Option<String>,
    pub last_model_id: Option<String>,
    pub last_thought_level: Option<String>,
    pub usage: Option<ContextUsage>,
    pub plan: Vec<PlanStep>,
    pub backend_meta: ChatBackendMeta,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub last_activity_at_ms: Option<u64>,
    pub archived_at_ms: Option<u64>,
}

impl ChatRecord {
    /// Returns the active title for display, preferring a user-authored `custom_title` over the
    /// automatic harness `title`. Returns an empty string when the chat is still untitled.
    pub fn effective_title(&self) -> &str {
        effective_chat_title(self.custom_title.as_deref(), &self.title).unwrap_or("")
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test(
        chat_id: impl Into<ChatId>,
        workspace_id: impl Into<WorkspaceId>,
        provider_id: Option<&str>,
        cwd: impl Into<String>,
    ) -> Self {
        let chat_id = chat_id.into();
        let external_chat_id = ExternalChatId::from(format!("ext-{}", chat_id.as_str()));

        Self {
            chat_id,
            workspace_id: workspace_id.into(),
            provider_id: provider_id.map(ProviderId::from),
            provider_type: ProviderType::Claude,
            external_chat_id,
            cwd: cwd.into(),
            title: "Test chat".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            pinned: false,
            chat_type: ChatType::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 100,
            updated_at_ms: 200,
            last_activity_at_ms: Some(200),
            archived_at_ms: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatRecordUpdate {
    pub provider_id: FieldUpdate<ProviderId>,
    pub title: Option<String>,
    pub custom_title: FieldUpdate<String>,
    pub lifecycle: Option<ChatLifecycle>,
    pub hibernated: Option<bool>,
    pub pinned: Option<bool>,
    pub chat_type: Option<ChatType>,
    pub parent_chat_id: FieldUpdate<ChatId>,
    pub forked_from_turn: FieldUpdate<u32>,
    pub forked_from_item_id: FieldUpdate<TranscriptItemId>,
    pub pending_handoff_text: FieldUpdate<String>,
    pub tab_order: Option<i64>,
    pub last_mode_id: FieldUpdate<String>,
    pub last_model_id: FieldUpdate<String>,
    pub last_thought_level: FieldUpdate<String>,
    pub usage: FieldUpdate<ContextUsage>,
    pub plan: Option<Vec<PlanStep>>,
    pub backend_meta: Option<ChatBackendMeta>,
    pub updated_at_ms: Option<u64>,
    pub last_activity_at_ms: FieldUpdate<u64>,
    pub archived_at_ms: FieldUpdate<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatListFilter {
    pub workspace_id: Option<WorkspaceId>,
    pub include_archived: bool,
    pub include_bot_homes: bool,
    pub chat_type: Option<ChatType>,
    pub parent_chat_id: Option<ChatId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatDeleteOptions {
    pub provider_type: Option<ProviderType>,
    pub external_chat_id: Option<ExternalChatId>,
    pub deleted_at_ms: Option<u64>,
}

/// Identifies which SQLite transcript table and stream key a storage operation targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptStorageTarget<'a> {
    Main(&'a ChatId),
    Subagent {
        chat_id: &'a ChatId,
        subagent_id: &'a SubagentId,
    },
}

impl<'a> TranscriptStorageTarget<'a> {
    pub fn from_stream_key(stream: &'a TranscriptStreamKey) -> Self {
        match stream {
            TranscriptStreamKey::Main(chat_id) => Self::Main(chat_id),
            TranscriptStreamKey::Subagent {
                chat_id,
                subagent_id,
            } => Self::Subagent {
                chat_id,
                subagent_id,
            },
        }
    }

    pub fn to_stream_key(self) -> TranscriptStreamKey {
        match self {
            Self::Main(chat_id) => TranscriptStreamKey::Main(chat_id.clone()),
            Self::Subagent {
                chat_id,
                subagent_id,
            } => TranscriptStreamKey::Subagent {
                chat_id: chat_id.clone(),
                subagent_id: subagent_id.clone(),
            },
        }
    }

    pub fn chat_id(&self) -> &'a ChatId {
        match self {
            Self::Main(chat_id) | Self::Subagent { chat_id, .. } => chat_id,
        }
    }

    pub fn subagent_id(&self) -> Option<&'a SubagentId> {
        match self {
            Self::Main(_) => None,
            Self::Subagent { subagent_id, .. } => Some(subagent_id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptPage {
    pub items: Vec<TranscriptItem>,
    pub first_seq: Option<i64>,
    pub last_seq: Option<i64>,
    pub has_more_before: bool,
    pub total_items: usize,
}

impl TranscriptPage {
    /// Returns the exclusive `before_seq` cursor for loading older history, or `0` when the
    /// beginning of the transcript has already been reached.
    pub fn cursor_start_index(&self) -> usize {
        if !self.has_more_before {
            0
        } else {
            self.first_seq.unwrap_or(0).max(0) as usize
        }
    }

    /// Returns the next `seq` strictly after the newest decoded row in this page, or `0` when
    /// empty.
    pub fn next_seq(&self) -> usize {
        self.last_seq
            .and_then(|seq| seq.checked_add(1))
            .map_or(0, |seq| seq.max(0) as usize)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptSlice {
    pub items: Vec<TranscriptItem>,
    pub max_seq: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptSliceFilter {
    pub max_turn: Option<u32>,
    pub through_item_id: Option<TranscriptItemId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredSubagentRecord {
    pub summary: SubagentSummary,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredBackgroundTaskRecord {
    pub summary: BackgroundTask,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageStats {
    pub db_path: Option<PathBuf>,
    pub db_size_bytes: Option<u64>,
    pub workspace_count: u64,
    pub open_chat_count: u64,
    pub archived_chat_count: u64,
    pub transcript_item_count: u64,
    pub deleted_tombstone_count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalChatCacheRecord {
    pub file_path: String,
    pub source: ExternalChatSource,
    pub provider_type: ProviderType,
    pub external_chat_id: ExternalChatId,
    pub mtime_ms: i64,
    pub size_bytes: u64,
    pub cwd: Option<String>,
    pub title: String,
    pub preview_snippet: Option<String>,
    pub message_count: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub skipped: bool,
    pub cached_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoScriptTrustRecord {
    pub workspace_id: WorkspaceId,
    pub target_key: String,
    pub latest_hash: Option<String>,
    pub previous_hashes: Vec<String>,
    pub always_trust: bool,
    pub approved_files: Vec<RepoScriptFileDigest>,
    pub approved_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredWebTransportCert {
    pub cert_der: Vec<u8>,
    pub key_der_enc: Vec<u8>,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRemoteHostConfig {
    pub enabled: bool,
    pub device_name: String,
    pub lan_enabled: bool,
    pub lan_port: u16,
    pub lan_announce: bool,
    pub lan_wss_urls: Vec<String>,
    pub web_app_url: Option<String>,
    pub relay_url: Option<String>,
    pub relay_fallback_url: Option<String>,
    pub relay_access_key_enc: Option<Vec<u8>>,
    pub relay_host_token_enc: Option<Vec<u8>>,
    pub device_private_key_enc: Vec<u8>,
    pub device_public_key_b64: String,
    pub wt_cert_current: Option<StoredWebTransportCert>,
    pub wt_cert_next: Option<StoredWebTransportCert>,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredRemotePairedDevice {
    pub device_id: DeviceId,
    pub public_key_b64: String,
    pub name: String,
    pub platform: RemoteDevicePlatform,
    #[serde(default)]
    pub app_version: String,
    pub paired_at_ms: u64,
    pub last_seen_at_ms: u64,
    #[serde(default)]
    pub last_hello_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_environment: Option<RemotePushEnvironment>,
    #[serde(skip)]
    pub push_key_enc: Option<Vec<u8>>,
    #[serde(default)]
    pub push_types: Vec<RemotePushType>,
    #[serde(default = "RemoteCapabilityScopes::personal_default")]
    pub scopes: RemoteCapabilityScopes,
}

#[cfg(any(test, feature = "test-support"))]
impl StoredRemotePairedDevice {
    pub fn test(
        device_id: impl Into<DeviceId>,
        public_key_b64: impl Into<String>,
        name: impl Into<String>,
        platform: RemoteDevicePlatform,
    ) -> Self {
        Self {
            device_id: device_id.into(),
            public_key_b64: public_key_b64.into(),
            name: name.into(),
            platform,
            app_version: "1.0.0".to_string(),
            paired_at_ms: 100,
            last_seen_at_ms: 100,
            last_hello_ms: 100,
            push_endpoint: None,
            push_token: None,
            push_environment: None,
            push_key_enc: None,
            push_types: Vec::new(),
            scopes: RemoteCapabilityScopes::personal_default(),
        }
    }
}

/// Persisted outbound remote host paired by the desktop client for computer-to-computer control.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredRemoteOutboundPeer {
    pub host_id: DeviceId,
    pub host_public_key_b64: String,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub lan_addresses: Vec<String>,
    #[serde(default)]
    pub lan_wt_cert_hashes: Vec<String>,
    #[serde(default)]
    pub lan_wss_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relay_fallback_urls: Vec<String>,
    #[serde(skip)]
    pub relay_access_key_enc: Option<Vec<u8>>,
    pub paired_at_ms: u64,
    pub last_connected_at_ms: u64,
    #[serde(default)]
    pub last_sent_hello_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteDeviceHandshakeUpdate {
    pub device_id: DeviceId,
    pub name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub last_seen_at_ms: u64,
    pub last_hello_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteDevicePushUpdate {
    pub device_id: DeviceId,
    pub push_endpoint: Option<String>,
    pub push_token: Option<String>,
    pub push_environment: Option<RemotePushEnvironment>,
    pub push_key_enc: Option<Vec<u8>>,
    pub push_types: Vec<RemotePushType>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GlobalSearchScope {
    #[default]
    Conversations,
    All,
    Workspaces,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchMatchSource {
    Recent,
    Title,
    Content,
    Both,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HighlightedText {
    pub text: String,
    pub match_ranges: Vec<Range<usize>>,
}

impl HighlightedText {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            match_ranges: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobalSearchQuery {
    pub raw_query: String,
    pub scope: GlobalSearchScope,
    pub workspace_id: Option<WorkspaceId>,
    pub provider_id: Option<ProviderId>,
    pub include_closed: bool,
    pub include_archived: bool,
    pub include_tool_outputs: bool,
    pub titles_only: bool,
    pub limit: usize,
}

impl Default for GlobalSearchQuery {
    fn default() -> Self {
        Self {
            raw_query: String::new(),
            scope: GlobalSearchScope::Conversations,
            workspace_id: None,
            provider_id: None,
            include_closed: true,
            include_archived: true,
            include_tool_outputs: false,
            titles_only: false,
            limit: 50,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversationSearchHit {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub workspace_name: String,
    pub provider_id: Option<ProviderId>,
    pub provider_type: ProviderType,
    pub lifecycle: ChatLifecycle,
    pub title: HighlightedText,
    pub snippet: Option<HighlightedText>,
    pub matched_item_id: Option<TranscriptItemId>,
    pub matched_seq: Option<i64>,
    pub matched_turn: Option<u32>,
    pub match_source: SearchMatchSource,
    pub content_match_count: usize,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSearchHit {
    pub workspace_id: WorkspaceId,
    pub name: HighlightedText,
    pub root_path: HighlightedText,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlobalSearchResponse {
    pub conversations: Vec<ConversationSearchHit>,
    pub workspaces: Vec<WorkspaceSearchHit>,
    pub indexing_in_progress: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchBackfillProgress {
    pub indexed_docs: usize,
    pub remaining_items: usize,
    pub done: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EarlierChatFindSummary {
    pub match_count: usize,
    pub latest_matching_seq: Option<i64>,
}
