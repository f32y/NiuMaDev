//! Chat lifecycle, snapshot, attach/detach, fork, and rewind RPC handlers.

use nmd_base::id::ChatId;
use nmd_chat::runtime::{CreateChatRequest, ForkChatRequest, ResumeChatRequest, RewindChatRequest};
use nmd_protocol::chat::{ChatSnapshot, ViewCursor, ViewSlots};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_remote_core::protocol::{RemoteAttachResult, RemoteCommand, RemoteError, RemoteErrorCode};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatRecord, TranscriptSliceFilter};
use serde::Serialize;
use serde_json::Value;

use super::{RpcSessionState, chat_err, ok_response, to_json_value};
use crate::host_service::session::spawn_chat_patch_forwarder;
use crate::host_service::{DEFAULT_CHAT_PAGE_SIZE, RemoteHostService};
use crate::ws_channel::EncryptedChannel;

pub(super) struct ResolvedChatContext {
    pub(super) provider: ProviderConfig,
    pub(super) mcp_servers: Vec<McpServerConfig>,
}

#[derive(Serialize)]
struct ChatRenameResponse<'a> {
    title: &'a str,
}

#[derive(Serialize)]
struct ChatDeleteResponse {
    deleted: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatRewindResponse {
    ok: bool,
    target_turn: u32,
    restored_prompt_text: Option<String>,
    files_changed: Option<Vec<String>>,
}

impl RemoteHostService {
    pub(super) async fn dispatch_chat_rpc(
        &self,
        channel: &EncryptedChannel,
        command: RemoteCommand,
        session: &mut RpcSessionState,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;

        match command {
            RemoteCommand::ChatList { workspace_id } => {
                let mut chats = self.list_remote_chats().await;
                if let Some(ws_id) = workspace_id {
                    chats.retain(|chat| chat.workspace_id == ws_id);
                }
                to_json_value(chats)
            }
            RemoteCommand::ChatCreate {
                workspace_id,
                provider_id,
                title,
            } => {
                let workspace = self.resolve_workspace(&workspace_id).await?;
                let provider = self.resolve_provider_by_id(&provider_id).await?;
                let mcp_servers = rt
                    .effective_mcp_servers(&workspace_id)
                    .await
                    .unwrap_or_default();

                let active = rt
                    .create_chat(CreateChatRequest {
                        workspace_id,
                        provider,
                        cwd: workspace.root_path,
                        title,
                        mcp_servers,
                        allow_html_file_read: true,
                        bot_session: None,
                    })
                    .await
                    .map_err(chat_err)?;

                let summary = self
                    .build_chat_summary(&active.chat_id())
                    .await
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::Internal, "Chat summary missing")
                    })?;

                to_json_value(summary)
            }
            RemoteCommand::ChatLoad { chat_id } => {
                let ctx = self.resolve_chat_context(&chat_id).await?;
                rt.begin_resume_chat(&chat_id);

                rt.resume_chat(ResumeChatRequest {
                    chat_id: chat_id.clone(),
                    provider: ctx.provider,
                    mcp_servers: ctx.mcp_servers,
                    allow_html_file_read: true,
                    bot_context: None,
                })
                .await
                .map_err(chat_err)?;

                let summary = self
                    .build_chat_summary(&chat_id)
                    .await
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

                to_json_value(summary)
            }
            RemoteCommand::ChatGetCachedView { chat_id, page_size } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
                let snapshot = self.build_cached_chat_snapshot(&chat_id, limit).await?;
                to_json_value(snapshot)
            }
            RemoteCommand::ChatAttach {
                chat_id,
                since_revision,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
                self.inner.unread_chats.lock().remove(&chat_id);

                if let Some(prev) = session.attached_chats.remove(&chat_id) {
                    prev.abort();
                }

                let (attach_result, patch_rx) = if let Some(since_rev) = since_revision
                    && let Some((patches, current_revision, rx)) =
                        rt.attach_chat_since(&chat_id, since_rev)
                {
                    (
                        RemoteAttachResult::Catchup {
                            patches,
                            current_revision,
                        },
                        rx,
                    )
                } else {
                    let (snapshot, rx) = rt
                        .attach_chat(&chat_id, Some(limit))
                        .await
                        .map_err(chat_err)?;

                    (
                        RemoteAttachResult::Snapshot {
                            snapshot: Box::new(snapshot),
                        },
                        rx,
                    )
                };

                let forward_handle = spawn_chat_patch_forwarder(channel.clone(), patch_rx);
                session.attached_chats.insert(chat_id, forward_handle);

                to_json_value(attach_result)
            }
            RemoteCommand::ChatLoadPage {
                chat_id,
                before_index,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
                let page = rt
                    .load_history_page_before(&chat_id, before_index as i64, limit)
                    .await
                    .map_err(chat_err)?;
                let start_index = page.first_seq.unwrap_or(0).max(0) as usize;
                let end_index = start_index + page.items.len();

                let snapshot = ChatSnapshot {
                    chat_id,
                    cursor: ViewCursor {
                        revision: 0,
                        start_index,
                        end_index,
                        total_items: page.total_items,
                    },
                    items: page.items,
                    slots: ViewSlots::default(),
                };

                to_json_value(snapshot)
            }
            RemoteCommand::ChatDetach { chat_id } => {
                if let Some(handle) = session.attached_chats.remove(&chat_id) {
                    handle.abort();
                }
                ok_response()
            }
            RemoteCommand::ChatOutline { chat_id } => {
                let outline = rt.outline(&chat_id).await.map_err(chat_err)?;
                to_json_value(outline)
            }
            RemoteCommand::ChatRename { chat_id, title } => {
                let updated = rt
                    .rename_chat(&chat_id, Some(title.trim()))
                    .await
                    .map_err(chat_err)?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

                to_json_value(ChatRenameResponse {
                    title: updated.effective_title(),
                })
            }
            RemoteCommand::ChatHibernate { chat_id } => {
                rt.hibernate_chat(&chat_id).await;
                ok_response()
            }
            RemoteCommand::ChatClose { chat_id } => {
                rt.close_chat(&chat_id).await;
                ok_response()
            }
            RemoteCommand::ChatArchive { chat_id } => {
                // `ChatRuntime::archive_chat` already emits `HostEvent::ChatSummaryChanged`.
                rt.archive_chat(&chat_id).await;
                ok_response()
            }
            RemoteCommand::ChatUnarchive { chat_id } => {
                // `ChatRuntime::set_chat_lifecycle` already emits `HostEvent::ChatSummaryChanged`.
                rt.set_chat_lifecycle(&chat_id, ChatLifecycle::Open)
                    .await
                    .map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::ChatDelete { chat_id } => {
                let deleted = rt.delete_chat(&chat_id).await.map_err(chat_err)?;
                to_json_value(ChatDeleteResponse { deleted })
            }
            RemoteCommand::ChatFork {
                chat_id,
                target_turn,
            } => {
                let ctx = self.resolve_chat_context(&chat_id).await?;
                let max_seq_inclusive = self.resolve_fork_max_seq(&chat_id, target_turn).await?;

                let forked = rt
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
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::Internal, "Fork summary missing")
                    })?;

                to_json_value(summary)
            }
            RemoteCommand::ChatRewind {
                chat_id,
                target_turn,
                scope,
            } => {
                let ctx = self.resolve_chat_context(&chat_id).await?;

                let outcome = rt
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

                to_json_value(ChatRewindResponse {
                    ok: true,
                    target_turn: outcome.target_turn,
                    restored_prompt_text: outcome.restored_prompt.map(|draft| draft.text),
                    files_changed: outcome.files_changed,
                })
            }
            RemoteCommand::ChatMarkRead { chat_id } => {
                self.inner.unread_chats.lock().remove(&chat_id);
                self.broadcast_chat_summary(&chat_id).await;
                ok_response()
            }
            _ => unreachable!("non-chat command routed to dispatch_chat_rpc"),
        }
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

    pub(super) async fn ensure_chat_live(&self, chat_id: &ChatId) -> Result<(), RemoteError> {
        let rt = &self.inner.runtime;

        if rt.is_chat_live(chat_id) {
            return Ok(());
        }

        let ctx = self.resolve_chat_context(chat_id).await?;
        rt.begin_resume_chat(chat_id);

        rt.resume_chat(ResumeChatRequest {
            chat_id: chat_id.clone(),
            provider: ctx.provider,
            mcp_servers: ctx.mcp_servers,
            allow_html_file_read: true,
            bot_context: None,
        })
        .await
        .map_err(chat_err)?;

        Ok(())
    }

    pub(super) async fn resolve_chat_provider(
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
