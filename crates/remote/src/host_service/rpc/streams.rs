//! Subagent transcript and background task output stream attach RPC helpers.

use std::collections::HashSet;
use std::sync::Arc;

use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId, TranscriptItemId};
use nmd_remote_core::protocol::{
    RemoteError, RemoteErrorCode, RemoteItemDetailField, RemoteTranscriptItemDetail,
};
use serde_json::Value;

use crate::host_service::compaction::{compact_subagent_snapshot, extract_item_detail};
use crate::host_service::rpc::{RpcSessionState, chat_err, to_json_value};
use crate::host_service::session::{spawn_bgtask_poller, spawn_subagent_forwarder};
use crate::host_service::{DEFAULT_CHAT_PAGE_SIZE, RemoteHostService};
use crate::ws_channel::EncryptedChannel;

impl RemoteHostService {
    pub(super) async fn rpc_subagent_attach(
        &self,
        _channel: &EncryptedChannel,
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

        let (mut snapshot, mut stream_handle) = rt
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
                Arc::clone(&session.event_sink),
                chat_id,
                resolved_subagent_id,
                stream_handle,
                sub_rx,
            );
            session.attached_subagents.insert(resolved_key, handle);
        }

        compact_subagent_snapshot(&mut snapshot);

        to_json_value(snapshot)
    }

    pub(super) async fn rpc_subagent_get_item_details(
        &self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        item_ids: Vec<TranscriptItemId>,
        fields: Vec<RemoteItemDetailField>,
    ) -> Result<Value, RemoteError> {
        const MAX_DETAIL_BATCH: usize = 32;

        if item_ids.is_empty() {
            return to_json_value(Vec::<RemoteTranscriptItemDetail>::new());
        }

        let bounded: Vec<TranscriptItemId> = item_ids.into_iter().take(MAX_DETAIL_BATCH).collect();
        let wanted: HashSet<&TranscriptItemId> = bounded.iter().collect();

        let mut found = Vec::with_capacity(bounded.len());
        let mut seen = HashSet::with_capacity(bounded.len());

        if let Some((snapshot, _handle)) = self
            .inner
            .runtime
            .open_subagent(&chat_id, subagent_id.clone(), None)
            .await
        {
            for item in snapshot.view.items {
                if wanted.contains(item.id()) && seen.insert(item.id().clone()) {
                    found.push(item);
                }
            }
        }

        let missing: Vec<TranscriptItemId> = bounded
            .iter()
            .filter(|id| !seen.contains(*id))
            .cloned()
            .collect();

        if !missing.is_empty() {
            let cid = chat_id.clone();
            let sid = subagent_id.clone();

            let db_items = self
                .inner
                .runtime
                .db()
                .read(move |db| db.get_subagent_items_by_ids(&cid, &sid, &missing))
                .await
                .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

            for item in db_items {
                if seen.insert(item.id().clone()) {
                    found.push(item);
                }
            }
        }

        let details: Vec<RemoteTranscriptItemDetail> = found
            .iter()
            .filter_map(|item| extract_item_detail(item, &fields))
            .collect();

        to_json_value(details)
    }

    pub(super) async fn rpc_bgtask_attach(
        &self,
        _channel: &EncryptedChannel,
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
                Arc::clone(&session.event_sink),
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
