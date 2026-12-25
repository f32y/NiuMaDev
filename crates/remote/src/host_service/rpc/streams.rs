//! Subagent transcript and background task output stream RPC handlers.

use std::sync::Arc;

use nmd_remote_core::protocol::{RemoteCommand, RemoteError, RemoteErrorCode};
use serde_json::Value;

use super::{RpcSessionState, chat_err, ok_response, to_json_value};
use crate::host_service::session::{spawn_bgtask_poller, spawn_subagent_forwarder};
use crate::host_service::{DEFAULT_CHAT_PAGE_SIZE, RemoteHostService};
use crate::ws_channel::EncryptedChannel;

impl RemoteHostService {
    pub(super) async fn dispatch_stream_rpc(
        &self,
        channel: &EncryptedChannel,
        command: RemoteCommand,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;

        match command {
            RemoteCommand::SubagentAttach {
                chat_id,
                subagent_id,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
                let key = (chat_id.clone(), subagent_id.clone());

                if let Some(prev) = session.attached_subagents.remove(&key) {
                    prev.abort();
                }

                let (snapshot, _stream_handle) = rt
                    .open_subagent(&chat_id, subagent_id.clone(), Some(limit))
                    .await
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Subagent not found")
                    })?;

                if let Some(sub_rx) = rt.subscribe_subagent_events(&chat_id) {
                    let handle =
                        spawn_subagent_forwarder(channel.clone(), chat_id, subagent_id, sub_rx);
                    session.attached_subagents.insert(key, handle);
                }

                to_json_value(snapshot)
            }
            RemoteCommand::SubagentLoadPage {
                chat_id,
                subagent_id,
                before_index,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;

                let page = rt
                    .load_subagent_page(&chat_id, &subagent_id, before_index as usize, limit)
                    .await
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Subagent page not found")
                    })?;

                to_json_value(page)
            }
            RemoteCommand::SubagentDetach {
                chat_id,
                subagent_id,
            } => {
                if let Some(handle) = session.attached_subagents.remove(&(chat_id, subagent_id)) {
                    handle.abort();
                }
                ok_response()
            }
            RemoteCommand::SubagentStop {
                chat_id,
                subagent_id,
            } => {
                let outcome = rt
                    .stop_subagent(&chat_id, subagent_id)
                    .await
                    .map_err(chat_err)?;
                to_json_value(outcome)
            }
            RemoteCommand::BackgroundTaskAttach { chat_id, task_id } => {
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
                        snapshot.chunks.iter().map(|c| c.text.len()).sum(),
                    );
                    session.attached_bgtasks.insert(key, poll_handle);
                }

                to_json_value(snapshot)
            }
            RemoteCommand::BackgroundTaskDetach { chat_id, task_id } => {
                if let Some(handle) = session.attached_bgtasks.remove(&(chat_id, task_id)) {
                    handle.abort();
                }
                ok_response()
            }
            RemoteCommand::BackgroundTaskStop { chat_id, task_id } => {
                let outcome = rt
                    .stop_background_task(&chat_id, task_id)
                    .await
                    .map_err(chat_err)?;
                to_json_value(outcome)
            }
            _ => unreachable!("non-stream command routed to dispatch_stream_rpc"),
        }
    }
}
