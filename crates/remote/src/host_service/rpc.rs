//! Remote RPC command dispatcher, binary blob upload completion, and live chat resolution.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gpui_tokio::run_blocking;
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{BackgroundTaskId, BlobId, ChatId, DeviceId, SubagentId};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::{CreateChatRequest, ForkChatRequest, ResumeChatRequest, RewindChatRequest};
use nmd_protocol::chat::{
    ArtifactStatus, BlobRef, ChatSnapshot, PermissionDecision, QuestionDecision,
    StoredComposerDraft, UrlDecision, ViewCursor, ViewSlots,
};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_remote_core::protocol::{
    ArtifactReviewAction, PromptSubmitIntent, RemoteAttachResult, RemoteBlobPutResult,
    RemoteCommand, RemoteError, RemoteErrorCode, RemoteHostConfigPatch, RemoteResponseResult,
    UrlElicitationAction,
};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatRecord, RemoteDevicePushUpdate, TranscriptSliceFilter};
use nmd_storage::utils::sha256_hex;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tracing::warn;

use super::session::{spawn_bgtask_poller, spawn_chat_patch_forwarder, spawn_subagent_forwarder};
use super::{DEFAULT_CHAT_PAGE_SIZE, PendingBlobUpload, RemoteHostService, now_ms};
use crate::push_sender::push_key_aad;
use crate::ws_channel::EncryptedChannel;

impl RemoteHostService {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_rpc_command(
        &self,
        device_id: &DeviceId,
        channel: &EncryptedChannel,
        command: RemoteCommand,
        attached_chats: &mut HashMap<ChatId, JoinHandle<()>>,
        attached_subagents: &mut HashMap<(ChatId, SubagentId), JoinHandle<()>>,
        attached_bgtasks: &mut HashMap<(ChatId, BackgroundTaskId), JoinHandle<()>>,
        pending_uploads: &mut HashMap<u64, PendingBlobUpload>,
    ) -> RemoteResponseResult {
        match self
            .dispatch_rpc(
                device_id,
                channel,
                command,
                attached_chats,
                attached_subagents,
                attached_bgtasks,
                pending_uploads,
            )
            .await
        {
            Ok(data) => RemoteResponseResult::Ok { data },
            Err(error) => RemoteResponseResult::Err { error },
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_rpc(
        &self,
        device_id: &DeviceId,
        channel: &EncryptedChannel,
        command: RemoteCommand,
        attached_chats: &mut HashMap<ChatId, JoinHandle<()>>,
        attached_subagents: &mut HashMap<(ChatId, SubagentId), JoinHandle<()>>,
        attached_bgtasks: &mut HashMap<(ChatId, BackgroundTaskId), JoinHandle<()>>,
        pending_uploads: &mut HashMap<u64, PendingBlobUpload>,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;

        match command {
            RemoteCommand::Ping => Ok(json!({ "ok": true, "atMs": now_ms() })),
            RemoteCommand::HostInfo => to_json_value(self.build_host_info().await),
            RemoteCommand::HostRename { name } => {
                let status = self
                    .update_config(RemoteHostConfigPatch {
                        device_name: Some(name),
                        ..RemoteHostConfigPatch::default()
                    })
                    .await
                    .map_err(|err| {
                        RemoteError::new(RemoteErrorCode::BadRequest, err.to_string())
                    })?;

                Ok(json!({ "hostName": status.device_name }))
            }
            RemoteCommand::WorkspaceList => to_json_value(self.list_remote_workspaces().await),
            RemoteCommand::WorkspaceSearchFiles {
                workspace_id,
                query,
                limit,
            } => {
                let workspace = rt
                    .list_workspaces()
                    .await
                    .map_err(chat_err)?
                    .into_iter()
                    .find(|ws| ws.id == workspace_id)
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Workspace not found")
                    })?;

                let max_results = limit.unwrap_or(25).clamp(1, 100) as usize;
                let result = rt
                    .file_index()
                    .search(&workspace, &query, max_results)
                    .await;

                to_json_value(result.files)
            }
            RemoteCommand::ProviderList => to_json_value(self.list_remote_providers().await),
            RemoteCommand::ProviderGetQuotas => to_json_value(rt.get_provider_quotas()),
            RemoteCommand::ProviderRefreshQuota { provider_id, force } => {
                let quotas = rt
                    .refresh_provider_quota(provider_id, force)
                    .await
                    .map_err(chat_err)?;
                to_json_value(quotas)
            }
            RemoteCommand::FeedSnapshot => to_json_value(self.build_feed_snapshot().await),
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
                let workspace = rt
                    .list_workspaces()
                    .await
                    .map_err(chat_err)?
                    .into_iter()
                    .find(|ws| ws.id == workspace_id)
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Workspace not found")
                    })?;

                let provider = rt
                    .list_providers()
                    .await
                    .map_err(chat_err)?
                    .into_iter()
                    .find(|p| p.id == provider_id)
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Provider not found")
                    })?;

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
                let record = rt
                    .get_chat(&chat_id)
                    .await
                    .map_err(chat_err)?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;
                let provider = self.resolve_chat_provider(&record).await?;
                let mcp_servers = rt
                    .effective_mcp_servers(&record.workspace_id)
                    .await
                    .unwrap_or_default();
                rt.begin_resume_chat(&chat_id);

                rt.resume_chat(ResumeChatRequest {
                    chat_id: chat_id.clone(),
                    provider,
                    mcp_servers,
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

                if let Some(prev) = attached_chats.remove(&chat_id) {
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
                attached_chats.insert(chat_id, forward_handle);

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
                if let Some(handle) = attached_chats.remove(&chat_id) {
                    handle.abort();
                }
                Ok(json!({ "ok": true }))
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
                Ok(json!({ "title": updated.effective_title() }))
            }
            RemoteCommand::ChatHibernate { chat_id } => {
                rt.hibernate_chat(&chat_id).await;
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ChatClose { chat_id } => {
                rt.close_chat(&chat_id).await;
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ChatArchive { chat_id } => {
                // `ChatRuntime::archive_chat` already emits `HostEvent::ChatSummaryChanged`.
                rt.archive_chat(&chat_id).await;
                ok_json()
            }
            RemoteCommand::ChatUnarchive { chat_id } => {
                // `ChatRuntime::set_chat_lifecycle` already emits `HostEvent::ChatSummaryChanged`.
                rt.set_chat_lifecycle(&chat_id, ChatLifecycle::Open)
                    .await
                    .map_err(chat_err)?;
                ok_json()
            }
            RemoteCommand::ChatDelete { chat_id } => {
                let deleted = rt.delete_chat(&chat_id).await.map_err(chat_err)?;
                Ok(json!({ "deleted": deleted }))
            }
            RemoteCommand::ChatFork {
                chat_id,
                target_turn,
            } => {
                let record = rt
                    .get_chat(&chat_id)
                    .await
                    .map_err(chat_err)?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;
                let provider = self.resolve_chat_provider(&record).await?;
                let mcp_servers = rt
                    .effective_mcp_servers(&record.workspace_id)
                    .await
                    .unwrap_or_default();

                // Resolve 1-based turn boundaries in SQLite instead of using turn index as seq.
                let max_seq_inclusive = match target_turn {
                    Some(turn) => {
                        let chat_id_read = chat_id.clone();

                        let (total_items, slice) = rt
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
                            .map_err(|err| {
                                RemoteError::new(RemoteErrorCode::Internal, err.to_string())
                            })?;

                        if slice.items.is_empty() && total_items > 0 {
                            return Err(RemoteError::new(
                                RemoteErrorCode::NotFound,
                                format!("Turn {turn} not found in source chat"),
                            ));
                        }

                        usize::try_from(slice.max_seq).ok()
                    }
                    None => None,
                };

                let forked = rt
                    .fork_chat(ForkChatRequest {
                        source_chat_id: chat_id,
                        provider,
                        max_seq_inclusive,
                        mcp_servers,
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
                let record = rt
                    .get_chat(&chat_id)
                    .await
                    .map_err(chat_err)?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;
                let provider = self.resolve_chat_provider(&record).await?;
                let mcp_servers = rt
                    .effective_mcp_servers(&record.workspace_id)
                    .await
                    .unwrap_or_default();

                let outcome = rt
                    .rewind_chat(RewindChatRequest {
                        chat_id,
                        target_turn,
                        scope,
                        provider,
                        mcp_servers,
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
            RemoteCommand::ChatMarkRead { chat_id } => {
                self.inner.unread_chats.lock().remove(&chat_id);
                self.broadcast_chat_summary(&chat_id).await;
                ok_json()
            }
            RemoteCommand::PromptSubmit {
                chat_id,
                text,
                attachments,
                references,
                intent,
            } => {
                self.ensure_chat_live(&chat_id).await?;

                match intent {
                    PromptSubmitIntent::Steer => {
                        rt.steer_prompt(&chat_id, text, attachments, references)
                            .await
                            .map_err(chat_err)?;
                    }
                    PromptSubmitIntent::Auto | PromptSubmitIntent::Queue => {
                        rt.submit_prompt(&chat_id, text, attachments, references)
                            .map_err(chat_err)?;
                    }
                }

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::TurnCancel { chat_id } => {
                rt.cancel_turn(&chat_id).await.map_err(chat_err)?;
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::QueueSteer { chat_id, item_id } => {
                rt.steer_queued_prompt(&chat_id, &item_id)
                    .await
                    .map_err(chat_err)?;
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::QueueRemove { chat_id, item_id } => {
                let removed = rt
                    .remove_queued_prompt(&chat_id, &item_id)
                    .map_err(chat_err)?;
                Ok(json!({ "removed": removed }))
            }
            RemoteCommand::QueueUpdate {
                chat_id,
                item_id,
                text,
            } => {
                let updated = rt
                    .update_queued_prompt(&chat_id, &item_id, text, Vec::new(), Vec::new())
                    .map_err(chat_err)?;
                Ok(json!({ "updated": updated }))
            }
            RemoteCommand::QueueReorder {
                chat_id,
                item_id,
                target_index,
            } => {
                let current_idx = rt
                    .chat_slots(&chat_id)
                    .and_then(|slots| slots.queued_prompts)
                    .and_then(|list| list.iter().position(|entry| entry.id == item_id))
                    .unwrap_or(target_index as usize);
                let delta = target_index as isize - current_idx as isize;
                let moved = rt
                    .move_queued_prompt(&chat_id, &item_id, delta)
                    .map_err(chat_err)?;

                Ok(json!({ "moved": moved }))
            }
            RemoteCommand::QueueSetEditing { chat_id, item_id } => {
                let updated = if let Some(id) = item_id {
                    rt.set_queued_prompt_editing(&chat_id, &id, true)
                        .map_err(chat_err)?
                } else {
                    let _ = rt.clear_queued_prompt_editing(&chat_id);
                    true
                };

                Ok(json!({ "updated": updated }))
            }
            RemoteCommand::QueuePause { chat_id } => {
                rt.pause_queue(&chat_id).map_err(chat_err)?;
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::QueueResume { chat_id } => {
                rt.resume_queue(&chat_id).map_err(chat_err)?;
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::QueueClear { chat_id } => {
                rt.clear_queue(&chat_id).map_err(chat_err)?;
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ConfigSet {
                chat_id,
                config_id,
                value,
            } => {
                self.ensure_chat_live(&chat_id).await?;
                rt.set_config_option(&chat_id, config_id, value)
                    .await
                    .map_err(chat_err)?;
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ModeSet { chat_id, mode_id } => {
                self.ensure_chat_live(&chat_id).await?;
                rt.set_mode(&chat_id, mode_id).await.map_err(chat_err)?;
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::DraftSet {
                chat_id,
                text,
                attachments,
                references,
            } => {
                let draft = StoredComposerDraft {
                    text,
                    attachments,
                    references,
                };
                rt.set_draft(&chat_id, &draft).await.map_err(chat_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::PermissionRespond {
                chat_id,
                request_id,
                option_id,
            } => {
                let decision = match option_id {
                    Some(id) => PermissionDecision::Selected { option_id: id },
                    None => PermissionDecision::Cancelled,
                };

                map_prompt_response(rt.respond_permission(&chat_id, &request_id, decision))
            }
            RemoteCommand::QuestionRespond {
                chat_id,
                request_id,
                answers,
            } => {
                let decision = match answers {
                    Some(map) => QuestionDecision::Accepted { answers: map },
                    None => QuestionDecision::Cancelled,
                };

                map_prompt_response(rt.respond_question(&chat_id, &request_id, decision).await)
            }
            RemoteCommand::UrlElicitationRespond {
                chat_id,
                request_id,
                action,
            } => {
                let decision = match action {
                    UrlElicitationAction::Accept => UrlDecision::Accepted,
                    UrlElicitationAction::Decline => UrlDecision::Declined,
                    UrlElicitationAction::Cancel => UrlDecision::Cancelled,
                };

                map_prompt_response(rt.respond_url(&chat_id, &request_id, decision))
            }
            RemoteCommand::ArtifactReview {
                chat_id,
                artifact_id,
                action,
            } => {
                self.ensure_chat_live(&chat_id).await?;

                let target_status = match action {
                    ArtifactReviewAction::Approve => ArtifactStatus::Approved,
                    ArtifactReviewAction::Dismiss => ArtifactStatus::Dismissed,
                };

                let _ = rt.set_artifact_status(&chat_id, &artifact_id, target_status);

                let title = rt
                    .chat_slots(&chat_id)
                    .and_then(|slots| slots.latest_plan_artifact)
                    .filter(|art| art.artifact_id == artifact_id)
                    .map(|art| art.title)
                    .unwrap_or(artifact_id);

                let prompt = match action {
                    ArtifactReviewAction::Approve => format!("Proceed with {title}"),
                    ArtifactReviewAction::Dismiss => format!("Dismiss plan {title}"),
                };

                rt.submit_prompt(&chat_id, prompt, Vec::new(), Vec::new())
                    .map_err(chat_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::SubagentAttach {
                chat_id,
                subagent_id,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
                let key = (chat_id.clone(), subagent_id.clone());

                if let Some(prev) = attached_subagents.remove(&key) {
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
                    attached_subagents.insert(key, handle);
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
                if let Some(handle) = attached_subagents.remove(&(chat_id, subagent_id)) {
                    handle.abort();
                }
                Ok(json!({ "ok": true }))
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

                if let Some(prev) = attached_bgtasks.remove(&key) {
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
                    attached_bgtasks.insert(key, poll_handle);
                }

                to_json_value(snapshot)
            }
            RemoteCommand::BackgroundTaskDetach { chat_id, task_id } => {
                if let Some(handle) = attached_bgtasks.remove(&(chat_id, task_id)) {
                    handle.abort();
                }
                Ok(json!({ "ok": true }))
            }
            RemoteCommand::BackgroundTaskStop { chat_id, task_id } => {
                let outcome = rt
                    .stop_background_task(&chat_id, task_id)
                    .await
                    .map_err(chat_err)?;
                to_json_value(outcome)
            }
            RemoteCommand::BlobPutInit {
                media_type,
                byte_length,
                sha256,
            } => {
                let blob_id = BlobId::from(sha256.clone());
                let blobs = Arc::clone(rt.blobs());
                let check_id = blob_id.clone();

                let already_present =
                    run_blocking(move || blobs.has(&check_id))
                        .await
                        .map_err(|err| {
                            RemoteError::new(
                                RemoteErrorCode::Internal,
                                format!("Blob lookup failed: {err}"),
                            )
                        })?;

                if already_present {
                    let result = RemoteBlobPutResult::AlreadyPresent {
                        blob: BlobRef {
                            blob_id,
                            media_type,
                            byte_length,
                        },
                    };

                    return to_json_value(result);
                }

                let transfer_id = self.inner.next_transfer_id.fetch_add(1, Ordering::Relaxed);

                pending_uploads.insert(
                    transfer_id,
                    PendingBlobUpload {
                        media_type,
                        byte_length,
                        sha256,
                    },
                );

                to_json_value(RemoteBlobPutResult::UploadReady { transfer_id })
            }
            RemoteCommand::BlobGet { blob_id } => {
                let blobs = Arc::clone(rt.blobs());

                let stored = run_blocking(move || blobs.get(&blob_id))
                    .await
                    .map_err(|err| {
                        RemoteError::new(
                            RemoteErrorCode::Internal,
                            format!("Blob read failed: {err}"),
                        )
                    })?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Blob not found"))?;

                self.spawn_binary_download(channel, stored.reference.media_type, stored.bytes)
            }
            RemoteCommand::HtmlRenderGet { render_id } => {
                let renders = Arc::clone(rt.html_renders());

                let stored = run_blocking(move || renders.get(&render_id))
                    .await
                    .map_err(|err| {
                        RemoteError::new(
                            RemoteErrorCode::Internal,
                            format!("HTML render read failed: {err}"),
                        )
                    })?
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "HTML render not found")
                    })?;

                self.spawn_binary_download(
                    channel,
                    "text/html; charset=utf-8".to_string(),
                    stored.html.into_bytes(),
                )
            }
            RemoteCommand::PushRegister { registration } => {
                let endpoint = registration.endpoint.trim().to_string();
                let parsed_endpoint = url::Url::parse(&endpoint).map_err(|_| {
                    RemoteError::new(RemoteErrorCode::BadRequest, "Invalid push endpoint URL")
                })?;

                let is_loopback_http = parsed_endpoint.scheme() == "http"
                    && matches!(
                        parsed_endpoint.host_str(),
                        Some("127.0.0.1" | "localhost" | "[::1]")
                    );

                if parsed_endpoint.scheme() != "https" && !is_loopback_http {
                    return Err(RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "Push endpoint must use HTTPS",
                    ));
                }

                let raw_key = STANDARD
                    .decode(registration.key_base64.trim())
                    .map_err(|_| {
                        RemoteError::new(RemoteErrorCode::BadRequest, "Invalid push key")
                    })?;

                if raw_key.len() != 32 {
                    return Err(RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "Push key must be 32 bytes",
                    ));
                }

                let aad = push_key_aad(device_id);
                let enc_key = rt
                    .cipher()
                    .encrypt_bytes_with_aad(&raw_key, aad.as_bytes())
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                let push_update = RemoteDevicePushUpdate {
                    device_id: device_id.clone(),
                    push_endpoint: Some(endpoint),
                    push_token: Some(registration.token),
                    push_environment: Some(registration.environment),
                    push_key_enc: Some(enc_key),
                    push_types: registration.push_types,
                };

                rt.db()
                    .write(move |db| db.update_remote_paired_device_push(&push_update))
                    .await
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::PushUnregister => {
                let push_update = RemoteDevicePushUpdate {
                    device_id: device_id.clone(),
                    push_endpoint: None,
                    push_token: None,
                    push_environment: None,
                    push_key_enc: None,
                    push_types: Vec::new(),
                };

                rt.db()
                    .write(move |db| db.update_remote_paired_device_push(&push_update))
                    .await
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                Ok(json!({ "ok": true }))
            }
        }
    }

    pub(super) async fn finish_blob_upload(&self, meta: PendingBlobUpload, bytes: Vec<u8>) {
        if bytes.len() as u64 != meta.byte_length {
            warn!("discarded blob upload: byte length mismatch");
            return;
        }

        let blobs = Arc::clone(self.inner.runtime.blobs());

        let result = run_blocking(move || {
            let digest = sha256_hex(&bytes);

            if digest != meta.sha256 {
                return Err("sha256 mismatch".to_string());
            }

            blobs
                .put(&bytes, &meta.media_type)
                .map(|_| ())
                .map_err(|err| err.to_string())
        })
        .await;

        match result {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                warn!(reason = %reason, "discarded or failed storing uploaded blob");
            }
            Err(err) => {
                warn!(error = %err, "blob upload worker panicked");
            }
        }
    }

    pub(super) async fn ensure_chat_live(&self, chat_id: &ChatId) -> Result<(), RemoteError> {
        let rt = &self.inner.runtime;

        if rt.is_chat_live(chat_id) {
            return Ok(());
        }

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
        rt.begin_resume_chat(chat_id);

        rt.resume_chat(ResumeChatRequest {
            chat_id: chat_id.clone(),
            provider,
            mcp_servers,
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
        if let Some(provider_id) = record.provider_id.clone()
            && let Some(provider) = self
                .inner
                .runtime
                .db()
                .read(move |db| db.get_provider_redacted(&provider_id))
                .await
                .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?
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

fn ok_json() -> Result<Value, RemoteError> {
    Ok(json!({ "ok": true }))
}

fn map_prompt_response(res: Result<(), ChatError>) -> Result<Value, RemoteError> {
    match res {
        Ok(()) => Ok(json!({ "status": "resolved" })),
        Err(err)
            if matches!(
                err.code(),
                DomainErrorCode::NotFound | DomainErrorCode::AlreadyResolved
            ) =>
        {
            Ok(json!({ "status": "already_resolved" }))
        }
        Err(err) => Err(chat_err(err)),
    }
}

pub(super) fn to_json_value<T: serde::Serialize>(value: T) -> Result<Value, RemoteError> {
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
