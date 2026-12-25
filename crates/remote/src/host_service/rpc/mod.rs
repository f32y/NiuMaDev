//! Remote RPC command dispatcher, per-connection stream tracking, and shared response helpers.

mod chats;
mod host;
mod interactions;
mod media_push;
mod streams;

use std::collections::HashMap;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{BackgroundTaskId, ChatId, DeviceId, SubagentId};
use nmd_chat::error::ChatError;
use nmd_remote_core::protocol::{
    RemoteCommand, RemoteError, RemoteErrorCode, RemoteResponseResult,
};
use serde::Serialize;
use serde_json::Value;
use tokio::task::JoinHandle;

use super::{PendingBlobUpload, RemoteHostService};
use crate::ws_channel::EncryptedChannel;

/// Per-connection subscription handles and in-flight binary upload metadata.
#[derive(Default)]
pub(super) struct RpcSessionState {
    pub(super) attached_chats: HashMap<ChatId, JoinHandle<()>>,
    pub(super) attached_subagents: HashMap<(ChatId, SubagentId), JoinHandle<()>>,
    pub(super) attached_bgtasks: HashMap<(ChatId, BackgroundTaskId), JoinHandle<()>>,
    pub(super) pending_uploads: HashMap<u64, PendingBlobUpload>,
}

impl RpcSessionState {
    pub(super) fn abort_all(self) {
        for (_, task) in self.attached_chats {
            task.abort();
        }

        for (_, task) in self.attached_subagents {
            task.abort();
        }

        for (_, task) in self.attached_bgtasks {
            task.abort();
        }
    }
}

#[derive(Serialize)]
struct OkResponse {
    ok: bool,
}

impl RemoteHostService {
    pub(super) async fn handle_rpc_command(
        &self,
        device_id: &DeviceId,
        channel: &EncryptedChannel,
        command: RemoteCommand,
        session: &mut RpcSessionState,
    ) -> RemoteResponseResult {
        match self
            .dispatch_rpc(device_id, channel, command, session)
            .await
        {
            Ok(data) => RemoteResponseResult::Ok { data },
            Err(error) => RemoteResponseResult::Err { error },
        }
    }

    pub(super) async fn dispatch_rpc(
        &self,
        device_id: &DeviceId,
        channel: &EncryptedChannel,
        command: RemoteCommand,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        match command {
            RemoteCommand::Ping
            | RemoteCommand::HostInfo
            | RemoteCommand::HostRename { .. }
            | RemoteCommand::WorkspaceList
            | RemoteCommand::WorkspaceSearchFiles { .. }
            | RemoteCommand::ProviderList
            | RemoteCommand::ProviderGetQuotas
            | RemoteCommand::ProviderRefreshQuota { .. }
            | RemoteCommand::FeedSnapshot => self.dispatch_host_rpc(command).await,

            RemoteCommand::ChatList { .. }
            | RemoteCommand::ChatCreate { .. }
            | RemoteCommand::ChatLoad { .. }
            | RemoteCommand::ChatGetCachedView { .. }
            | RemoteCommand::ChatAttach { .. }
            | RemoteCommand::ChatLoadPage { .. }
            | RemoteCommand::ChatDetach { .. }
            | RemoteCommand::ChatOutline { .. }
            | RemoteCommand::ChatRename { .. }
            | RemoteCommand::ChatHibernate { .. }
            | RemoteCommand::ChatClose { .. }
            | RemoteCommand::ChatArchive { .. }
            | RemoteCommand::ChatUnarchive { .. }
            | RemoteCommand::ChatDelete { .. }
            | RemoteCommand::ChatFork { .. }
            | RemoteCommand::ChatRewind { .. }
            | RemoteCommand::ChatMarkRead { .. } => {
                self.dispatch_chat_rpc(channel, command, session).await
            }

            RemoteCommand::PromptSubmit { .. }
            | RemoteCommand::TurnCancel { .. }
            | RemoteCommand::QueueSteer { .. }
            | RemoteCommand::QueueRemove { .. }
            | RemoteCommand::QueueUpdate { .. }
            | RemoteCommand::QueueReorder { .. }
            | RemoteCommand::QueueSetEditing { .. }
            | RemoteCommand::QueuePause { .. }
            | RemoteCommand::QueueResume { .. }
            | RemoteCommand::QueueClear { .. }
            | RemoteCommand::ConfigSet { .. }
            | RemoteCommand::ModeSet { .. }
            | RemoteCommand::DraftSet { .. }
            | RemoteCommand::PermissionRespond { .. }
            | RemoteCommand::QuestionRespond { .. }
            | RemoteCommand::UrlElicitationRespond { .. }
            | RemoteCommand::ArtifactReview { .. } => self.dispatch_interaction_rpc(command).await,

            RemoteCommand::SubagentAttach { .. }
            | RemoteCommand::SubagentLoadPage { .. }
            | RemoteCommand::SubagentDetach { .. }
            | RemoteCommand::SubagentStop { .. }
            | RemoteCommand::BackgroundTaskAttach { .. }
            | RemoteCommand::BackgroundTaskDetach { .. }
            | RemoteCommand::BackgroundTaskStop { .. } => {
                self.dispatch_stream_rpc(channel, command, session).await
            }

            RemoteCommand::BlobPutInit { .. }
            | RemoteCommand::BlobGet { .. }
            | RemoteCommand::HtmlRenderGet { .. }
            | RemoteCommand::PushRegister { .. }
            | RemoteCommand::PushUnregister => {
                self.dispatch_media_push_rpc(device_id, channel, command, session)
                    .await
            }
        }
    }
}

pub(super) fn ok_response() -> Result<Value, RemoteError> {
    to_json_value(OkResponse { ok: true })
}

pub(super) fn to_json_value<T: Serialize>(value: T) -> Result<Value, RemoteError> {
    serde_json::to_value(value)
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))
}

pub(super) fn chat_err(err: ChatError) -> RemoteError {
    let msg = err.user_message();

    let code = match err.code() {
        DomainErrorCode::NotFound => RemoteErrorCode::NotFound,
        DomainErrorCode::InvalidRequest => RemoteErrorCode::BadRequest,
        DomainErrorCode::NotReady => RemoteErrorCode::Unavailable,
        _ => RemoteErrorCode::Internal,
    };

    RemoteError::new(code, msg)
}
