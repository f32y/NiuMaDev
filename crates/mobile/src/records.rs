//! Flat UniFFI records, enums, and callback interfaces exported to Swift (`NiuMaDevCore`).

use nmd_protocol::chat::RewindScope;
use nmd_protocol::quota::{ProviderQuotaSnapshot, QuotaExtraUsage, QuotaWindow};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_remote::{HostConnectionState, NetworkPreference, PairedHostRecord};
use nmd_remote_core::format_grouped_device_id;
use nmd_remote_core::protocol::{
    ArtifactReviewAction, PromptSubmitIntent, RemoteChatSummary, RemoteConnectionPath,
    RemoteFeedBlocker, RemoteFeedBucket, RemoteFeedEntry, RemoteProviderSummary,
    RemotePushEnvironment, RemotePushRegistration, RemotePushType, RemoteWorkspaceSummary,
    UrlElicitationAction,
};

macro_rules! mirror_uniffi_enum {
    (
        $name:ident => $target:ty { $( $variant:ident ),+ $(,)? }
    ) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
        pub enum $name {
            $( $variant, )+
        }

        impl From<$name> for $target {
            fn from(value: $name) -> Self {
                match value {
                    $( $name::$variant => Self::$variant, )+
                }
            }
        }
    };
}

mirror_uniffi_enum!(NetworkMode => NetworkPreference { Auto, RelayOnly, LanOnly });

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AppPhase {
    Active,
    Inactive,
    Background,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum HostStatusType {
    Disconnected,
    Connecting,
    Reconnecting,
    OnlineLan,
    OnlineRelay,
    Offline,
    Refused,
    VersionMismatch { host_major: u8 },
    Unreachable { message: String },
}

impl From<HostConnectionState> for HostStatusType {
    fn from(value: HostConnectionState) -> Self {
        match value {
            HostConnectionState::Disconnected => Self::Disconnected,
            HostConnectionState::Connecting => Self::Connecting,
            HostConnectionState::Reconnecting => Self::Reconnecting,
            HostConnectionState::Online {
                path: RemoteConnectionPath::Lan,
            } => Self::OnlineLan,
            HostConnectionState::Online {
                path: RemoteConnectionPath::Relay | RemoteConnectionPath::Offline,
            } => Self::OnlineRelay,
            HostConnectionState::Offline => Self::Offline,
            HostConnectionState::Refused => Self::Refused,
            HostConnectionState::VersionMismatch { host_major } => {
                Self::VersionMismatch { host_major }
            }
            HostConnectionState::Unreachable { message } => Self::Unreachable { message },
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct PairedHostRecordView {
    pub host_id: String,
    pub formatted_host_id: String,
    pub host_name: String,
    pub platform: String,
    pub app_version: String,
    pub lan_addresses: Vec<String>,
    pub relay_url: Option<String>,
    pub relay_fallback_urls: Vec<String>,
    pub status: HostStatusType,
    pub is_syncing: bool,
    pub paired_at_ms: u64,
    pub last_connected_at_ms: u64,
}

impl PairedHostRecordView {
    pub fn from_record(
        record: &PairedHostRecord,
        status: HostConnectionState,
        is_syncing: bool,
    ) -> Self {
        Self {
            host_id: record.host_id.as_str().to_string(),
            formatted_host_id: format_grouped_device_id(record.host_id.as_str()),
            host_name: record.host_name.clone(),
            platform: record.platform.as_str().to_string(),
            app_version: record.app_version.clone(),
            lan_addresses: record.lan_addresses.clone(),
            relay_url: record.relay.as_ref().map(|r| r.url.clone()),
            relay_fallback_urls: record
                .relay
                .as_ref()
                .map(|r| r.fallback_urls.clone())
                .unwrap_or_default(),
            status: status.into(),
            is_syncing,
            paired_at_ms: record.paired_at_ms,
            last_connected_at_ms: record.last_connected_at_ms,
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct WorkspaceRecord {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub default_provider_id: Option<String>,
    pub git_branch: Option<String>,
    pub temporary: bool,
    pub updated_at_ms: u64,
}

impl From<&RemoteWorkspaceSummary> for WorkspaceRecord {
    fn from(ws: &RemoteWorkspaceSummary) -> Self {
        Self {
            id: ws.id.as_str().to_string(),
            name: ws.name.clone(),
            root_path: ws.root_path.clone(),
            default_provider_id: ws
                .default_provider_id
                .as_ref()
                .map(|id| id.as_str().to_string()),
            git_branch: ws.git_branch.clone(),
            temporary: ws.temporary,
            updated_at_ms: ws.updated_at_ms,
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct ProviderRecord {
    pub id: String,
    pub provider_type: String,
    pub name: String,
    pub icon: Option<String>,
    pub accent_color: Option<String>,
    pub enabled: bool,
}

impl From<&RemoteProviderSummary> for ProviderRecord {
    fn from(p: &RemoteProviderSummary) -> Self {
        Self {
            id: p.id.as_str().to_string(),
            provider_type: p.provider_type.as_str().to_string(),
            name: p.name.clone(),
            icon: p.icon.clone(),
            accent_color: p.accent_color.clone(),
            enabled: p.enabled,
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct QuotaWindowRecord {
    pub id: String,
    pub window_type: String,
    pub label: String,
    pub group: Option<String>,
    pub group_description: Option<String>,
    pub used_percent: f64,
    pub resets_at_ms: Option<u64>,
    pub window_duration_mins: Option<u32>,
}

impl From<&QuotaWindow> for QuotaWindowRecord {
    fn from(w: &QuotaWindow) -> Self {
        Self {
            id: w.id.clone(),
            window_type: w.window_type.as_str().to_string(),
            label: w.label.clone(),
            group: w.group.clone(),
            group_description: w.group_description.clone(),
            used_percent: w.used_percent,
            resets_at_ms: w.resets_at_ms,
            window_duration_mins: w.window_duration_mins,
        }
    }
}

#[derive(Clone, Debug, uniffi::Enum)]
pub enum QuotaExtraUsageRecord {
    Currency {
        enabled: bool,
        currency_code: String,
        spent: Option<f64>,
        limit: Option<f64>,
        spent_percent: Option<f64>,
        balance: Option<f64>,
        disabled_reason: Option<String>,
    },
    Credits {
        enabled: bool,
        balance: Option<f64>,
        unlimited: bool,
    },
}

impl From<&QuotaExtraUsage> for QuotaExtraUsageRecord {
    fn from(extra: &QuotaExtraUsage) -> Self {
        match extra {
            QuotaExtraUsage::Currency {
                enabled,
                currency_code,
                spent,
                limit,
                spent_percent,
                balance,
                disabled_reason,
            } => Self::Currency {
                enabled: *enabled,
                currency_code: currency_code.clone(),
                spent: *spent,
                limit: *limit,
                spent_percent: *spent_percent,
                balance: *balance,
                disabled_reason: disabled_reason.clone(),
            },
            QuotaExtraUsage::Credits {
                enabled,
                balance,
                unlimited,
            } => Self::Credits {
                enabled: *enabled,
                balance: *balance,
                unlimited: *unlimited,
            },
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct ProviderQuotaRecord {
    pub provider_id: String,
    pub provider_type: String,
    pub status: String,
    pub source: Option<String>,
    pub plan_type: Option<String>,
    pub email: Option<String>,
    pub windows: Vec<QuotaWindowRecord>,
    pub extra_usage: Option<QuotaExtraUsageRecord>,
    pub checked_at_ms: u64,
    pub updated_at_ms: Option<u64>,
    pub unavailable_reason: Option<String>,
    pub error: Option<String>,
    pub retry_at_ms: Option<u64>,
}

impl From<&ProviderQuotaSnapshot> for ProviderQuotaRecord {
    fn from(q: &ProviderQuotaSnapshot) -> Self {
        Self {
            provider_id: q.provider_id.as_str().to_string(),
            provider_type: q.provider_type.as_str().to_string(),
            status: q.status.as_str().to_string(),
            source: q.source.map(|s| s.as_str().to_string()),
            plan_type: q.plan_type.clone(),
            email: q.email.clone(),
            windows: q.windows.iter().map(QuotaWindowRecord::from).collect(),
            extra_usage: q.extra_usage.as_ref().map(QuotaExtraUsageRecord::from),
            checked_at_ms: q.checked_at_ms,
            updated_at_ms: q.updated_at_ms,
            unavailable_reason: q.unavailable_reason.map(|r| r.as_str().to_string()),
            error: q.error.clone(),
            retry_at_ms: q.retry_at_ms,
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct ChatSummaryRecord {
    pub host_id: String,
    pub chat_id: String,
    pub workspace_id: String,
    pub provider_id: String,
    pub title: String,
    pub custom_title: Option<String>,
    pub display_title: String,
    pub lifecycle: String,
    pub is_archived: bool,
    pub phase: String,
    pub is_hibernated: bool,
    pub is_working: bool,
    pub needs_attention: bool,
    pub has_pending_permission: bool,
    pub has_pending_question: bool,
    pub has_pending_url_elicitation: bool,
    pub has_artifact_review: bool,
    pub has_unread: bool,
    pub active_subagent_count: u32,
    pub active_bg_task_count: u32,
    pub latest_preview: Option<String>,
    pub plan_completed: u32,
    pub plan_total: u32,
    pub changed_files_count: u32,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl ChatSummaryRecord {
    pub fn from_summary(host_id: &str, summary: &RemoteChatSummary) -> Self {
        Self {
            host_id: host_id.to_string(),
            chat_id: summary.chat_id.as_str().to_string(),
            workspace_id: summary.workspace_id.as_str().to_string(),
            provider_id: summary.provider_id.as_str().to_string(),
            title: summary.title.clone(),
            custom_title: summary.custom_title.clone(),
            display_title: summary.display_title().to_string(),
            lifecycle: summary.lifecycle.as_str().to_string(),
            is_archived: summary.lifecycle == ChatLifecycle::Archived,
            phase: format!("{:?}", summary.phase).to_ascii_lowercase(),
            is_hibernated: summary.is_hibernated,
            is_working: summary.is_working(),
            needs_attention: summary.needs_attention(),
            has_pending_permission: summary.has_pending_permission,
            has_pending_question: summary.has_pending_question,
            has_pending_url_elicitation: summary.has_pending_url_elicitation,
            has_artifact_review: summary.has_artifact_review,
            has_unread: summary.has_unread,
            active_subagent_count: summary.active_subagent_count,
            active_bg_task_count: summary.active_bg_task_count,
            latest_preview: summary.latest_preview.clone(),
            plan_completed: summary.plan_completed,
            plan_total: summary.plan_total,
            changed_files_count: summary.changed_files_count,
            created_at_ms: summary.created_at_ms,
            updated_at_ms: summary.updated_at_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FeedBlockerType {
    None,
    Permission {
        request_id: String,
        tool_name: String,
        title: String,
        options_json: String,
    },
    Question {
        request_id: String,
        title: String,
    },
    UrlElicitation {
        request_id: String,
        display_host: String,
        message: String,
    },
    ArtifactReview {
        artifact_id: String,
        title: String,
    },
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct FeedEntryRecord {
    pub host_id: String,
    pub host_name: String,
    pub workspace_name: String,
    pub provider_name: String,
    pub bucket: String,
    pub chat: ChatSummaryRecord,
    pub blocker: FeedBlockerType,
}

impl FeedEntryRecord {
    pub fn from_entry(host_id: &str, host_name: &str, entry: &RemoteFeedEntry) -> Self {
        let bucket = match entry.bucket {
            RemoteFeedBucket::NeedsYou => "needs_you",
            RemoteFeedBucket::Working => "working",
            RemoteFeedBucket::Unread => "unread",
            RemoteFeedBucket::Earlier => "earlier",
        };

        let blocker = match &entry.blocker {
            None => FeedBlockerType::None,
            Some(RemoteFeedBlocker::Permission {
                request_id,
                tool_name,
                title,
                options,
            }) => FeedBlockerType::Permission {
                request_id: request_id.clone(),
                tool_name: tool_name.clone(),
                title: title.clone(),
                options_json: serde_json::to_string(options).unwrap_or_else(|_| "[]".to_string()),
            },
            Some(RemoteFeedBlocker::Question { request_id, title }) => FeedBlockerType::Question {
                request_id: request_id.clone(),
                title: title.clone(),
            },
            Some(RemoteFeedBlocker::UrlElicitation {
                request_id,
                display_host,
                message,
            }) => FeedBlockerType::UrlElicitation {
                request_id: request_id.clone(),
                display_host: display_host.clone(),
                message: message.clone(),
            },
            Some(RemoteFeedBlocker::ArtifactReview { artifact_id, title }) => {
                FeedBlockerType::ArtifactReview {
                    artifact_id: artifact_id.clone(),
                    title: title.clone(),
                }
            }
        };

        Self {
            host_id: host_id.to_string(),
            host_name: host_name.to_string(),
            workspace_name: entry.workspace_name.clone(),
            provider_name: entry.provider_name.clone(),
            bucket: bucket.to_string(),
            chat: ChatSummaryRecord::from_summary(host_id, &entry.chat),
            blocker,
        }
    }
}

mirror_uniffi_enum!(PushType => RemotePushType {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
    ArtifactReviewNeeded,
});

mirror_uniffi_enum!(PushEnvironment => RemotePushEnvironment { Sandbox, Production });

#[derive(Clone, Debug, uniffi::Record)]
pub struct PushRegistrationRecord {
    pub endpoint: String,
    pub token: String,
    pub environment: PushEnvironment,
    pub key_base64: String,
    pub push_types: Vec<PushType>,
}

impl From<PushRegistrationRecord> for RemotePushRegistration {
    fn from(value: PushRegistrationRecord) -> Self {
        Self {
            endpoint: value.endpoint,
            token: value.token,
            environment: value.environment.into(),
            key_base64: value.key_base64,
            push_types: value.push_types.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct BlobDownloadResult {
    pub bytes: Vec<u8>,
    pub media_type: String,
}

mirror_uniffi_enum!(PromptIntent => PromptSubmitIntent { Auto, Queue, Steer });

mirror_uniffi_enum!(ArtifactAction => ArtifactReviewAction { Approve, Dismiss });

mirror_uniffi_enum!(UrlAction => UrlElicitationAction { Accept, Decline, Cancel });

mirror_uniffi_enum!(RewindScopeType => RewindScope {
    ConversationOnly,
    FilesOnly,
    ConversationAndFiles,
});

#[uniffi::export(callback_interface)]
pub trait CoreObserver: Send + Sync {
    fn hosts_changed(&self);

    fn host_data_changed(&self, host_id: String);

    fn feed_changed(&self);
}

#[uniffi::export(callback_interface)]
pub trait ChatObserver: Send + Sync {
    fn changed(&self);
}

#[uniffi::export(callback_interface)]
pub trait SubagentObserver: Send + Sync {
    fn changed(&self);
}

#[uniffi::export(callback_interface)]
pub trait BackgroundTaskObserver: Send + Sync {
    fn changed(&self);
}
