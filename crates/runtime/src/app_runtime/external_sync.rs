//! Background task output loading, remote external session discovery, and external chat reload.

use std::path::{Path, PathBuf};

use nmd_protocol::chat::BackgroundTaskOutputSnapshot;
use nmd_protocol::id::{BackgroundTaskId, ChatId};
use nmd_protocol::mcp::McpServerConfig;
use nmd_protocol::provider::{ProviderConfig, ProviderKind};
use nmd_protocol::workspace::ExternalChatSyncStatus;
use nmd_storage::records::{ChatRecord, ChatRecordPatch};
use tokio::time::timeout;

use super::{AppRuntime, ResumeChatRequest};
use crate::background_task_output::load_background_task_output_blocking;
use crate::client_factory::{ClientSpawnRequest, MODEL_DISCOVERY_TIMEOUT};
use crate::error::RuntimeError;
use crate::external_sessions::jsonl::read_file_watermark;
use crate::external_sessions::{
    DiscoveredRemoteChat, hydrate_external_chat_file, inspect_chat_external_sync,
};
use crate::time::now_ms;

impl AppRuntime {
    /// Loads bounded background task log output from disk or task summary previews.
    pub fn load_background_task_output(
        &self,
        chat_id: &ChatId,
        task_id: &BackgroundTaskId,
    ) -> Result<Option<BackgroundTaskOutputSnapshot>, RuntimeError> {
        let (task, external_chat_id) = if let Some(active) = self.get_active_chat(chat_id) {
            let found = active
                .slots()
                .background_tasks
                .into_iter()
                .flatten()
                .find(|entry| &entry.task_id == task_id);

            (found, Some(active.external_chat_id().as_str().to_string()))
        } else {
            let db = self.db.lock();
            let tasks = db.list_chat_background_tasks(chat_id)?;

            let found = tasks
                .into_iter()
                .find(|entry| &entry.summary.task_id == task_id)
                .map(|entry| entry.summary);

            let ext = db
                .get_chat(chat_id)?
                .map(|record| record.external_chat_id.as_str().to_string());

            (found, ext)
        };

        Ok(task.map(|entry| {
            load_background_task_output_blocking(
                chat_id.clone(),
                entry,
                external_chat_id.as_deref(),
            )
        }))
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
                || !matches!(provider.kind(), ProviderKind::Acp | ProviderKind::Dsh)
            {
                continue;
            }

            let Ok((env_overrides, unset_env)) = self.resolve_provider_env(provider) else {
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
                    mcp_bridge_binary: self.mcp_bridge_binary.clone(),
                    debug_log_path,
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
                    provider_kind: provider.kind(),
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
    ) -> Result<(ChatRecord, ExternalChatSyncStatus), RuntimeError> {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;

        let was_live = self
            .get_active_chat(chat_id)
            .is_some_and(|active| active.is_live());

        let record = self.db.lock().get_chat(chat_id)?.ok_or_else(|| {
            RuntimeError::not_found(format!("Chat {} not found", chat_id.as_str()))
        })?;

        let import_meta = record.backend_meta.external_import.clone().ok_or_else(|| {
            RuntimeError::invalid_request("Chat is not an imported external session")
        })?;

        let file_path = import_meta
            .file_path
            .clone()
            .ok_or_else(|| RuntimeError::invalid_request("External session has no local file"))?;

        let items =
            hydrate_external_chat_file(import_meta.source, Path::new(&file_path), &self.blobs);

        let disk_watermark = read_file_watermark(Path::new(&file_path));

        // Close any active instance without overwriting SQLite with stale in-memory items.
        self.close_chat_locked(chat_id, false).await;

        let updated_record = {
            let db = self.db.lock();

            if !items.is_empty() {
                db.replace_transcript(chat_id, &items)?;
            }

            let mut next_record = db.get_chat(chat_id)?.ok_or_else(|| {
                RuntimeError::not_found(format!("Chat {} not found", chat_id.as_str()))
            })?;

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

            db.update_chat(
                chat_id,
                &ChatRecordPatch {
                    backend_meta: Some(next_record.backend_meta.clone()),
                    updated_at_ms: Some(next_record.updated_at_ms),
                    ..ChatRecordPatch::default()
                },
            )?;

            next_record
        };

        if was_live && let Some(provider_cfg) = provider {
            let _ = self
                .resume_chat_locked(ResumeChatRequest {
                    chat_id: chat_id.clone(),
                    provider: provider_cfg,
                    mcp_servers,
                    allow_html_file_read: false,
                })
                .await;
        }

        let final_record = self.db.lock().get_chat(chat_id)?.unwrap_or(updated_record);
        let sync_status = inspect_chat_external_sync(&final_record, now_ms());

        Ok((final_record, sync_status))
    }
}
