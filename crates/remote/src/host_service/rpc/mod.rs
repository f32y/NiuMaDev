//! Remote RPC command dispatcher, per-connection stream tracking, and shared response helpers.

mod bots;
mod chats;
mod fs;
mod git;
mod host;
mod interactions;
mod media_push;
mod streams;
mod transfers;
mod workbench;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{BackgroundTaskId, ChatId, DeviceId, SubagentId};
use nmd_chat::error::ChatError;
use nmd_protocol::chat::{PermissionDecision, QuestionDecision, StoredComposerDraft, UrlDecision};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_remote_core::protocol::{
    PromptSubmitIntent, RemoteCapabilityScopes, RemoteCommand, RemoteConnectionPath, RemoteError,
    RemoteErrorCode, RemoteHostConfigUpdate, RemoteResponseResult, UrlElicitationAction,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::host_service::compaction::compact_chat_snapshot;
use crate::host_service::resume::SessionEventSink;
use crate::host_service::rpc::bots::{
    BotAutomationUpsertRequest, BotCreateItemRequest, BotCreateRequest, BotUpdateRequest,
};
use crate::host_service::rpc::transfers::{
    ActiveDownloadStream, ActiveUploadStream, FileTransferOpenRequest,
};
use crate::host_service::rpc::workbench::{McpServerUpsertRequest, WorkspaceTrustApproveRequest};
use crate::host_service::{DEFAULT_CHAT_PAGE_SIZE, RemoteHostService, now_ms};
use crate::ws_channel::EncryptedChannel;

/// Per-connection subscription handles, live device scopes, and in-flight transfer streams.
pub(crate) struct RpcSessionState {
    pub(super) scopes: Arc<AtomicU32>,
    pub(super) path: RemoteConnectionPath,
    pub(super) event_sink: Arc<SessionEventSink>,
    pub(super) attached_chats: HashMap<ChatId, JoinHandle<()>>,
    pub(super) attached_subagents: HashMap<(ChatId, SubagentId), JoinHandle<()>>,
    pub(super) attached_bgtasks: HashMap<(ChatId, BackgroundTaskId), JoinHandle<()>>,
    next_stream_id: u32,
    active_downloads: HashMap<u32, ActiveDownloadStream>,
    active_uploads: HashMap<u32, ActiveUploadStream>,
}

impl RpcSessionState {
    pub(crate) fn new(
        scopes: Arc<AtomicU32>,
        path: RemoteConnectionPath,
        event_sink: Arc<SessionEventSink>,
    ) -> Self {
        Self {
            scopes,
            path,
            event_sink,
            attached_chats: HashMap::new(),
            attached_subagents: HashMap::new(),
            attached_bgtasks: HashMap::new(),
            next_stream_id: 2,
            active_downloads: HashMap::new(),
            active_uploads: HashMap::new(),
        }
    }

    pub(crate) fn new_with_channel(
        scopes: Arc<AtomicU32>,
        path: RemoteConnectionPath,
        channel: EncryptedChannel,
    ) -> Self {
        Self::new(scopes, path, Arc::new(SessionEventSink::new(channel)))
    }

    pub(super) fn rebind_connection(&mut self, scopes: Arc<AtomicU32>, path: RemoteConnectionPath) {
        self.scopes = scopes;
        self.path = path;
    }

    pub(super) fn abort_transfers_only(&mut self) {
        for (_, dl) in self.active_downloads.drain() {
            dl.abort();
        }

        for (_, ul) in self.active_uploads.drain() {
            ul.abort();
        }
    }

    pub(super) fn allocate_stream_id(&mut self) -> u32 {
        let id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(2).max(2);
        id
    }

    pub(super) fn current_scopes(&self) -> RemoteCapabilityScopes {
        RemoteCapabilityScopes::from_bits_truncate(self.scopes.load(Ordering::Relaxed))
    }

    pub(crate) fn abort_all(self) {
        for (_, task) in self.attached_chats {
            task.abort();
        }

        for (_, task) in self.attached_subagents {
            task.abort();
        }

        for (_, task) in self.attached_bgtasks {
            task.abort();
        }

        for (_, dl) in self.active_downloads {
            dl.abort();
        }

        for (_, ul) in self.active_uploads {
            ul.abort();
        }
    }
}

impl RemoteHostService {
    /// Returns `true` for session-independent read-only RPCs that can safely execute concurrently
    /// without mutating per-connection subscriptions/streams or reordering stateful writes.
    pub(crate) fn is_concurrent_read_only(command: &RemoteCommand) -> bool {
        matches!(
            command,
            RemoteCommand::Ping
                | RemoteCommand::HostInfo
                | RemoteCommand::WorkspaceList
                | RemoteCommand::WorkspaceSearchFiles { .. }
                | RemoteCommand::ProviderList
                | RemoteCommand::ProviderGetModels { .. }
                | RemoteCommand::ProviderGetQuotas
                | RemoteCommand::BotList
                | RemoteCommand::BotGetDetail { .. }
                | RemoteCommand::BotGetItemDetail { .. }
                | RemoteCommand::BotListItems { .. }
                | RemoteCommand::BotGetAutomationDetail { .. }
                | RemoteCommand::BotGetRunDetail { .. }
                | RemoteCommand::BotListRuns { .. }
                | RemoteCommand::BotGetFilesMeta { .. }
                | RemoteCommand::BotReadFile { .. }
                | RemoteCommand::BotListMemoryHistory { .. }
                | RemoteCommand::BotGetMemoryHistoryDetail { .. }
                | RemoteCommand::ChatList { .. }
                | RemoteCommand::ChatGetCachedView { .. }
                | RemoteCommand::ChatLoadPage { .. }
                | RemoteCommand::ChatGetItemDetails { .. }
                | RemoteCommand::ChatGetToolDiff { .. }
                | RemoteCommand::ChatGetComposerMeta { .. }
                | RemoteCommand::ChatOutline { .. }
                | RemoteCommand::SubagentLoadPage { .. }
                | RemoteCommand::SubagentGetItemDetails { .. }
                | RemoteCommand::BackgroundTaskLoadOutput { .. }
                | RemoteCommand::FsListDir { .. }
                | RemoteCommand::FsStat { .. }
                | RemoteCommand::FsReadText { .. }
                | RemoteCommand::WorkspaceGitStatus { .. }
                | RemoteCommand::WorkspaceGitDiff { .. }
                | RemoteCommand::WorkspaceGitBranches { .. }
                | RemoteCommand::SideChatList { .. }
                | RemoteCommand::ChatsSearch { .. }
                | RemoteCommand::WorkspaceListRemoved
                | RemoteCommand::WorkspaceTrustList { .. }
                | RemoteCommand::McpServerList { .. }
                | RemoteCommand::WorkbenchDiagnostics
                | RemoteCommand::RemotePeersList
        )
    }

    pub(crate) async fn handle_concurrent_read_rpc(
        &self,
        scopes: RemoteCapabilityScopes,
        command: RemoteCommand,
    ) -> RemoteResponseResult {
        match self.dispatch_read_only_rpc(scopes, command).await {
            Ok(data) => RemoteResponseResult::Ok { data },
            Err(error) => RemoteResponseResult::Err { error },
        }
    }

    async fn dispatch_read_only_rpc(
        &self,
        granted: RemoteCapabilityScopes,
        command: RemoteCommand,
    ) -> Result<Value, RemoteError> {
        if let Some(required) = command.required_scope()
            && !granted.contains(required)
        {
            return Err(RemoteError::new(
                RemoteErrorCode::Forbidden,
                format!("Device lacks required permission: {}", required.as_str()),
            ));
        }

        let rt = &self.inner.runtime;

        match command {
            RemoteCommand::Ping => Ok(json!({ "ok": true, "atMs": now_ms() })),
            RemoteCommand::HostInfo => to_json_value(self.build_host_info().await),
            RemoteCommand::WorkspaceList => to_json_value(self.list_remote_workspaces().await),
            RemoteCommand::WorkspaceSearchFiles {
                workspace_id,
                query,
                limit,
            } => {
                let workspace = self.resolve_workspace(&workspace_id).await?;
                let max_results = limit.unwrap_or(25).clamp(1, 100) as usize;
                let result = rt
                    .file_index()
                    .search(&workspace, &query, max_results)
                    .await;

                to_json_value(result.files)
            }
            RemoteCommand::ProviderList => to_json_value(self.list_remote_providers().await),
            RemoteCommand::ProviderGetModels { provider_id } => {
                to_json_value(self.get_remote_provider_models(provider_id).await)
            }
            RemoteCommand::ProviderGetQuotas => to_json_value(rt.get_provider_quotas()),
            RemoteCommand::BotList => self.rpc_bot_list().await,
            RemoteCommand::BotGetDetail { bot_id } => self.rpc_bot_get_detail(bot_id).await,
            RemoteCommand::BotGetItemDetail { item_id } => {
                self.rpc_bot_get_item_detail(item_id).await
            }
            RemoteCommand::BotListItems {
                bot_id,
                status,
                before_updated_at_ms,
                limit,
            } => {
                self.rpc_bot_list_items(bot_id, status, before_updated_at_ms, limit)
                    .await
            }
            RemoteCommand::BotGetAutomationDetail { automation_id } => {
                self.rpc_bot_get_automation_detail(automation_id).await
            }
            RemoteCommand::BotGetRunDetail { run_id } => self.rpc_bot_get_run_detail(run_id).await,
            RemoteCommand::BotListRuns {
                bot_id,
                automation_id,
                before_created_at_ms,
                limit,
            } => {
                self.rpc_bot_list_runs(bot_id, automation_id, before_created_at_ms, limit)
                    .await
            }
            RemoteCommand::BotGetFilesMeta { bot_id } => self.rpc_bot_get_files_meta(bot_id).await,
            RemoteCommand::BotReadFile {
                bot_id,
                file,
                offset_bytes,
                max_bytes,
            } => {
                self.rpc_bot_read_file(bot_id, file, offset_bytes, max_bytes)
                    .await
            }
            RemoteCommand::BotListMemoryHistory {
                bot_id,
                before_id,
                limit,
            } => {
                self.rpc_bot_list_memory_history(bot_id, before_id, limit)
                    .await
            }
            RemoteCommand::BotGetMemoryHistoryDetail { bot_id, history_id } => {
                self.rpc_bot_get_memory_history_detail(bot_id, history_id)
                    .await
            }
            RemoteCommand::ChatList {
                workspace_id,
                include_closed,
                include_archived,
                before_updated_at_ms,
                limit,
            } => {
                let chats = self
                    .list_remote_chats_filtered(
                        workspace_id,
                        include_closed,
                        include_archived,
                        before_updated_at_ms,
                        limit,
                    )
                    .await;

                to_json_value(chats)
            }
            RemoteCommand::ChatGetCachedView { chat_id, page_size } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
                to_json_value(self.build_cached_chat_snapshot(&chat_id, limit).await?)
            }
            RemoteCommand::ChatLoadPage {
                chat_id,
                before_index,
                page_size,
            } => {
                self.rpc_chat_load_page(chat_id, before_index, page_size)
                    .await
            }
            RemoteCommand::ChatGetItemDetails {
                chat_id,
                item_ids,
                fields,
            } => {
                self.rpc_chat_get_item_details(chat_id, item_ids, fields)
                    .await
            }
            RemoteCommand::ChatGetToolDiff {
                chat_id,
                item_id,
                path,
                include_full_texts,
            } => {
                self.rpc_chat_get_tool_diff(chat_id, item_id, path, include_full_texts)
                    .await
            }
            RemoteCommand::ChatGetComposerMeta { chat_id } => {
                self.rpc_chat_get_composer_meta(chat_id).await
            }
            RemoteCommand::ChatOutline {
                chat_id,
                before_turn,
                limit,
            } => self.rpc_chat_outline(chat_id, before_turn, limit).await,
            RemoteCommand::SubagentLoadPage {
                chat_id,
                subagent_id,
                before_index,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;

                let mut page = rt
                    .load_subagent_page(&chat_id, &subagent_id, before_index as usize, limit)
                    .await
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Subagent page not found")
                    })?;

                compact_chat_snapshot(&mut page);

                to_json_value(page)
            }
            RemoteCommand::SubagentGetItemDetails {
                chat_id,
                subagent_id,
                item_ids,
                fields,
            } => {
                self.rpc_subagent_get_item_details(chat_id, subagent_id, item_ids, fields)
                    .await
            }
            RemoteCommand::BackgroundTaskLoadOutput {
                chat_id,
                task_id,
                before_offset_bytes,
                max_bytes,
            } => {
                self.rpc_bgtask_load_output(chat_id, task_id, before_offset_bytes, max_bytes)
                    .await
            }
            RemoteCommand::FsListDir {
                workspace_id,
                relative_path,
                show_hidden,
                offset,
                limit,
            } => {
                self.rpc_fs_list_dir(workspace_id, relative_path, show_hidden, offset, limit)
                    .await
            }
            RemoteCommand::FsStat {
                workspace_id,
                relative_path,
            } => self.rpc_fs_stat(workspace_id, relative_path).await,
            RemoteCommand::FsReadText {
                workspace_id,
                relative_path,
                max_bytes,
                offset_bytes,
            } => {
                self.rpc_fs_read_text(workspace_id, relative_path, max_bytes, offset_bytes)
                    .await
            }
            RemoteCommand::WorkspaceGitStatus {
                workspace_id,
                limit,
                include_numstat,
            } => {
                self.rpc_workspace_git_status(workspace_id, limit, include_numstat)
                    .await
            }
            RemoteCommand::WorkspaceGitDiff {
                workspace_id,
                path,
                staged,
                max_bytes,
                offset_bytes,
            } => {
                self.rpc_workspace_git_diff(workspace_id, path, staged, max_bytes, offset_bytes)
                    .await
            }
            RemoteCommand::WorkspaceGitBranches { workspace_id } => {
                self.rpc_workspace_git_branches(workspace_id).await
            }
            RemoteCommand::SideChatList { parent_chat_id } => {
                self.rpc_side_chat_list(parent_chat_id).await
            }
            RemoteCommand::ChatsSearch {
                query,
                workspace_id,
                limit,
            } => self.rpc_chats_search(query, workspace_id, limit).await,
            RemoteCommand::WorkspaceListRemoved => self.rpc_workspace_list_removed().await,
            RemoteCommand::WorkspaceTrustList { workspace_id } => {
                self.rpc_workspace_trust_list(workspace_id).await
            }
            RemoteCommand::McpServerList { workspace_id } => {
                self.rpc_mcp_server_list(workspace_id).await
            }
            RemoteCommand::WorkbenchDiagnostics => self.rpc_workbench_diagnostics().await,
            RemoteCommand::RemotePeersList => self.rpc_remote_peers_list().await,
            _ => Err(RemoteError::new(
                RemoteErrorCode::Internal,
                "Command is not concurrent read-only",
            )),
        }
    }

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
        if let Some(required) = command.required_scope() {
            let granted = session.current_scopes();

            if !granted.contains(required) {
                return Err(RemoteError::new(
                    RemoteErrorCode::Forbidden,
                    format!("Device lacks required permission: {}", required.as_str()),
                ));
            }
        }

        let rt = &self.inner.runtime;

        match command {
            RemoteCommand::Ping => Ok(json!({ "ok": true, "atMs": now_ms() })),
            RemoteCommand::HostInfo => to_json_value(self.build_host_info().await),
            RemoteCommand::HostRename { name } => {
                let status = self
                    .update_config(RemoteHostConfigUpdate {
                        device_name: Some(name),
                        ..RemoteHostConfigUpdate::default()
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
                let workspace = self.resolve_workspace(&workspace_id).await?;
                let max_results = limit.unwrap_or(25).clamp(1, 100) as usize;
                let result = rt
                    .file_index()
                    .search(&workspace, &query, max_results)
                    .await;

                to_json_value(result.files)
            }
            RemoteCommand::ProviderList => to_json_value(self.list_remote_providers().await),
            RemoteCommand::ProviderGetModels { provider_id } => {
                to_json_value(self.get_remote_provider_models(provider_id).await)
            }
            RemoteCommand::ProviderGetQuotas => to_json_value(rt.get_provider_quotas()),
            RemoteCommand::ProviderRefreshQuota { provider_id, force } => {
                let quotas = rt
                    .refresh_provider_quota(provider_id, force)
                    .await
                    .map_err(chat_err)?;
                to_json_value(quotas)
            }
            RemoteCommand::BotList => self.rpc_bot_list().await,
            RemoteCommand::BotOpenHomeChat { bot_id } => self.rpc_bot_open_home_chat(bot_id).await,
            RemoteCommand::BotSetPaused { bot_id, paused } => {
                self.rpc_bot_set_paused(bot_id, paused).await
            }
            RemoteCommand::BotGetDetail { bot_id } => self.rpc_bot_get_detail(bot_id).await,
            RemoteCommand::BotAnswerItem {
                item_id,
                answer_text,
                expected_version,
            } => {
                self.rpc_bot_answer_item(item_id, answer_text, expected_version)
                    .await
            }
            RemoteCommand::BotUpdateItemStatus {
                item_id,
                status,
                expected_version,
            } => {
                self.rpc_bot_update_item_status(item_id, status, expected_version)
                    .await
            }
            RemoteCommand::BotSetAutomationEnabled {
                automation_id,
                enabled,
            } => {
                self.rpc_bot_set_automation_enabled(automation_id, enabled)
                    .await
            }
            RemoteCommand::BotRunAutomationNow { automation_id } => {
                self.rpc_bot_run_automation_now(automation_id).await
            }
            RemoteCommand::BotCancelAutomationRun { run_id } => {
                self.rpc_bot_cancel_automation_run(run_id).await
            }

            RemoteCommand::ChatList {
                workspace_id,
                include_closed,
                include_archived,
                before_updated_at_ms,
                limit,
            } => {
                let chats = self
                    .list_remote_chats_filtered(
                        workspace_id,
                        include_closed,
                        include_archived,
                        before_updated_at_ms,
                        limit,
                    )
                    .await;

                to_json_value(chats)
            }
            RemoteCommand::ChatCreate {
                workspace_id,
                provider_id,
                title,
            } => self.rpc_chat_create(workspace_id, provider_id, title).await,
            RemoteCommand::ChatLoad { chat_id } => {
                self.resume_chat_for_rpc(&chat_id).await?;
                let summary = self
                    .build_chat_summary(&chat_id)
                    .await
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;
                to_json_value(summary)
            }
            RemoteCommand::ChatGetCachedView { chat_id, page_size } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
                to_json_value(self.build_cached_chat_snapshot(&chat_id, limit).await?)
            }
            RemoteCommand::ChatAttach {
                chat_id,
                since_revision,
                page_size,
            } => {
                self.rpc_chat_attach(channel, chat_id, since_revision, page_size, session)
                    .await
            }
            RemoteCommand::ChatLoadPage {
                chat_id,
                before_index,
                page_size,
            } => {
                self.rpc_chat_load_page(chat_id, before_index, page_size)
                    .await
            }
            RemoteCommand::ChatGetItemDetails {
                chat_id,
                item_ids,
                fields,
            } => {
                self.rpc_chat_get_item_details(chat_id, item_ids, fields)
                    .await
            }
            RemoteCommand::ChatGetToolDiff {
                chat_id,
                item_id,
                path,
                include_full_texts,
            } => {
                self.rpc_chat_get_tool_diff(chat_id, item_id, path, include_full_texts)
                    .await
            }
            RemoteCommand::ChatGetComposerMeta { chat_id } => {
                self.rpc_chat_get_composer_meta(chat_id).await
            }
            RemoteCommand::ChatDetach { chat_id } => {
                if let Some(handle) = session.attached_chats.remove(&chat_id) {
                    handle.abort();
                }
                ok_response()
            }
            RemoteCommand::ChatOutline {
                chat_id,
                before_turn,
                limit,
            } => self.rpc_chat_outline(chat_id, before_turn, limit).await,
            RemoteCommand::ChatRename { chat_id, title } => {
                let updated = rt
                    .rename_chat(&chat_id, Some(title.trim()))
                    .await
                    .map_err(chat_err)?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;
                Ok(json!({ "title": updated.effective_title() }))
            }
            RemoteCommand::ChatSetPinned { chat_id, pinned } => {
                let now = now_ms();
                let chat_id_db = chat_id.clone();

                let changed = rt
                    .db()
                    .write(move |db| db.set_chat_pinned(&chat_id_db, pinned, now))
                    .await
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                if changed.is_some() {
                    self.broadcast_chat_summary(&chat_id).await;
                }

                Ok(json!({ "pinned": pinned }))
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
                rt.archive_chat(&chat_id).await;
                ok_response()
            }
            RemoteCommand::ChatUnarchive { chat_id } => {
                rt.set_chat_lifecycle(&chat_id, ChatLifecycle::Open)
                    .await
                    .map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::ChatDelete { chat_id } => {
                let deleted = rt.delete_chat(&chat_id).await.map_err(chat_err)?;
                Ok(json!({ "deleted": deleted }))
            }
            RemoteCommand::ChatFork {
                chat_id,
                target_turn,
            } => self.rpc_chat_fork(chat_id, target_turn).await,
            RemoteCommand::ChatRewind {
                chat_id,
                target_turn,
                scope,
            } => self.rpc_chat_rewind(chat_id, target_turn, scope).await,
            RemoteCommand::ChatMarkRead { chat_id } => {
                self.inner.unread_chats.lock().remove(&chat_id);
                self.broadcast_chat_summary(&chat_id).await;
                ok_response()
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
                            .await
                            .map_err(chat_err)?;
                    }
                }

                ok_response()
            }
            RemoteCommand::TurnCancel { chat_id } => {
                rt.cancel_turn(&chat_id).await.map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::QueueSteer { chat_id, item_id } => {
                rt.steer_queued_prompt(&chat_id, &item_id)
                    .await
                    .map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::QueueRemove { chat_id, item_id } => {
                let removed = rt
                    .remove_queued_prompt(&chat_id, &item_id)
                    .await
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
                    .await
                    .map_err(chat_err)?;
                Ok(json!({ "updated": updated }))
            }
            RemoteCommand::QueueReorder {
                chat_id,
                item_id,
                target_index,
            } => {
                self.rpc_queue_reorder(&chat_id, &item_id, target_index)
                    .await
            }
            RemoteCommand::QueueSetEditing { chat_id, item_id } => {
                let updated = if let Some(id) = item_id {
                    rt.set_queued_prompt_editing(&chat_id, &id, true)
                        .await
                        .map_err(chat_err)?
                } else {
                    let _ = rt.clear_queued_prompt_editing(&chat_id).await;
                    true
                };

                Ok(json!({ "updated": updated }))
            }
            RemoteCommand::QueuePause { chat_id } => {
                rt.pause_queue(&chat_id).map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::QueueResume { chat_id } => {
                rt.resume_queue(&chat_id).await.map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::QueueClear { chat_id } => {
                rt.clear_queue(&chat_id).map_err(chat_err)?;
                ok_response()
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
                ok_response()
            }
            RemoteCommand::ModeSet { chat_id, mode_id } => {
                self.ensure_chat_live(&chat_id).await?;
                rt.set_mode(&chat_id, mode_id).await.map_err(chat_err)?;
                ok_response()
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

                ok_response()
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

                map_prompt_response(rt.respond_permission(&chat_id, &request_id, decision).await)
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

                map_prompt_response(rt.respond_url(&chat_id, &request_id, decision).await)
            }
            RemoteCommand::ArtifactReview {
                chat_id,
                artifact_id,
                action,
            } => self.rpc_artifact_review(chat_id, artifact_id, action).await,

            RemoteCommand::SubagentAttach {
                chat_id,
                subagent_id,
                page_size,
            } => {
                self.rpc_subagent_attach(channel, chat_id, subagent_id, page_size, session)
                    .await
            }
            RemoteCommand::SubagentLoadPage {
                chat_id,
                subagent_id,
                before_index,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;

                let mut page = rt
                    .load_subagent_page(&chat_id, &subagent_id, before_index as usize, limit)
                    .await
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Subagent page not found")
                    })?;

                compact_chat_snapshot(&mut page);

                to_json_value(page)
            }
            RemoteCommand::SubagentGetItemDetails {
                chat_id,
                subagent_id,
                item_ids,
                fields,
            } => {
                self.rpc_subagent_get_item_details(chat_id, subagent_id, item_ids, fields)
                    .await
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
            } => to_json_value(
                rt.stop_subagent(&chat_id, subagent_id)
                    .await
                    .map_err(chat_err)?,
            ),
            RemoteCommand::BackgroundTaskAttach {
                chat_id,
                task_id,
                tail_bytes,
            } => {
                self.rpc_bgtask_attach(channel, chat_id, task_id, tail_bytes, session)
                    .await
            }
            RemoteCommand::BackgroundTaskLoadOutput {
                chat_id,
                task_id,
                before_offset_bytes,
                max_bytes,
            } => {
                self.rpc_bgtask_load_output(chat_id, task_id, before_offset_bytes, max_bytes)
                    .await
            }
            RemoteCommand::BackgroundTaskDetach { chat_id, task_id } => {
                if let Some(handle) = session.attached_bgtasks.remove(&(chat_id, task_id)) {
                    handle.abort();
                }
                ok_response()
            }
            RemoteCommand::BackgroundTaskStop { chat_id, task_id } => to_json_value(
                rt.stop_background_task(&chat_id, task_id)
                    .await
                    .map_err(chat_err)?,
            ),

            RemoteCommand::BlobPutInit {
                media_type,
                byte_length,
                sha256,
            } => {
                self.rpc_blob_put_init(channel, media_type, byte_length, sha256, session)
                    .await
            }
            RemoteCommand::BlobGet { blob_id } => {
                self.rpc_blob_get(channel, blob_id, session).await
            }
            RemoteCommand::HtmlRenderGet { render_id } => {
                self.rpc_html_render_get(channel, render_id, session).await
            }
            RemoteCommand::PushRegister { registration } => {
                self.rpc_push_register(device_id, registration).await
            }
            RemoteCommand::PushUnregister => self.rpc_push_unregister(device_id).await,
            RemoteCommand::FsListDir {
                workspace_id,
                relative_path,
                show_hidden,
                offset,
                limit,
            } => {
                self.rpc_fs_list_dir(workspace_id, relative_path, show_hidden, offset, limit)
                    .await
            }
            RemoteCommand::FsStat {
                workspace_id,
                relative_path,
            } => self.rpc_fs_stat(workspace_id, relative_path).await,
            RemoteCommand::FsReadText {
                workspace_id,
                relative_path,
                max_bytes,
                offset_bytes,
            } => {
                self.rpc_fs_read_text(workspace_id, relative_path, max_bytes, offset_bytes)
                    .await
            }
            RemoteCommand::FsWriteText {
                workspace_id,
                relative_path,
                content,
                expected_sha256,
            } => {
                self.rpc_fs_write_text(workspace_id, relative_path, content, expected_sha256)
                    .await
            }
            RemoteCommand::FsMkdir {
                workspace_id,
                relative_path,
            } => self.rpc_fs_mkdir(workspace_id, relative_path).await,
            RemoteCommand::FsRename {
                workspace_id,
                from_path,
                to_path,
            } => self.rpc_fs_rename(workspace_id, from_path, to_path).await,
            RemoteCommand::FsDelete {
                workspace_id,
                relative_path,
                permanent,
            } => {
                self.rpc_fs_delete(workspace_id, relative_path, permanent)
                    .await
            }
            RemoteCommand::FileTransferOpen {
                workspace_id,
                relative_path,
                direction,
                byte_length,
                expected_sha256,
            } => {
                self.rpc_file_transfer_open(
                    channel,
                    FileTransferOpenRequest {
                        workspace_id,
                        relative_path,
                        direction,
                        byte_length,
                        expected_sha256,
                    },
                    session,
                )
                .await
            }
            RemoteCommand::WorkspaceGitStatus {
                workspace_id,
                limit,
                include_numstat,
            } => {
                self.rpc_workspace_git_status(workspace_id, limit, include_numstat)
                    .await
            }
            RemoteCommand::WorkspaceGitDiff {
                workspace_id,
                path,
                staged,
                max_bytes,
                offset_bytes,
            } => {
                self.rpc_workspace_git_diff(workspace_id, path, staged, max_bytes, offset_bytes)
                    .await
            }
            RemoteCommand::WorkspaceGitBranches { workspace_id } => {
                self.rpc_workspace_git_branches(workspace_id).await
            }
            RemoteCommand::WorkspaceGitAction {
                workspace_id,
                action,
                paths,
                message,
                branch,
            } => {
                self.rpc_workspace_git_action(workspace_id, action, paths, message, branch)
                    .await
            }
            RemoteCommand::SideChatList { parent_chat_id } => {
                self.rpc_side_chat_list(parent_chat_id).await
            }
            RemoteCommand::SideChatCreate {
                parent_chat_id,
                title,
            } => self.rpc_side_chat_create(parent_chat_id, title).await,
            RemoteCommand::SideChatPromote { chat_id } => self.rpc_side_chat_promote(chat_id).await,
            RemoteCommand::SideChatDelete { chat_id } => self.rpc_side_chat_delete(chat_id).await,
            RemoteCommand::ChatsSearch {
                query,
                workspace_id,
                limit,
            } => self.rpc_chats_search(query, workspace_id, limit).await,
            RemoteCommand::WorkspaceAdd {
                name,
                root_path,
                default_provider_id,
            } => {
                self.rpc_workspace_add(name, root_path, default_provider_id)
                    .await
            }
            RemoteCommand::WorkspaceUpdate {
                workspace_id,
                name,
                default_provider_id,
                pinned,
            } => {
                self.rpc_workspace_update(workspace_id, name, default_provider_id, pinned)
                    .await
            }
            RemoteCommand::WorkspaceRemove {
                workspace_id,
                keep_data,
            } => self.rpc_workspace_remove(workspace_id, keep_data).await,
            RemoteCommand::WorkspaceHibernateAll { workspace_id } => {
                self.rpc_workspace_hibernate_all(workspace_id).await
            }
            RemoteCommand::WorkspaceCloseTabs {
                workspace_id,
                keep_chat_id,
            } => {
                self.rpc_workspace_close_tabs(workspace_id, keep_chat_id)
                    .await
            }
            RemoteCommand::WorkspaceListRemoved => self.rpc_workspace_list_removed().await,
            RemoteCommand::WorkspaceRestore { workspace_id } => {
                self.rpc_workspace_restore(workspace_id).await
            }
            RemoteCommand::WorkspaceTrustList { workspace_id } => {
                self.rpc_workspace_trust_list(workspace_id).await
            }
            RemoteCommand::WorkspaceTrustApprove {
                workspace_id,
                target_key,
                latest_hash,
                always_trust,
                approved_files,
            } => {
                self.rpc_workspace_trust_approve(WorkspaceTrustApproveRequest {
                    workspace_id,
                    target_key,
                    latest_hash,
                    always_trust,
                    approved_files,
                })
                .await
            }
            RemoteCommand::BotCreate {
                name,
                provider_id,
                description,
                model_override,
                thought_level_override,
                permission_mode,
                avatar_emoji,
                avatar_color,
            } => {
                self.rpc_bot_create(BotCreateRequest {
                    name,
                    provider_id,
                    description,
                    model_override,
                    thought_level_override,
                    permission_mode,
                    avatar_emoji,
                    avatar_color,
                })
                .await
            }
            RemoteCommand::BotUpdate {
                bot_id,
                name,
                paused,
                provider_id,
                model_override,
                thought_level_override,
                permission_mode,
                avatar_emoji,
                avatar_color,
            } => {
                self.rpc_bot_update(BotUpdateRequest {
                    bot_id,
                    name,
                    paused,
                    provider_id,
                    model_override,
                    thought_level_override,
                    permission_mode,
                    avatar_emoji,
                    avatar_color,
                })
                .await
            }
            RemoteCommand::BotDelete {
                bot_id,
                remove_home_dir,
            } => self.rpc_bot_delete(bot_id, remove_home_dir).await,
            RemoteCommand::BotCreateItem {
                bot_id,
                title,
                description,
                done_means,
                status,
                origin_chat_id,
            } => {
                self.rpc_bot_create_item(BotCreateItemRequest {
                    bot_id,
                    title,
                    description,
                    done_means,
                    status,
                    origin_chat_id,
                })
                .await
            }
            RemoteCommand::BotGetItemDetail { item_id } => {
                self.rpc_bot_get_item_detail(item_id).await
            }
            RemoteCommand::BotListItems {
                bot_id,
                status,
                before_updated_at_ms,
                limit,
            } => {
                self.rpc_bot_list_items(bot_id, status, before_updated_at_ms, limit)
                    .await
            }
            RemoteCommand::BotGetAutomationDetail { automation_id } => {
                self.rpc_bot_get_automation_detail(automation_id).await
            }
            RemoteCommand::BotGetRunDetail { run_id } => self.rpc_bot_get_run_detail(run_id).await,
            RemoteCommand::BotListRuns {
                bot_id,
                automation_id,
                before_created_at_ms,
                limit,
            } => {
                self.rpc_bot_list_runs(bot_id, automation_id, before_created_at_ms, limit)
                    .await
            }
            RemoteCommand::BotGetFilesMeta { bot_id } => self.rpc_bot_get_files_meta(bot_id).await,
            RemoteCommand::BotReadFile {
                bot_id,
                file,
                offset_bytes,
                max_bytes,
            } => {
                self.rpc_bot_read_file(bot_id, file, offset_bytes, max_bytes)
                    .await
            }
            RemoteCommand::BotListMemoryHistory {
                bot_id,
                before_id,
                limit,
            } => {
                self.rpc_bot_list_memory_history(bot_id, before_id, limit)
                    .await
            }
            RemoteCommand::BotGetMemoryHistoryDetail { bot_id, history_id } => {
                self.rpc_bot_get_memory_history_detail(bot_id, history_id)
                    .await
            }
            RemoteCommand::BotWriteFile {
                bot_id,
                file,
                content,
            } => self.rpc_bot_write_file(bot_id, file, content).await,
            RemoteCommand::BotUndoMemoryHistory { bot_id, history_id } => {
                self.rpc_bot_undo_memory_history(bot_id, history_id).await
            }
            RemoteCommand::BotAutomationUpsert {
                automation_id,
                bot_id,
                name,
                prompt,
                schedule,
                timezone,
                target_mode,
                precheck,
                pipeline,
                clear_precheck,
                clear_pipeline,
                enabled,
                missed_run_grace_ms,
            } => {
                self.rpc_bot_automation_upsert(BotAutomationUpsertRequest {
                    automation_id,
                    bot_id,
                    name,
                    prompt,
                    schedule,
                    timezone,
                    target_mode,
                    precheck,
                    pipeline,
                    clear_precheck,
                    clear_pipeline,
                    enabled,
                    missed_run_grace_ms,
                })
                .await
            }
            RemoteCommand::BotAutomationDelete { automation_id } => {
                self.rpc_bot_automation_delete(automation_id).await
            }
            RemoteCommand::BotDryRunAutomationScript {
                bot_id,
                precheck,
                pipeline,
            } => {
                self.rpc_bot_dry_run_automation_script(bot_id, precheck, pipeline)
                    .await
            }
            RemoteCommand::ProviderSetEnabled {
                provider_id,
                enabled,
            } => self.rpc_provider_set_enabled(provider_id, enabled).await,
            RemoteCommand::ProviderProbe { provider_id } => {
                self.rpc_provider_probe(provider_id).await
            }
            RemoteCommand::McpServerList { workspace_id } => {
                self.rpc_mcp_server_list(workspace_id).await
            }
            RemoteCommand::McpServerUpsert {
                id,
                name,
                scope,
                workspace_id,
                transport,
                command,
                args,
                url,
                enabled,
            } => {
                self.rpc_mcp_server_upsert(McpServerUpsertRequest {
                    id,
                    name,
                    scope,
                    workspace_id,
                    transport,
                    command,
                    args,
                    url,
                    enabled,
                })
                .await
            }
            RemoteCommand::McpServerDelete { server_id } => {
                self.rpc_mcp_server_delete(server_id).await
            }
            RemoteCommand::WorkbenchDiagnostics => self.rpc_workbench_diagnostics().await,
            RemoteCommand::RemotePeersList => self.rpc_remote_peers_list().await,
            RemoteCommand::RemotePeerSetScopes { device_id, scopes } => {
                self.rpc_remote_peer_set_scopes(device_id, scopes).await
            }
            RemoteCommand::RemotePeerRevoke { device_id } => {
                self.rpc_remote_peer_revoke(device_id).await
            }
        }
    }
}

pub(super) fn ok_response() -> Result<Value, RemoteError> {
    Ok(json!({ "ok": true }))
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
