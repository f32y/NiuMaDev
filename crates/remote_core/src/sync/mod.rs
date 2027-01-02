//! Sans-I/O client sync state machines shared by mobile (`nmd_mobile`) and web (`nmd_web_core`).

pub use crate::sync::catalog::{
    CachedHostCatalog, CatalogSyncEffect, CatalogSyncInput, HostCatalogEntry,
    HostCatalogSyncEngine, derive_feed_entries,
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

/// Returns `true` when a chat belongs in the remote client's active sidebar chat list
/// (non-bot open main chats only; closed and archived sessions load on demand via `ChatList`).
pub fn is_remote_visible_chat(summary: &RemoteChatSummary) -> bool {
    summary.chat_type == ChatType::Main
        && summary.lifecycle == ChatLifecycle::Open
        && summary.bot_id.is_none()
}

/// Returns `true` when a feed entry belongs in the remote client's Task Feed (non-bot open main chats only).
pub fn is_remote_visible_feed_entry(entry: &RemoteFeedEntry) -> bool {
    entry.chat.chat_type == ChatType::Main
        && entry.chat.lifecycle == ChatLifecycle::Open
        && entry.chat.bot_id.is_none()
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
