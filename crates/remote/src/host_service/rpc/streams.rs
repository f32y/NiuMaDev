//! Subagent transcript and background task output stream attach RPC helpers.

use std::collections::HashSet;
use std::sync::Arc;

use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId, TranscriptItemId};
use nmd_protocol::chat::BackgroundTaskOutputChunk;
use nmd_remote_core::protocol::{
    RemoteBackgroundTaskOutputPage, RemoteError, RemoteErrorCode, RemoteItemDetailField,
    RemoteTranscriptItemDetail,
};
use serde_json::Value;

use crate::host_service::compaction::{compact_subagent_snapshot, extract_item_detail};
use crate::host_service::rpc::{RpcSessionState, chat_err, to_json_value};
use crate::host_service::session::{spawn_bgtask_poller, spawn_subagent_forwarder};
use crate::host_service::{DEFAULT_CHAT_PAGE_SIZE, RemoteHostService};
use crate::ws_channel::EncryptedChannel;

const DEFAULT_BGTASK_TAIL_BYTES: usize = 16 * 1024;
const DEFAULT_BGTASK_PAGE_BYTES: usize = 64 * 1024;
const MAX_BGTASK_WINDOW_BYTES: usize = 256 * 1024;

/// Slices `[start_byte..end_byte)` from an ordered list of background-task chunks on UTF-8 boundaries.
fn slice_bgtask_chunks(
    chunks: &[BackgroundTaskOutputChunk],
    start_byte: usize,
    end_byte: usize,
) -> (Vec<BackgroundTaskOutputChunk>, usize, usize) {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut actual_start = end_byte;
    let mut actual_end = start_byte;

    for chunk in chunks {
        let len = chunk.text.len();
        let chunk_end = cursor.saturating_add(len);

        if chunk_end <= start_byte {
            cursor = chunk_end;
            continue;
        }

        if cursor >= end_byte {
            break;
        }

        let mut local_start = start_byte.saturating_sub(cursor).min(len);

        while local_start < len && !chunk.text.is_char_boundary(local_start) {
            local_start += 1;
        }

        let mut local_end = end_byte.saturating_sub(cursor).min(len);

        while local_end > local_start && !chunk.text.is_char_boundary(local_end) {
            local_end -= 1;
        }

        if local_end > local_start {
            let abs_start = cursor + local_start;
            let abs_end = cursor + local_end;
            actual_start = actual_start.min(abs_start);
            actual_end = actual_end.max(abs_end);

            let mut sliced = chunk.clone();
            sliced.text = chunk.text[local_start..local_end].to_string();
            out.push(sliced);
        }

        cursor = chunk_end;
    }

    if out.is_empty() {
        (out, start_byte.min(end_byte), start_byte.min(end_byte))
    } else {
        (out, actual_start, actual_end)
    }
}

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
        tail_bytes: Option<u32>,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;
        let key = (chat_id.clone(), task_id.clone());

        if let Some(prev) = session.attached_bgtasks.remove(&key) {
            prev.abort();
        }

        let mut snapshot = rt
            .load_background_task_output(&chat_id, &task_id)
            .await
            .map_err(chat_err)?
            .ok_or_else(|| {
                RemoteError::new(RemoteErrorCode::NotFound, "Background task not found")
            })?;

        let full_chunks = snapshot.chunks.clone();

        if snapshot.streaming {
            let poll_handle = spawn_bgtask_poller(
                Arc::clone(rt),
                Arc::clone(&session.event_sink),
                chat_id,
                task_id,
                full_chunks.clone(),
                snapshot.summary.clone(),
            );
            session.attached_bgtasks.insert(key, poll_handle);
        }

        let total_bytes: usize = full_chunks.iter().map(|c| c.text.len()).sum();
        let window_limit = tail_bytes
            .map(|n| (n as usize).clamp(1024, MAX_BGTASK_WINDOW_BYTES))
            .unwrap_or(DEFAULT_BGTASK_TAIL_BYTES);

        snapshot.total_bytes = total_bytes as u64;

        if total_bytes > window_limit {
            let target_start = total_bytes.saturating_sub(window_limit);
            let (sliced, actual_start, _) =
                slice_bgtask_chunks(&full_chunks, target_start, total_bytes);
            snapshot.chunks = sliced;
            snapshot.window_start_bytes = actual_start as u64;
            snapshot.has_earlier = actual_start > 0;
        } else {
            snapshot.window_start_bytes = 0;
            snapshot.has_earlier = false;
        }

        to_json_value(snapshot)
    }

    pub(super) async fn rpc_bgtask_load_output(
        &self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        before_offset_bytes: u64,
        max_bytes: Option<u32>,
    ) -> Result<Value, RemoteError> {
        let snapshot = self
            .inner
            .runtime
            .load_background_task_output(&chat_id, &task_id)
            .await
            .map_err(chat_err)?
            .ok_or_else(|| {
                RemoteError::new(RemoteErrorCode::NotFound, "Background task not found")
            })?;

        let total_bytes: usize = snapshot.chunks.iter().map(|c| c.text.len()).sum();
        let limit = max_bytes
            .map(|n| (n as usize).clamp(1024, MAX_BGTASK_WINDOW_BYTES))
            .unwrap_or(DEFAULT_BGTASK_PAGE_BYTES);
        let end_byte = (before_offset_bytes as usize).min(total_bytes);
        let start_byte = end_byte.saturating_sub(limit);
        let (chunks, actual_start, actual_end) =
            slice_bgtask_chunks(&snapshot.chunks, start_byte, end_byte);

        to_json_value(RemoteBackgroundTaskOutputPage {
            chat_id,
            task_id,
            chunks,
            window_start_bytes: actual_start as u64,
            window_end_bytes: actual_end as u64,
            total_bytes: total_bytes as u64,
            has_earlier: actual_start > 0,
        })
    }
}
