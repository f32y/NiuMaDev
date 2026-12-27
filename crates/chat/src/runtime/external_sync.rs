//! Background task output loading, remote external session discovery, and external chat reload.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_tokio::spawn_blocking;
use nmd_agent_core::harness::MODEL_DISCOVERY_TIMEOUT;
use nmd_base::FieldPatch;
use nmd_base::id::{BackgroundTaskId, ChatId, ProviderId};
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::chat::{BackgroundTask, BackgroundTaskOutputSnapshot};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::ExternalChatSyncStatus;
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatRecord, ChatRecordPatch};
use tokio::time::timeout;

use crate::background_task_output::load_background_task_output_with_registry;
use crate::error::ChatError;
use crate::external_sessions::jsonl::read_file_watermark;
use crate::external_sessions::{
    DiscoveredRemoteChat, hydrate_external_chat_file, inspect_chat_external_sync,
};
use crate::provider_ops::{EffectiveProviderEnv, apply_resolved_env};
use crate::runtime::{ChatRuntime, ResumeChatRequest};
use crate::time::now_ms;

impl ChatRuntime {
    /// Loads bounded background task log output from disk or task summary previews.
    pub async fn load_background_task_output(
        &self,
        chat_id: &ChatId,
        task_id: &BackgroundTaskId,
    ) -> Result<Option<BackgroundTaskOutputSnapshot>, ChatError> {
        let (task, external_chat_id, provider_type, provider_id) =
            if let Some(active) = self.get_active_chat(chat_id) {
                let found = active
                    .slots()
                    .background_tasks
                    .into_iter()
                    .flatten()
                    .find(|entry| &entry.task_id == task_id);

                (
                    found,
                    Some(active.external_chat_id().as_str().to_string()),
                    Some(active.provider_kind()),
                    Some(active.provider_id()),
                )
            } else {
                let chat_id_read = chat_id.clone();
                let task_id_read = task_id.clone();

                self.db
                    .read(move |db| {
                        let found = db
                            .list_chat_background_tasks(&chat_id_read)?
                            .into_iter()
                            .find(|entry| entry.summary.task_id == task_id_read)
                            .map(|entry| entry.summary);

                        let record = db.get_chat(&chat_id_read)?;
                        let ext = record
                            .as_ref()
                            .map(|r| r.external_chat_id.as_str().to_string());
                        let ty = record.as_ref().map(|r| r.provider_type);
                        let pid = record.and_then(|r| r.provider_id);

                        Ok((found, ext, ty, pid))
                    })
                    .await?
            };

        let Some(entry) = task else {
            return Ok(None);
        };

        let snapshot = self
            .load_background_task_output_inner(
                chat_id,
                entry,
                external_chat_id,
                provider_type,
                provider_id,
            )
            .await?;

        Ok(Some(snapshot))
    }

    /// Loads bounded background task log output for an already-selected `BackgroundTask` using
    /// the chat's active or persisted provider context, effective environment, and harness diagnostics.
    pub async fn load_background_task_output_for_task(
        &self,
        chat_id: &ChatId,
        task: BackgroundTask,
    ) -> Result<BackgroundTaskOutputSnapshot, ChatError> {
        let (external_chat_id, provider_type, provider_id) =
            if let Some(active) = self.get_active_chat(chat_id) {
                (
                    Some(active.external_chat_id().as_str().to_string()),
                    Some(active.provider_kind()),
                    Some(active.provider_id()),
                )
            } else {
                let chat_id_read = chat_id.clone();

                self.db
                    .read(move |db| {
                        let record = db.get_chat(&chat_id_read)?;
                        let ext = record
                            .as_ref()
                            .map(|r| r.external_chat_id.as_str().to_string());
                        let ty = record.as_ref().map(|r| r.provider_type);
                        let pid = record.and_then(|r| r.provider_id);

                        Ok((ext, ty, pid))
                    })
                    .await
                    .unwrap_or((None, None, None))
            };

        self.load_background_task_output_inner(
            chat_id,
            task,
            external_chat_id,
            provider_type,
            provider_id,
        )
        .await
    }

    pub(super) async fn resolve_background_task_env(
        &self,
        provider_id: Option<ProviderId>,
    ) -> BTreeMap<String, String> {
        let mut env_map = LoginShellEnv::resolve_async().await;

        let provider = if let Some(pid) = provider_id {
            self.db
                .read(move |db| db.get_provider(&pid))
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        if let Some(provider) = provider {
            if let Ok((overrides, unset_env)) = self.resolve_provider_env(&provider).await {
                apply_resolved_env(
                    &mut env_map,
                    &EffectiveProviderEnv {
                        overrides,
                        unset_env,
                    },
                );
            }

            if let Some(harness) = self.harnesses.get(provider.ty()) {
                harness
                    .config_ops()
                    .apply_dir_env(&mut env_map, &provider.options);
            }
        } else {
            let cipher = Arc::clone(&self.cipher);

            if let Ok(global_env) = self.db.read(move |db| db.resolve_global_env(&cipher)).await {
                let effective = EffectiveProviderEnv::from_resolved_entries(&global_env);
                apply_resolved_env(&mut env_map, &effective);
            }
        }

        env_map
    }

    async fn load_background_task_output_inner(
        &self,
        chat_id: &ChatId,
        entry: BackgroundTask,
        external_chat_id: Option<String>,
        provider_type: Option<ProviderType>,
        provider_id: Option<ProviderId>,
    ) -> Result<BackgroundTaskOutputSnapshot, ChatError> {
        let env_map = self.resolve_background_task_env(provider_id).await;
        let chat_id_owned = chat_id.clone();
        let harnesses = Arc::clone(&self.harnesses);

        let snapshot = spawn_blocking(move || {
            load_background_task_output_with_registry(
                chat_id_owned,
                entry,
                external_chat_id.as_deref(),
                provider_type,
                &env_map,
                &harnesses,
            )
        })
        .await
        .map_err(|err| {
            ChatError::invalid_request(format!("Background task worker failed: {err}"))
        })?;

        Ok(snapshot)
    }

    /// Queries enabled providers without disk external sync via their native `list_chats` RPC.
    pub async fn list_remote_external_chats(
        &self,
        providers: &[ProviderConfig],
        cwd: String,
    ) -> Vec<DiscoveredRemoteChat> {
        let mut results = Vec::new();

        for provider in providers {
            let supports_disk_external_sync = self
                .harnesses
                .get(provider.ty())
                .is_some_and(|harness| harness.capabilities().supports_external_sync);

            if !provider.enabled || supports_disk_external_sync {
                continue;
            }

            let Ok((env_overrides, unset_env)) = self.resolve_provider_env(provider).await else {
                continue;
            };

            let req = self.build_spawn_request(
                provider.clone(),
                PathBuf::from(&cwd),
                env_overrides,
                unset_env,
            );

            let Ok(Ok((client, _events_rx))) =
                timeout(MODEL_DISCOVERY_TIMEOUT, self.spawn_client(req)).await
            else {
                continue;
            };

            let listed = match timeout(MODEL_DISCOVERY_TIMEOUT, client.initialize()).await {
                Ok(Ok(_)) => timeout(
                    MODEL_DISCOVERY_TIMEOUT,
                    client.list_chats(Some(cwd.clone())),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default(),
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

    /// Reloads an imported chat's transcript from its external session file on disk,
    /// refreshes its sync watermark, and reconnects the live agent process if active.
    pub async fn reload_external_chat(
        &self,
        chat_id: &ChatId,
        provider: Option<ProviderConfig>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<(ChatRecord, ExternalChatSyncStatus), ChatError> {
        let _lifecycle = self.lock_chat_lifecycle(chat_id).await;
        let was_live = self.is_chat_live(chat_id);
        let record = self
            .get_chat(chat_id)
            .await?
            .ok_or_else(|| Self::chat_not_found(chat_id))?;

        let import_meta = record.backend_meta.external_import.clone().ok_or_else(|| {
            ChatError::invalid_request("Chat is not an imported external session")
        })?;
        let file_path = import_meta
            .file_path
            .clone()
            .ok_or_else(|| ChatError::invalid_request("External session has no local file"))?;
        let blobs = Arc::clone(&self.blobs);
        let harnesses = Arc::clone(&self.harnesses);
        let source = import_meta.source;
        let path_buf = PathBuf::from(&file_path);

        let (items, disk_watermark) = spawn_blocking(move || {
            let items = hydrate_external_chat_file(&harnesses, source, &path_buf, &blobs);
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
                        meta.mark_synced_from_disk(
                            disk_watermark.map(|disk| (disk.mtime_ms, disk.size_bytes)),
                        );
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
            .ok_or_else(|| Self::chat_not_found(chat_id))?;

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

        let final_record = self.get_chat(chat_id).await?.unwrap_or(updated_record);
        self.emit_chat_summary_changed(chat_id);
        let sync_status = inspect_chat_external_sync(&final_record, now_ms());
        Ok((final_record, sync_status))
    }
}
