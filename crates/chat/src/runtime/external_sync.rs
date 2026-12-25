//! Background task output loading, remote external session discovery, and external chat reload.

use std::path::PathBuf;
use std::sync::Arc;

use gpui_tokio::spawn_blocking;
use nmd_base::FieldPatch;
use nmd_base::id::{BackgroundTaskId, ChatId};
use nmd_protocol::chat::BackgroundTaskOutputSnapshot;
use nmd_protocol::workspace::ExternalChatSyncStatus;
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatRecord, ChatRecordPatch};
use tokio::time::timeout;

use super::{ChatRuntime, ResumeChatRequest};
use crate::background_task_output::load_background_task_output_blocking;
use crate::client_factory::{ClientSpawnRequest, MODEL_DISCOVERY_TIMEOUT};
use crate::drivers::driver_for_kind;
use crate::error::ChatError;
use crate::external_sessions::jsonl::read_file_watermark;
use crate::external_sessions::{
    DiscoveredRemoteChat, hydrate_external_chat_file, inspect_chat_external_sync,
};
use crate::host_events::HostEvent;
use crate::time::now_ms;

impl ChatRuntime {
    /// Loads bounded background task log output from disk or task summary previews.
    pub async fn load_background_task_output(
        &self,
        chat_id: &ChatId,
        task_id: &BackgroundTaskId,
    ) -> Result<Option<BackgroundTaskOutputSnapshot>, ChatError> {
        let (task, external_chat_id) = if let Some(active) = self.get_active_chat(chat_id) {
            let found = active
                .slots()
                .background_tasks
                .into_iter()
                .flatten()
                .find(|entry| &entry.task_id == task_id);

            (found, Some(active.external_chat_id().as_str().to_string()))
        } else {
            let chat_id_read = chat_id.clone();
            let task_id_read = task_id.clone();

            self.db
                .read(move |db| {
                    let tasks = db.list_chat_background_tasks(&chat_id_read)?;
                    let found = tasks
                        .into_iter()
                        .find(|entry| entry.summary.task_id == task_id_read)
                        .map(|entry| entry.summary);
                    let ext = db
                        .get_chat(&chat_id_read)?
                        .map(|record| record.external_chat_id.as_str().to_string());

                    Ok((found, ext))
                })
                .await?
        };

        let Some(entry) = task else {
            return Ok(None);
        };

        let chat_id_owned = chat_id.clone();

        let snapshot = spawn_blocking(move || {
            load_background_task_output_blocking(chat_id_owned, entry, external_chat_id.as_deref())
        })
        .await
        .map_err(|err| {
            ChatError::invalid_request(format!("Background task worker failed: {err}"))
        })?;

        Ok(Some(snapshot))
    }

    /// Queries enabled ACP and DSH providers via their native `list_chats` RPC.
    pub async fn list_remote_external_chats(
        &self,
        providers: &[ProviderConfig],
        cwd: String,
    ) -> Vec<DiscoveredRemoteChat> {
        let mut results = Vec::new();

        for provider in providers {
            if !provider.enabled
                || driver_for_kind(provider.ty())
                    .capabilities()
                    .supports_external_sync
            {
                continue;
            }
            let Ok((env_overrides, unset_env)) = self.resolve_provider_env(provider).await else {
                continue;
            };

            let debug_log_path = self.resolve_debug_log_path(provider);

            let spawn_res = timeout(
                MODEL_DISCOVERY_TIMEOUT,
                self.client_factory.spawn_client(ClientSpawnRequest {
                    provider: provider.clone(),
                    cwd: PathBuf::from(&cwd),
                    additional_dirs: Vec::new(),
                    env_overrides,
                    unset_env,
                    mcp_servers: Vec::new(),
                    mcp_bridge_binary: self.resolved_mcp_bridge_binary(),
                    debug_log_path,
                    discovered_models: Vec::new(),
                    telemetry: None,
                }),
            )
            .await;

            let Ok(Ok((client, _events_rx))) = spawn_res else {
                continue;
            };

            let listed = match timeout(MODEL_DISCOVERY_TIMEOUT, client.initialize()).await {
                Ok(Ok(_)) => match timeout(
                    MODEL_DISCOVERY_TIMEOUT,
                    client.list_chats(Some(cwd.clone())),
                )
                .await
                {
                    Ok(Ok(chats)) => chats,
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };

            client.close().await;

            for chat in listed {
                results.push(DiscoveredRemoteChat {
                    provider_id: provider.id.clone(),
                    provider_type: provider.ty(),
                    chat,
                });
            }
        }

        results
    }

    /// Reloads an imported chat's transcript from its external JSONL file on disk,
    /// refreshes its sync watermark, and reconnects the live agent process if active.
    pub async fn reload_external_chat(
        &self,
        chat_id: &ChatId,
        provider: Option<ProviderConfig>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<(ChatRecord, ExternalChatSyncStatus), ChatError> {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;
        let was_live = self
            .get_active_chat(chat_id)
            .is_some_and(|active| active.is_live());
        let chat_id_read = chat_id.clone();

        let record = self
            .db
            .read(move |db| db.get_chat(&chat_id_read))
            .await?
            .ok_or_else(|| ChatError::not_found(format!("Chat {} not found", chat_id.as_str())))?;

        let import_meta = record.backend_meta.external_import.clone().ok_or_else(|| {
            ChatError::invalid_request("Chat is not an imported external session")
        })?;
        let file_path = import_meta
            .file_path
            .clone()
            .ok_or_else(|| ChatError::invalid_request("External session has no local file"))?;
        let blobs = Arc::clone(&self.blobs);
        let source = import_meta.source;
        let path_buf = PathBuf::from(&file_path);

        let (items, disk_watermark) = spawn_blocking(move || {
            let items = hydrate_external_chat_file(source, &path_buf, &blobs);
            let watermark = read_file_watermark(&path_buf);
            (items, watermark)
        })
        .await
        .map_err(|err| {
            ChatError::invalid_request(format!("External reload worker failed: {err}"))
        })?;

        // Close any active instance without overwriting SQLite with stale in-memory items.
        self.close_chat_locked(chat_id, false).await;
        let chat_id_write = chat_id.clone();

        let updated_record = self
            .db
            .write(move |db| {
                db.transaction(|tx| {
                    if !items.is_empty() {
                        tx.replace_transcript(&chat_id_write, &items)?;
                    }
                    let Some(mut next_record) = tx.read().get_chat(&chat_id_write)? else {
                        return Ok(None);
                    };

                    if let Some(meta) = next_record.backend_meta.external_import.as_mut() {
                        if let Some(disk) = disk_watermark {
                            meta.synced_mtime_ms = Some(disk.mtime_ms);
                            meta.synced_size_bytes = Some(disk.size_bytes);
                        }

                        meta.dismissed_mtime_ms = None;
                        meta.dismissed_size_bytes = None;
                        meta.last_local_write_at_ms = None;
                    }

                    let reload_now = now_ms();
                    next_record.updated_at_ms = next_record.updated_at_ms.max(reload_now);

                    next_record.last_activity_at_ms = Some(
                        next_record
                            .last_activity_at_ms
                            .map_or(next_record.updated_at_ms, |prev| prev.max(reload_now)),
                    );

                    tx.update_chat(
                        &chat_id_write,
                        &ChatRecordPatch {
                            backend_meta: Some(next_record.backend_meta.clone()),
                            updated_at_ms: Some(next_record.updated_at_ms),
                            last_activity_at_ms: FieldPatch::from_option(
                                next_record.last_activity_at_ms,
                            ),
                            ..ChatRecordPatch::default()
                        },
                    )?;

                    Ok(Some(next_record))
                })
            })
            .await?
            .ok_or_else(|| ChatError::not_found(format!("Chat {} not found", chat_id.as_str())))?;

        if was_live && let Some(provider_cfg) = provider {
            let _ = self
                .resume_chat_locked(ResumeChatRequest {
                    chat_id: chat_id.clone(),
                    provider: provider_cfg,
                    mcp_servers,
                    allow_html_file_read: false,
                    bot_context: None,
                })
                .await;
        }

        let chat_id_final = chat_id.clone();

        let final_record = self
            .db
            .read(move |db| db.get_chat(&chat_id_final))
            .await?
            .unwrap_or(updated_record);

        self.host_events.emit(HostEvent::ChatSummaryChanged {
            chat_id: chat_id.clone(),
        });
        let sync_status = inspect_chat_external_sync(&final_record, now_ms());
        Ok((final_record, sync_status))
    }
}
