//! Subagent transcript and background task output stream attach RPC helpers.

use std::sync::Arc;

use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_remote_core::protocol::{RemoteError, RemoteErrorCode};
use serde_json::Value;

use crate::host_service::rpc::{RpcSessionState, chat_err, to_json_value};
use crate::host_service::session::{spawn_bgtask_poller, spawn_subagent_forwarder};
use crate::host_service::{DEFAULT_CHAT_PAGE_SIZE, RemoteHostService};
use crate::ws_channel::EncryptedChannel;

impl RemoteHostService {
    pub(super) async fn rpc_subagent_attach(
        &self,
        channel: &EncryptedChannel,
        chat_id: ChatId,
        subagent_id: SubagentId,
        page_size: Option<u32>,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;
        let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
        let key = (chat_id.clone(), subagent_id.clone());

        if let Some(prev) = session.attached_subagents.remove(&key) {
            prev.abort();
        }

        let (snapshot, mut stream_handle) = rt
            .open_subagent(&chat_id, subagent_id.clone(), Some(limit))
            .await
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Subagent not found"))?;

        let resolved_subagent_id = snapshot.subagent_id.clone();

        if resolved_subagent_id != subagent_id
            && let Some(prev) = session
                .attached_subagents
                .remove(&(chat_id.clone(), resolved_subagent_id.clone()))
        {
            prev.abort();
        }

        if let Some(sub_rx) = stream_handle.take_receiver() {
            let resolved_key = (chat_id.clone(), resolved_subagent_id.clone());

            let handle = spawn_subagent_forwarder(
                channel.clone(),
                chat_id,
                resolved_subagent_id,
                stream_handle,
                sub_rx,
            );
            session.attached_subagents.insert(resolved_key, handle);
        }

        to_json_value(snapshot)
    }

    pub(super) async fn rpc_bgtask_attach(
        &self,
        channel: &EncryptedChannel,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;
        let key = (chat_id.clone(), task_id.clone());

        if let Some(prev) = session.attached_bgtasks.remove(&key) {
            prev.abort();
        }

        let snapshot = rt
            .load_background_task_output(&chat_id, &task_id)
            .await
            .map_err(chat_err)?
            .ok_or_else(|| {
                RemoteError::new(RemoteErrorCode::NotFound, "Background task not found")
            })?;

        if snapshot.streaming {
            let poll_handle = spawn_bgtask_poller(
                Arc::clone(rt),
                channel.clone(),
                chat_id,
                task_id,
                snapshot.chunks.clone(),
                snapshot.summary.clone(),
            );
            session.attached_bgtasks.insert(key, poll_handle);
        }

        to_json_value(snapshot)
    }
}
