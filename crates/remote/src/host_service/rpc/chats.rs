//! Chat lifecycle, snapshot, attach, fork, and rewind RPC handlers.

use std::collections::HashSet;
use std::slice;
use std::sync::Arc;

use nmd_base::id::{ChatId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_chat::runtime::{
    CreateChatRequest, ForkChatRequest, PreStartChatOptions, ResumeChatRequest, RewindChatRequest,
    load_prestart_chat_options,
};
use nmd_chat_core::grouper::normalize_diff_path_key;
use nmd_protocol::chat::{ChatSnapshot, RewindScope, TranscriptItem, ViewCursor, ViewSlots};
use nmd_remote_core::protocol::{
    RemoteAttachResult, RemoteComposerMetaPayload, RemoteError, RemoteErrorCode,
    RemoteItemDetailField, RemoteTranscriptItemDetail,
};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatRecord, TranscriptSliceFilter};
use serde_json::{Value, json};

use crate::host_service::compaction::{
    compact_chat_delta, compact_chat_snapshot, compact_history_page_snapshot,
    compute_composer_meta_hash, extract_item_detail, prepare_l2_tool_diff,
};
use crate::host_service::rpc::{RpcSessionState, chat_err, to_json_value};
use crate::host_service::session::spawn_chat_delta_forwarder;
use crate::host_service::{DEFAULT_CHAT_PAGE_SIZE, RemoteHostService};
use crate::ws_channel::EncryptedChannel;

pub(super) struct ResolvedChatContext {
    pub(super) provider: ProviderConfig,
    pub(super) mcp_servers: Vec<McpServerConfig>,
}

impl RemoteHostService {
    pub(super) async fn rpc_chat_create(
        &self,
        workspace_id: WorkspaceId,
        provider_id: ProviderId,
        title: Option<String>,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;
        let workspace = self.resolve_workspace(&workspace_id).await?;
        let provider = self.resolve_provider_by_id(&provider_id).await?;
        let mcp_servers = rt
            .effective_mcp_servers(&workspace_id)
            .await
            .unwrap_or_default();

        let active = rt
            .create_chat(CreateChatRequest {
                workspace_id,
                provider: provider.clone(),
                cwd: workspace.root_path,
                title,
                mcp_servers,
                allow_html_file_read: true,
                bot_session: None,
            })
            .await
            .map_err(chat_err)?;

        let _ = rt
            .apply_startup_chat_options(&active, &provider, &PreStartChatOptions::default())
            .await;

        let summary = self
            .build_chat_summary(&active.chat_id())
            .await
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::Internal, "Chat summary missing"))?;

        to_json_value(summary)
    }

    pub(crate) async fn attach_chat_for_session(
        &self,
        chat_id: ChatId,
        since_revision: Option<u64>,
        page_size: Option<u32>,
        session: &mut RpcSessionState,
    ) -> Result<RemoteAttachResult, RemoteError> {
        let rt = &self.inner.runtime;
        let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
        self.inner.unread_chats.lock().remove(&chat_id);

        if let Some(prev) = session.attached_chats.remove(&chat_id) {
            prev.abort();
        }

        let (attach_result, delta_rx) = if let Some(since_rev) = since_revision
            && let Some((mut deltas, current_revision, rx)) =
                rt.attach_chat_since(&chat_id, since_rev).await
        {
            for delta in &mut deltas {
                self.enrich_chat_delta_config_options(delta).await;
                compact_chat_delta(delta);
            }

            (
                RemoteAttachResult::Catchup {
                    deltas,
                    current_revision,
                },
                rx,
            )
        } else {
            let (mut snapshot, rx) = rt
                .attach_chat(&chat_id, Some(limit))
                .await
                .map_err(chat_err)?;

            self.enrich_snapshot_config_options(&chat_id, &mut snapshot)
                .await;
            compact_chat_snapshot(&mut snapshot);

            (
                RemoteAttachResult::Snapshot {
                    snapshot: Box::new(snapshot),
                },
                rx,
            )
        };

        let forward_handle = spawn_chat_delta_forwarder(
            self.clone(),
            Arc::clone(&session.event_sink),
            delta_rx,
            session.path,
        );
        session.attached_chats.insert(chat_id, forward_handle);

        Ok(attach_result)
    }

    pub(super) async fn rpc_chat_attach(
        &self,
        _channel: &EncryptedChannel,
        chat_id: ChatId,
        since_revision: Option<u64>,
        page_size: Option<u32>,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let attach_result = self
            .attach_chat_for_session(chat_id, since_revision, page_size, session)
            .await?;

        to_json_value(attach_result)
    }

    pub(super) async fn rpc_chat_load_page(
        &self,
        chat_id: ChatId,
        before_index: u32,
        page_size: Option<u32>,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;
        let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;

        let page = rt
            .load_history_page_before(&chat_id, before_index as i64, limit)
            .await
            .map_err(chat_err)?;
        let revision = rt
            .chat_snapshot(&chat_id, Some(1))
            .await
            .map_or(0, |snap| snap.cursor.revision);
        let start_index = page.cursor_start_index();
        let end_index = start_index.saturating_add(page.items.len());

        let mut snapshot = ChatSnapshot {
            chat_id,
            cursor: ViewCursor {
                revision,
                start_index,
                end_index,
                total_items: page.total_items.max(end_index),
            },
            items: page.items,
            slots: ViewSlots::default(),
        };
        compact_history_page_snapshot(&mut snapshot);

        to_json_value(snapshot)
    }

    pub(super) async fn rpc_chat_get_composer_meta(
        &self,
        chat_id: ChatId,
    ) -> Result<Value, RemoteError> {
        let mut snapshot =
            if let Some(live) = self.inner.runtime.chat_snapshot(&chat_id, Some(0)).await {
                live
            } else {
                ChatSnapshot {
                    chat_id: chat_id.clone(),
                    cursor: ViewCursor::default(),
                    items: Vec::new(),
                    slots: ViewSlots::default(),
                }
            };

        self.enrich_snapshot_config_options(&chat_id, &mut snapshot)
            .await;

        let composer_meta_hash =
            compute_composer_meta_hash(&snapshot.slots.config_options, &snapshot.slots.commands);

        to_json_value(RemoteComposerMetaPayload {
            chat_id,
            composer_meta_hash,
            config_options: snapshot.slots.config_options,
            commands: snapshot.slots.commands,
        })
    }

    pub(super) async fn rpc_chat_outline(
        &self,
        chat_id: ChatId,
        before_turn: Option<u32>,
        limit: Option<u32>,
    ) -> Result<Value, RemoteError> {
        const DEFAULT_OUTLINE_LIMIT: usize = 100;
        const MAX_OUTLINE_LIMIT: usize = 500;

        let mut outline = self
            .inner
            .runtime
            .outline(&chat_id)
            .await
            .map_err(chat_err)?;

        if let Some(before) = before_turn {
            outline.entries.retain(|entry| entry.turn < before);
        }

        let max_entries = limit
            .map(|n| (n as usize).clamp(1, MAX_OUTLINE_LIMIT))
            .unwrap_or(DEFAULT_OUTLINE_LIMIT);

        if outline.entries.len() > max_entries {
            let keep_from = outline.entries.len() - max_entries;
            outline.entries.drain(..keep_from);
            outline.has_more = true;
        }

        to_json_value(outline)
    }

    pub(super) async fn load_full_chat_items_by_ids(
        &self,
        chat_id: &ChatId,
        item_ids: &[TranscriptItemId],
    ) -> Result<Vec<TranscriptItem>, RemoteError> {
        const MAX_DETAIL_BATCH: usize = 32;

        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let bounded: Vec<TranscriptItemId> =
            item_ids.iter().take(MAX_DETAIL_BATCH).cloned().collect();
        let wanted: HashSet<&TranscriptItemId> = bounded.iter().collect();

        let mut found = Vec::with_capacity(bounded.len());
        let mut seen = HashSet::with_capacity(bounded.len());

        if let Some(snapshot) = self.inner.runtime.chat_snapshot(chat_id, None).await {
            for item in snapshot.items {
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

            let db_items = self
                .inner
                .runtime
                .db()
                .read(move |db| db.get_transcript_items_by_ids(&cid, &missing))
                .await
                .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

            for item in db_items {
                if seen.insert(item.id().clone()) {
                    found.push(item);
                }
            }
        }

        Ok(found)
    }

    pub(super) async fn rpc_chat_get_item_details(
        &self,
        chat_id: ChatId,
        item_ids: Vec<TranscriptItemId>,
        fields: Vec<RemoteItemDetailField>,
    ) -> Result<Value, RemoteError> {
        let items = self
            .load_full_chat_items_by_ids(&chat_id, &item_ids)
            .await?;

        let details: Vec<RemoteTranscriptItemDetail> = items
            .iter()
            .filter_map(|item| extract_item_detail(item, &fields))
            .collect();

        to_json_value(details)
    }

    pub(super) async fn rpc_chat_get_tool_diff(
        &self,
        chat_id: ChatId,
        item_id: TranscriptItemId,
        path: String,
        include_full_texts: bool,
    ) -> Result<Value, RemoteError> {
        let items = self
            .load_full_chat_items_by_ids(&chat_id, slice::from_ref(&item_id))
            .await?;

        let target_key = normalize_diff_path_key(&path);

        let Some(TranscriptItem::ToolCall(tool)) = items.into_iter().next() else {
            return Err(RemoteError::new(
                RemoteErrorCode::NotFound,
                "Tool call item not found",
            ));
        };

        let Some(diff) = tool.diffs.as_ref().and_then(|diffs| {
            diffs
                .iter()
                .find(|entry| normalize_diff_path_key(&entry.path) == target_key)
                .or_else(|| diffs.iter().find(|entry| entry.path == path))
        }) else {
            return Err(RemoteError::new(
                RemoteErrorCode::NotFound,
                "Tool diff not found for path",
            ));
        };

        to_json_value(prepare_l2_tool_diff(diff, include_full_texts))
    }

    pub(super) async fn rpc_chat_fork(
        &self,
        chat_id: ChatId,
        target_turn: Option<u32>,
    ) -> Result<Value, RemoteError> {
        let ctx = self.resolve_chat_context(&chat_id).await?;
        let max_seq_inclusive = self.resolve_fork_max_seq(&chat_id, target_turn).await?;

        let forked = self
            .inner
            .runtime
            .fork_chat(ForkChatRequest {
                source_chat_id: chat_id,
                provider: ctx.provider,
                max_seq_inclusive,
                mcp_servers: ctx.mcp_servers,
                allow_html_file_read: true,
            })
            .await
            .map_err(chat_err)?;

        let summary = self
            .build_chat_summary(&forked.chat_id())
            .await
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::Internal, "Fork summary missing"))?;

        to_json_value(summary)
    }

    pub(super) async fn rpc_chat_rewind(
        &self,
        chat_id: ChatId,
        target_turn: u32,
        scope: RewindScope,
    ) -> Result<Value, RemoteError> {
        let ctx = self.resolve_chat_context(&chat_id).await?;

        let outcome = self
            .inner
            .runtime
            .rewind_chat(RewindChatRequest {
                chat_id,
                target_turn,
                scope,
                provider: ctx.provider,
                mcp_servers: ctx.mcp_servers,
                allow_html_file_read: true,
            })
            .await
            .map_err(chat_err)?;

        Ok(json!({
            "ok": true,
            "targetTurn": outcome.target_turn,
            "restoredPromptText": outcome.restored_prompt.map(|draft| draft.text),
            "filesChanged": outcome.files_changed,
        }))
    }

    async fn resolve_fork_max_seq(
        &self,
        chat_id: &ChatId,
        target_turn: Option<u32>,
    ) -> Result<Option<usize>, RemoteError> {
        let Some(turn) = target_turn else {
            return Ok(None);
        };

        // Resolve 1-based turn boundaries in SQLite instead of using turn index as seq.
        let chat_id_read = chat_id.clone();

        let (total_items, slice) = self
            .inner
            .runtime
            .db()
            .read(move |db| {
                let total = db.get_transcript_tail(&chat_id_read, 1)?.total_items;

                let slice = db.get_transcript_slice(
                    &chat_id_read,
                    &TranscriptSliceFilter {
                        max_turn: Some(turn),
                        through_item_id: None,
                    },
                )?;

                Ok((total, slice))
            })
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        if slice.items.is_empty() && total_items > 0 {
            return Err(RemoteError::new(
                RemoteErrorCode::NotFound,
                format!("Turn {turn} not found in source chat"),
            ));
        }

        Ok(usize::try_from(slice.max_seq).ok())
    }

    pub(super) async fn resolve_chat_context(
        &self,
        chat_id: &ChatId,
    ) -> Result<ResolvedChatContext, RemoteError> {
        let rt = &self.inner.runtime;

        let record = rt
            .get_chat(chat_id)
            .await
            .map_err(chat_err)?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;
        let provider = self.resolve_chat_provider(&record).await?;
        let mcp_servers = rt
            .effective_mcp_servers(&record.workspace_id)
            .await
            .unwrap_or_default();

        Ok(ResolvedChatContext {
            provider,
            mcp_servers,
        })
    }

    pub(super) async fn resume_chat_for_rpc(&self, chat_id: &ChatId) -> Result<(), RemoteError> {
        let rt = &self.inner.runtime;
        let was_live = rt.is_chat_live(chat_id);
        let ctx = self.resolve_chat_context(chat_id).await?;
        let pre_start = load_prestart_chat_options(rt.db(), chat_id).await;
        rt.begin_resume_chat(chat_id);

        let active = rt
            .resume_chat(ResumeChatRequest {
                chat_id: chat_id.clone(),
                provider: ctx.provider.clone(),
                mcp_servers: ctx.mcp_servers,
                allow_html_file_read: true,
                bot_context: None,
            })
            .await
            .map_err(chat_err)?;

        if !was_live {
            let _ = rt
                .apply_startup_chat_options(&active, &ctx.provider, &pre_start)
                .await;
        }

        Ok(())
    }

    pub(super) async fn ensure_chat_live(&self, chat_id: &ChatId) -> Result<(), RemoteError> {
        if self.inner.runtime.is_chat_live(chat_id) {
            return Ok(());
        }
        self.resume_chat_for_rpc(chat_id).await
    }

    pub(crate) async fn resolve_chat_provider(
        &self,
        record: &ChatRecord,
    ) -> Result<ProviderConfig, RemoteError> {
        if let Some(provider_id) = record.provider_id.as_ref()
            && let Ok(provider) = self.resolve_provider_by_id(provider_id).await
        {
            return Ok(provider);
        }

        let providers = self
            .inner
            .runtime
            .list_providers()
            .await
            .map_err(chat_err)?;

        providers
            .into_iter()
            .find(|p| p.ty() == record.provider_type)
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Provider not found"))
    }
}
