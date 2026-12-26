//! Flat UniFFI records, enums, JSON payload views, and callback interfaces for `NiuMaDevCore`.

use nmd_protocol::chat::RewindScope as ProtocolRewindScope;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_remote::{HostConnectionState, NetworkPreference, PairedHostRecord};
use nmd_remote_core::format_grouped_device_id;
use nmd_remote_core::protocol::{
    ArtifactReviewAction, PromptSubmitIntent, RemoteChatSummary, RemoteConnectionPath,
    RemoteFeedBlocker, RemoteFeedBucket, RemoteFeedEntry, RemoteProviderSummary,
    RemotePushEnvironment, RemotePushRegistration, RemotePushType, RemoteWorkspaceSummary,
    UrlElicitationAction,
};
use serde::Serialize;

macro_rules! mirror_uniffi_enum {
    ($name:ident => $target:ty { $( $variant:ident ),+ $(,)? }) => {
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

macro_rules! mirror_uniffi_record_field {
    ($src:ident, $field:ident, copy) => {
        $src.$field
    };
    ($src:ident, $field:ident, clone) => {
        $src.$field.clone()
    };
    ($src:ident, $field:ident, str) => {
        $src.$field.as_str().to_string()
    };
    ($src:ident, $field:ident, opt_str) => {
        $src.$field.as_ref().map(|v| v.as_str().to_string())
    };
    ($src:ident, $field:ident, into) => {
        $src.$field.into()
    };
    ($src:ident, $field:ident, vec_into) => {
        $src.$field.into_iter().map(Into::into).collect()
    };
    ($src:ident, $field:ident, expr($expr:expr)) => {
        $expr
    };
}

macro_rules! mirror_uniffi_record {
    (@def $(#[$meta:meta])* $name:ident { $( $field:ident : $ty:ty ),+ }) => {
        $(#[$meta])*
        #[derive(Clone, Debug, uniffi::Record)]
        pub struct $name {
            $( pub $field: $ty, )+
        }
    };
    (
        $(#[$meta:meta])*
        pub struct $name:ident <= &$source:ty {
            $( $field:ident : $ty:ty => $conv:tt $( ($expr:expr) )? ),+ $(,)?
        }
    ) => {
        mirror_uniffi_record!(@def $(#[$meta])* $name { $( $field: $ty ),+ });

        impl From<&$source> for $name {
            fn from(src: &$source) -> Self {
                Self { $( $field: mirror_uniffi_record_field!(src, $field, $conv $( ($expr) )?), )+ }
            }
        }
    };
    (
        $(#[$meta:meta])*
        pub struct $name:ident => $target:ty {
            $( $field:ident : $ty:ty => $conv:tt $( ($expr:expr) )? ),+ $(,)?
        }
    ) => {
        mirror_uniffi_record!(@def $(#[$meta])* $name { $( $field: $ty ),+ });

        impl From<$name> for $target {
            fn from(src: $name) -> Self {
                Self { $( $field: mirror_uniffi_record_field!(src, $field, $conv $( ($expr) )?), )+ }
            }
        }
    };
    (
        $(#[$meta:meta])*
        pub struct $name:ident :: $ctor:ident ( $src:ident : &$source:ty $(, $arg:ident : $arg_ty:ty )* ) {
            $( $field:ident : $ty:ty => $conv:tt $( ($expr:expr) )? ),+ $(,)?
        }
    ) => {
        mirror_uniffi_record!(@def $(#[$meta])* $name { $( $field: $ty ),+ });

        impl $name {
            pub fn $ctor($src: &$source $(, $arg: $arg_ty )*) -> Self {
                Self { $( $field: mirror_uniffi_record_field!($src, $field, $conv $( ($expr) )?), )+ }
            }
        }
    };
}

macro_rules! forward_remote_cmds {
    (
        host $ty:ty => {
            $(
                $fn_name:ident ( $host_id:ident : String $(, $arg:ident : $arg_ty:ty )* )
                    via $dispatch:ident => $cmd:expr
            );+ $(;)?
        }
    ) => {
        #[uniffi::export]
        impl $ty {
            $(
                pub fn $fn_name(&self, $host_id: String $(, $arg: $arg_ty )*) -> Result<(), MobileError> {
                    self.$dispatch($host_id, $cmd)
                }
            )+
        }
    };
    (
        host_chat $ty:ty => {
            $(
                $fn_name:ident ( $( $arg:ident : $arg_ty:ty ),* )
                    via $dispatch:ident => $variant:ident { $( $field:ident $( : $val:expr )? ),* $(,)? }
            );+ $(;)?
        }
    ) => {
        #[uniffi::export]
        impl $ty {
            $(
                pub fn $fn_name(&self, host_id: String, chat_id: String $(, $arg: $arg_ty )*) -> Result<(), MobileError> {
                    self.$dispatch(host_id, RemoteCommand::$variant {
                        chat_id: ChatId::from(chat_id),
                        $( $field $( : $val )?, )*
                    })
                }
            )+
        }
    };
    (
        session $ty:ty => {
            $(
                $fn_name:ident ( $( $arg:ident : $arg_ty:ty ),* )
                    => $variant:ident { $( $field:ident $( : $val:expr )? ),* $(,)? }
            );+ $(;)?
        }
    ) => {
        #[uniffi::export]
        impl $ty {
            $(
                pub fn $fn_name(&self $(, $arg: $arg_ty )*) -> Result<(), MobileError> {
                    self.base.send_unit(RemoteCommand::$variant {
                        chat_id: self.base.chat_id.clone(),
                        $( $field $( : $val )?, )*
                    })
                }
            )+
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

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum HostStatusPayload<'a> {
    Disconnected,
    Connecting,
    Reconnecting,
    OnlineLan,
    OnlineRelay,
    Offline,
    Refused,
    #[serde(rename_all = "camelCase")]
    VersionMismatch {
        host_major: u8,
    },
    Unreachable {
        message: &'a str,
    },
}

impl<'a> From<&'a HostConnectionState> for HostStatusPayload<'a> {
    fn from(value: &'a HostConnectionState) -> Self {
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
            HostConnectionState::VersionMismatch { host_major } => Self::VersionMismatch {
                host_major: *host_major,
            },
            HostConnectionState::Unreachable { message } => Self::Unreachable { message },
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PairedHostPayload<'a> {
    pub host_id: &'a str,
    pub formatted_host_id: String,
    pub host_name: &'a str,
    pub platform: &'a str,
    pub app_version: &'a str,
    pub lan_addresses: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<&'a str>,
    pub relay_fallback_urls: &'a [String],
    pub status: HostStatusPayload<'a>,
    pub is_syncing: bool,
    pub paired_at_ms: u64,
    pub last_connected_at_ms: u64,
}

impl<'a> PairedHostPayload<'a> {
    pub(crate) fn from_record(
        record: &'a PairedHostRecord,
        status: &'a HostConnectionState,
        is_syncing: bool,
    ) -> Self {
        Self {
            host_id: record.host_id.as_str(),
            formatted_host_id: format_grouped_device_id(record.host_id.as_str()),
            host_name: &record.host_name,
            platform: record.platform.as_str(),
            app_version: &record.app_version,
            lan_addresses: &record.lan_addresses,
            relay_url: record.relay.as_ref().map(|r| r.url.as_str()),
            relay_fallback_urls: record
                .relay
                .as_ref()
                .map(|r| r.fallback_urls.as_slice())
                .unwrap_or(&[]),
            status: status.into(),
            is_syncing,
            paired_at_ms: record.paired_at_ms,
            last_connected_at_ms: record.last_connected_at_ms,
        }
    }
}

mirror_uniffi_record!(
    pub struct WorkspaceRecord <= &RemoteWorkspaceSummary {
        id: String => str,
        name: String => clone,
        root_path: String => clone,
        default_provider_id: Option<String> => opt_str,
        git_branch: Option<String> => clone,
        temporary: bool => copy,
        updated_at_ms: u64 => copy,
    }
);

mirror_uniffi_record!(
    pub struct ProviderRecord <= &RemoteProviderSummary {
        id: String => str,
        provider_type: String => str,
        name: String => clone,
        icon: Option<String> => clone,
        accent_color: Option<String> => clone,
        enabled: bool => copy,
    }
);

mirror_uniffi_record!(
    pub struct ChatSummaryRecord::from_summary(summary: &RemoteChatSummary, host_id: &str) {
        host_id: String => expr(host_id.to_string()),
        chat_id: String => str,
        workspace_id: String => str,
        provider_id: String => str,
        title: String => clone,
        custom_title: Option<String> => clone,
        display_title: String => expr(summary.display_title().to_string()),
        lifecycle: String => str,
        is_archived: bool => expr(summary.lifecycle == ChatLifecycle::Archived),
        phase: String => str,
        is_hibernated: bool => copy,
        is_working: bool => expr(summary.is_working()),
        needs_attention: bool => expr(summary.needs_attention()),
        has_pending_permission: bool => copy,
        has_pending_question: bool => copy,
        has_pending_url_elicitation: bool => copy,
        has_artifact_review: bool => copy,
        has_unread: bool => copy,
        active_subagent_count: u32 => copy,
        active_bg_task_count: u32 => copy,
        latest_preview: Option<String> => clone,
        plan_completed: u32 => copy,
        plan_total: u32 => copy,
        changed_files_count: u32 => copy,
        created_at_ms: u64 => copy,
        updated_at_ms: u64 => copy,
    }
);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FeedChatSummaryPayload<'a> {
    #[serde(flatten)]
    pub summary: &'a RemoteChatSummary,
    pub host_id: &'a str,
    pub display_title: &'a str,
    pub is_archived: bool,
    pub is_working: bool,
    pub needs_attention: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FeedEntryPayload<'a> {
    pub host_id: &'a str,
    pub host_name: &'a str,
    pub workspace_name: &'a str,
    pub provider_name: &'a str,
    pub bucket: RemoteFeedBucket,
    pub chat: FeedChatSummaryPayload<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocker: Option<&'a RemoteFeedBlocker>,
}

impl<'a> FeedEntryPayload<'a> {
    pub(crate) fn from_entry(
        host_id: &'a str,
        host_name: &'a str,
        entry: &'a RemoteFeedEntry,
    ) -> Self {
        Self {
            host_id,
            host_name,
            workspace_name: &entry.workspace_name,
            provider_name: &entry.provider_name,
            bucket: entry.bucket,
            chat: FeedChatSummaryPayload {
                summary: &entry.chat,
                host_id,
                display_title: entry.chat.display_title(),
                is_archived: entry.chat.lifecycle == ChatLifecycle::Archived,
                is_working: entry.chat.is_working(),
                needs_attention: entry.chat.needs_attention(),
            },
            blocker: entry.blocker.as_ref(),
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

mirror_uniffi_record!(
    pub struct PushRegistrationRecord => RemotePushRegistration {
        endpoint: String => copy,
        token: String => copy,
        environment: PushEnvironment => into,
        key_base64: String => copy,
        push_types: Vec<PushType> => vec_into,
    }
);

#[derive(Clone, Debug, uniffi::Record)]
pub struct BlobDownloadResult {
    pub bytes: Vec<u8>,
    pub media_type: String,
}

mirror_uniffi_enum!(PromptIntent => PromptSubmitIntent { Auto, Queue, Steer });

mirror_uniffi_enum!(ArtifactAction => ArtifactReviewAction { Approve, Dismiss });

mirror_uniffi_enum!(UrlAction => UrlElicitationAction { Accept, Decline, Cancel });

mirror_uniffi_enum!(RewindScope => ProtocolRewindScope {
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
pub trait StateObserver: Send + Sync {
    fn changed(&self);
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
    use nmd_protocol::chat::ChatPhase;
    use nmd_protocol::workspace::{ChatLifecycle, ChatType};
    use nmd_remote_core::protocol::RemoteChatSummary;

    use super::ChatSummaryRecord;

    fn sample_summary(phase: ChatPhase) -> RemoteChatSummary {
        RemoteChatSummary {
            chat_id: ChatId::from("chat-1"),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("claude"),
            title: "Test".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            chat_type: ChatType::Main,
            parent_chat_id: None,
            phase,
            is_hibernated: false,
            has_pending_permission: phase == ChatPhase::AwaitingPermission,
            has_pending_question: false,
            has_pending_url_elicitation: false,
            has_artifact_review: false,
            has_unread: false,
            active_subagent_count: 0,
            active_bg_task_count: 0,
            latest_preview: None,
            plan_completed: 0,
            plan_total: 0,
            changed_files_count: 0,
            created_at_ms: 100,
            updated_at_ms: 200,
        }
    }

    #[test]
    fn chat_summary_record_preserves_snake_case_phase_names() {
        let awaiting = ChatSummaryRecord::from_summary(
            &sample_summary(ChatPhase::AwaitingPermission),
            "host-1",
        );
        assert_eq!(awaiting.phase, "awaiting_permission");
        assert!(awaiting.is_working);
        assert!(awaiting.needs_attention);

        let auth =
            ChatSummaryRecord::from_summary(&sample_summary(ChatPhase::AuthRequired), "host-1");
        assert_eq!(auth.phase, "auth_required");
        assert!(!auth.is_working);
        assert!(!auth.needs_attention);
    }

    #[test]
    fn feed_entry_payload_serializes_remote_feed_entry_and_derived_chat_fields() {
        use nmd_remote_core::protocol::{RemoteFeedBucket, RemoteFeedEntry};
        use serde_json::Value;

        use super::FeedEntryPayload;

        let entry = RemoteFeedEntry {
            chat: sample_summary(ChatPhase::AwaitingPermission),
            workspace_name: "Repo".to_string(),
            provider_name: "Claude".to_string(),
            bucket: RemoteFeedBucket::NeedsYou,
            blocker: None,
        };

        let val: Value =
            serde_json::to_value(FeedEntryPayload::from_entry("host-1", "Studio", &entry)).unwrap();

        assert_eq!(val["hostId"], "host-1");
        assert_eq!(val["hostName"], "Studio");
        assert_eq!(val["bucket"], "needs_you");
        assert_eq!(val["chat"]["chatId"], "chat-1");
        assert_eq!(val["chat"]["chatType"], "main");
        assert_eq!(val["chat"]["lifecycle"], "open");
        assert_eq!(val["chat"]["phase"], "awaiting_permission");
        assert_eq!(val["chat"]["displayTitle"], "Test");
        assert_eq!(val["chat"]["isWorking"], true);
        assert_eq!(val["chat"]["needsAttention"], true);

        let decoded: RemoteFeedEntry = serde_json::from_value(val).unwrap();
        assert_eq!(decoded, entry);
    }
}
