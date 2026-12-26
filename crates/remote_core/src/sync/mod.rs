//! Sans-I/O client sync state machines shared by mobile (`nmd_mobile`) and web (`nmd_web_core`).

pub use crate::sync::catalog::{
    CachedHostCatalog, CatalogSyncEffect, CatalogSyncInput, HostCatalogEntry, HostCatalogSyncEngine,
};
pub use crate::sync::chat::{ChatSyncEffect, ChatSyncEngine, ChatSyncInput};
pub use crate::sync::connection::{
    ConnectionRetryPolicy, DialFailureKind, DialRetryDecision, HOST_READY_FALLBACK_DELAY_MS,
    IDLE_HIDDEN_DETACH_MS, LAN_UPGRADE_INTERVAL_SECS, OFFLINE_BACKOFF_SECS,
    PREFACE_DROP_REFUSED_THRESHOLD, RECONNECT_BACKOFF_SECS, backoff_delay_secs, offline_backoff_ms,
    ordered_relay_urls, reconnect_backoff_ms,
};
pub use crate::sync::streams::{
    BackgroundTaskSyncEffect, BackgroundTaskSyncEngine, BackgroundTaskSyncInput,
    SubagentSyncEffect, SubagentSyncEngine, SubagentSyncInput,
};

pub mod catalog;
pub mod chat;
pub mod connection;
pub mod streams;

use nmd_base::id::DeviceId;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::protocol::{RemoteChatSummary, RemoteConnectionPath, RemoteFeedEntry};

/// Client-side host connection lifecycle shared by native transports and sync state machines.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ClientConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Reconnecting,
    Online {
        path: RemoteConnectionPath,
    },
    Offline,
    Refused,
    #[serde(rename_all = "camelCase")]
    VersionMismatch {
        host_major: u8,
    },
    Unreachable {
        message: String,
    },
}

impl ClientConnectionState {
    pub fn is_online(&self) -> bool {
        matches!(self, Self::Online { .. })
    }

    pub fn is_connecting_or_disconnected(&self) -> bool {
        matches!(
            self,
            Self::Disconnected | Self::Connecting | Self::Reconnecting
        )
    }

    pub fn is_terminal_or_offline(&self) -> bool {
        matches!(
            self,
            Self::Offline | Self::Refused | Self::VersionMismatch { .. } | Self::Unreachable { .. }
        )
    }
}

/// Returns the user-facing error message for non-transient connection failures.
pub fn connection_state_error_message(state: &ClientConnectionState) -> Option<String> {
    match state {
        ClientConnectionState::Offline => Some("Host is currently offline.".to_string()),
        ClientConnectionState::Refused => {
            Some("This device was revoked on the host. Forget and pair again.".to_string())
        }
        ClientConnectionState::VersionMismatch { host_major } => {
            Some(format!("Host uses incompatible protocol v{host_major}."))
        }
        ClientConnectionState::Unreachable { message } => Some(message.clone()),
        ClientConnectionState::Disconnected
        | ClientConnectionState::Connecting
        | ClientConnectionState::Reconnecting
        | ClientConnectionState::Online { .. } => None,
    }
}

/// Page sizes used by chat and subagent sync engines when issuing initial and older-page RPCs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncPageConfig {
    pub initial_page_size: u32,
    pub older_page_size: u32,
}

impl Default for SyncPageConfig {
    fn default() -> Self {
        Self {
            initial_page_size: 25,
            older_page_size: 40,
        }
    }
}

/// Transport or decode failure fed back to a sync state machine after an RPC finishes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncRpcError {
    pub message: String,
    #[serde(default)]
    pub channel_closed: bool,
}

impl SyncRpcError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            channel_closed: false,
        }
    }

    pub fn channel_closed(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            channel_closed: true,
        }
    }
}

/// Tagged RPC response outcome used across native and JSON/WASM sync state machine inputs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SyncRpcResult<T> {
    Ok { data: T },
    Err { error: SyncRpcError },
}

impl<T> SyncRpcResult<T> {
    pub fn ok(data: T) -> Self {
        Self::Ok { data }
    }

    pub fn err(error: SyncRpcError) -> Self {
        Self::Err { error }
    }

    pub fn into_result(self) -> Result<T, SyncRpcError> {
        match self {
            Self::Ok { data } => Ok(data),
            Self::Err { error } => Err(error),
        }
    }
}

impl<T> From<Result<T, SyncRpcError>> for SyncRpcResult<T> {
    fn from(value: Result<T, SyncRpcError>) -> Self {
        match value {
            Ok(data) => Self::Ok { data },
            Err(error) => Self::Err { error },
        }
    }
}

/// Returns `true` when a chat belongs in the remote client's chat list (main chats that are not closed).
pub fn is_remote_visible_chat(summary: &RemoteChatSummary) -> bool {
    summary.chat_type == ChatType::Main && summary.lifecycle != ChatLifecycle::Closed
}

/// Returns `true` when a feed entry belongs in the remote client's Task Feed (open main chats only).
pub fn is_remote_visible_feed_entry(entry: &RemoteFeedEntry) -> bool {
    entry.chat.chat_type == ChatType::Main && entry.chat.lifecycle == ChatLifecycle::Open
}

/// One cross-host feed entry paired with its owning host metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedFeedEntry<'a> {
    pub host_id: &'a DeviceId,
    pub host_name: &'a str,
    pub entry: &'a RemoteFeedEntry,
}

/// Filters and merges feed entries across hosts sorted NeedsYou -> Working -> Unread -> Earlier,
/// then by most recently updated chat descending.
pub fn merge_and_sort_feed_entries<'a>(
    sources: impl IntoIterator<Item = (&'a DeviceId, &'a str, &'a [RemoteFeedEntry])>,
) -> Vec<MergedFeedEntry<'a>> {
    let mut merged = Vec::new();

    for (host_id, host_name, entries) in sources {
        for entry in entries {
            if is_remote_visible_feed_entry(entry) {
                merged.push(MergedFeedEntry {
                    host_id,
                    host_name,
                    entry,
                });
            }
        }
    }

    merged.sort_by(|a, b| {
        a.entry
            .bucket
            .sort_rank()
            .cmp(&b.entry.bucket.sort_rank())
            .then_with(|| b.entry.chat.updated_at_ms.cmp(&a.entry.chat.updated_at_ms))
            .then_with(|| a.host_id.as_str().cmp(b.host_id.as_str()))
            .then_with(|| {
                a.entry
                    .chat
                    .chat_id
                    .as_str()
                    .cmp(b.entry.chat.chat_id.as_str())
            })
    });

    merged
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, DeviceId, ProviderId, WorkspaceId};
    use nmd_protocol::chat::ChatPhase;

    use super::*;
    use crate::protocol::RemoteFeedBucket;

    fn make_chat(
        id: &str,
        chat_type: ChatType,
        lifecycle: ChatLifecycle,
        updated_at_ms: u64,
    ) -> RemoteChatSummary {
        RemoteChatSummary {
            chat_id: ChatId::from(id),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("claude"),
            title: id.to_string(),
            custom_title: None,
            lifecycle,
            chat_type,
            parent_chat_id: None,
            phase: ChatPhase::Ready,
            is_hibernated: false,
            has_pending_permission: false,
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
            updated_at_ms,
        }
    }

    fn make_feed(chat: RemoteChatSummary, bucket: RemoteFeedBucket) -> RemoteFeedEntry {
        RemoteFeedEntry {
            chat,
            workspace_name: "Repo".to_string(),
            provider_name: "Claude".to_string(),
            bucket,
            blocker: None,
        }
    }

    #[test]
    fn connection_state_error_messages_match_terminal_and_offline_variants() {
        assert_eq!(
            connection_state_error_message(&ClientConnectionState::Disconnected),
            None
        );
        assert_eq!(
            connection_state_error_message(&ClientConnectionState::Connecting),
            None
        );
        assert_eq!(
            connection_state_error_message(&ClientConnectionState::Reconnecting),
            None
        );
        assert_eq!(
            connection_state_error_message(&ClientConnectionState::Online {
                path: RemoteConnectionPath::Lan,
            }),
            None
        );
        assert_eq!(
            connection_state_error_message(&ClientConnectionState::Offline).as_deref(),
            Some("Host is currently offline.")
        );
        assert_eq!(
            connection_state_error_message(&ClientConnectionState::Refused).as_deref(),
            Some("This device was revoked on the host. Forget and pair again.")
        );
        assert_eq!(
            connection_state_error_message(&ClientConnectionState::VersionMismatch {
                host_major: 4,
            })
            .as_deref(),
            Some("Host uses incompatible protocol v4.")
        );
        assert_eq!(
            connection_state_error_message(&ClientConnectionState::Unreachable {
                message: "dial failed".to_string(),
            })
            .as_deref(),
            Some("dial failed")
        );
    }

    #[test]
    fn visibility_and_feed_sorting_filter_side_closed_and_archived_entries() {
        let h1 = DeviceId::from("host-1");
        let h2 = DeviceId::from("host-2");

        let open_main = make_chat("c-open", ChatType::Main, ChatLifecycle::Open, 200);
        let archived_main = make_chat("c-arch", ChatType::Main, ChatLifecycle::Archived, 300);
        let closed_main = make_chat("c-closed", ChatType::Main, ChatLifecycle::Closed, 400);
        let side_chat = make_chat("c-side", ChatType::Side, ChatLifecycle::Open, 500);

        assert!(is_remote_visible_chat(&open_main));
        assert!(is_remote_visible_chat(&archived_main));
        assert!(!is_remote_visible_chat(&closed_main));
        assert!(!is_remote_visible_chat(&side_chat));

        let entries_h1 = vec![
            make_feed(open_main, RemoteFeedBucket::Working),
            make_feed(archived_main, RemoteFeedBucket::NeedsYou),
            make_feed(side_chat, RemoteFeedBucket::NeedsYou),
        ];

        let entries_h2 = vec![
            make_feed(
                make_chat("c-need", ChatType::Main, ChatLifecycle::Open, 150),
                RemoteFeedBucket::NeedsYou,
            ),
            make_feed(
                make_chat("c-work-new", ChatType::Main, ChatLifecycle::Open, 900),
                RemoteFeedBucket::Working,
            ),
            make_feed(closed_main, RemoteFeedBucket::Unread),
        ];

        let sorted = merge_and_sort_feed_entries([
            (&h1, "Alpha", entries_h1.as_slice()),
            (&h2, "Beta", entries_h2.as_slice()),
        ]);

        let ids: Vec<&str> = sorted
            .iter()
            .map(|item| item.entry.chat.chat_id.as_str())
            .collect();
        assert_eq!(ids, vec!["c-need", "c-work-new", "c-open"]);
    }
}
