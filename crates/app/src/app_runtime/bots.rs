//! Async Bot runtime, Home workspace, Item, and Automation scheduler bridge on `AppRuntime`.

use std::cmp::Reverse;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use gpui::App;
use gpui_tokio::Tokio;
use nmd_base::FieldPatch;
use nmd_base::id::{BotAutomationId, BotId, ChatId};
use nmd_bot::{
    AnswerBotItemResult, AutomationSchedulerService, BotHomeFiles, BotItemDetail, BotItemRef,
    BotRuntimeService, CreateBotAutomationRequest, CreateBotInput, CreateBotItemRequest,
    UpdateBotAutomationRequest, UpdateBotItemRequest, is_valid_bot_slug, resolve_bot_home_dir,
};
use nmd_chat::runtime::new_local_chat_record;
use nmd_protocol::bot::{
    BotAutomationRecord, BotAutomationRunRecord, BotAutomationsSnapshot, BotCatalogSnapshot,
    BotItemRecord, BotItemsSnapshot, BotMemoryHistoryEntry, BotRecord, BotRecordPatch,
    BotSessionMeta, BotSessionMode, BotSummary,
};
use nmd_protocol::workspace::ChatType;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatListFilter, ChatRecord, WorkspaceConfig};
use tokio::sync::watch;
use tracing::warn;

use super::AppRuntime;
use super::session_startup::start_or_reconnect_chat;

impl AppRuntime {
    /// Computes the Bot Home directory path purely in memory without touching the filesystem.
    pub fn bot_home_dir_for_slug(&self, slug: &str) -> Option<PathBuf> {
        is_valid_bot_slug(slug).then(|| self.inner.bots_root.join(slug))
    }

    pub fn bot_service(&self) -> Option<BotRuntimeService> {
        self.inner.bot_service.lock().clone()
    }

    pub fn automation_scheduler(&self) -> Option<AutomationSchedulerService> {
        self.inner.automation_scheduler.lock().clone()
    }

    pub fn bot_catalog_snapshot(&self) -> Arc<BotCatalogSnapshot> {
        self.bot_service()
            .map(|service| service.catalog_snapshot())
            .unwrap_or_else(|| Arc::new(BotCatalogSnapshot::default()))
    }

    pub fn bot_items_snapshot(&self) -> Arc<BotItemsSnapshot> {
        self.bot_service()
            .map(|service| service.items_snapshot())
            .unwrap_or_else(|| Arc::new(BotItemsSnapshot::default()))
    }

    pub fn bot_automations_snapshot(&self) -> Arc<BotAutomationsSnapshot> {
        self.bot_service()
            .map(|service| service.automations_snapshot())
            .unwrap_or_else(|| Arc::new(BotAutomationsSnapshot::default()))
    }

    pub fn subscribe_bot_catalog(&self) -> Option<watch::Receiver<Arc<BotCatalogSnapshot>>> {
        self.bot_service()
            .map(|service| service.subscribe_catalog())
    }

    pub fn subscribe_bot_items(&self) -> Option<watch::Receiver<Arc<BotItemsSnapshot>>> {
        self.bot_service().map(|service| service.subscribe_items())
    }

    pub fn subscribe_bot_automations(
        &self,
    ) -> Option<watch::Receiver<Arc<BotAutomationsSnapshot>>> {
        self.bot_service()
            .map(|service| service.subscribe_automations())
    }

    pub fn list_bot_home_workspaces(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<WorkspaceConfig>>> + 'static + use<> {
        let db = self.inner.db.clone();

        let task = Tokio::spawn(cx, async move {
            let _ = db.flush().await;

            Ok::<_, anyhow::Error>(db.read(|db| db.list_bot_home_workspaces()).await?)
        });

        async move { task.await.context("list bot home workspaces task failed")? }
    }

    pub fn list_bot_chats(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<ChatRecord>>> + 'static + use<> {
        let db = self.inner.db.clone();

        let task = Tokio::spawn(cx, async move {
            let _ = db.flush().await;

            let bot_workspaces = db.read(|db| db.list_bot_home_workspaces()).await?;

            let mut chats = Vec::new();

            for workspace in bot_workspaces {
                let ws_id = workspace.id.clone();

                let mut ws_chats = db
                    .read(move |db| {
                        db.list_chats(&ChatListFilter {
                            workspace_id: Some(ws_id),
                            include_archived: false,
                            include_bot_homes: true,
                            chat_type: Some(ChatType::Main),
                            parent_chat_id: None,
                        })
                    })
                    .await?;

                chats.append(&mut ws_chats);
            }

            chats.sort_by_key(|chat| Reverse(chat.updated_at_ms));

            Ok::<_, anyhow::Error>(chats)
        });

        async move { task.await.context("list bot chats task failed")? }
    }

    pub fn create_bot(
        &self,
        input: CreateBotInput,
        cx: &App,
    ) -> impl Future<Output = Result<(BotSummary, WorkspaceConfig)>> + 'static + use<> {
        let service = self.bot_service();
        let db = self.inner.db.clone();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;
            let summary = service.create_bot(input).await?;
            let ws_id = summary.bot.workspace_id.clone();

            let workspace = db
                .read(move |db| db.get_workspace(&ws_id))
                .await?
                .context("Bot home workspace missing after creation")?;

            Ok::<_, anyhow::Error>((summary, workspace))
        });

        async move { task.await.context("create bot task failed")? }
    }

    pub fn update_bot(
        &self,
        bot_id: BotId,
        patch: BotRecordPatch,
        cx: &App,
    ) -> impl Future<Output = Result<BotSummary>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.update_bot(bot_id, patch).await?)
        });

        async move { task.await.context("update bot task failed")? }
    }

    pub fn delete_bot(
        &self,
        bot_id: BotId,
        remove_home_dir: bool,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<ChatId>>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.delete_bot(bot_id, remove_home_dir).await?)
        });

        async move { task.await.context("delete bot task failed")? }
    }

    /// Creates and persists a new main conversation inside a Bot's Home workspace, updating
    /// `bot.home_chat_id` when `set_as_home_chat` is requested.
    pub fn create_bot_chat(
        &self,
        bot: BotRecord,
        provider: ProviderConfig,
        title: Option<String>,
        set_as_home_chat: bool,
        cx: &App,
    ) -> impl Future<Output = Result<ChatRecord>> + 'static + use<> {
        let service = self.bot_service();
        let db = self.inner.db.clone();
        let chat_runtime = Arc::clone(&self.inner.chat_runtime);
        let bots_root = self.inner.bots_root.clone();

        let task = Tokio::spawn(cx, async move {
            let home_dir = resolve_bot_home_dir(&bots_root, &bot.slug)?;
            let cwd = home_dir.to_string_lossy().into_owned();

            let mut record =
                new_local_chat_record(&bot.workspace_id, &provider, cwd, title.as_deref());

            record.last_model_id = bot.model_override.clone();
            record.last_thought_level = bot.thought_level_override.clone();
            record.last_mode_id = bot.permission_mode.clone();

            record.backend_meta.bot_session = Some(BotSessionMeta {
                bot_id: bot.id.clone(),
                mode: BotSessionMode::Normal,
                is_home_chat: set_as_home_chat,
                automation_id: None,
                automation_run_id: None,
            });

            let record_to_save = record.clone();

            db.write(move |db| db.upsert_chat(&record_to_save)).await?;

            chat_runtime.register_new_local_chat(record.clone(), &provider);

            if set_as_home_chat && let Some(service) = service {
                let _ = service
                    .update_bot(
                        bot.id.clone(),
                        BotRecordPatch {
                            home_chat_id: FieldPatch::Set(record.chat_id.clone()),
                            ..BotRecordPatch::default()
                        },
                    )
                    .await;
            }

            Ok::<_, anyhow::Error>(record)
        });

        async move { task.await.context("create bot chat task failed")? }
    }

    pub fn read_bot_home_files(
        &self,
        bot_id: BotId,
        cx: &App,
    ) -> impl Future<Output = Result<BotHomeFiles>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.read_home_files(bot_id).await?)
        });

        async move { task.await.context("read bot home files task failed")? }
    }

    pub fn save_bot_soul(
        &self,
        bot_id: BotId,
        content: String,
        cx: &App,
    ) -> impl Future<Output = Result<()>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            service.save_soul(bot_id, content).await?;

            Ok::<_, anyhow::Error>(())
        });

        async move { task.await.context("save bot soul task failed")? }
    }

    pub fn save_bot_owner_memory(
        &self,
        bot_id: BotId,
        content: String,
        cx: &App,
    ) -> impl Future<Output = Result<Option<BotMemoryHistoryEntry>>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.save_owner_memory(bot_id, content).await?)
        });

        async move { task.await.context("save bot memory task failed")? }
    }

    pub fn undo_bot_memory_history(
        &self,
        bot_id: BotId,
        history_id: i64,
        cx: &App,
    ) -> impl Future<Output = Result<BotMemoryHistoryEntry>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.undo_memory_history(bot_id, history_id).await?)
        });

        async move { task.await.context("undo bot memory task failed")? }
    }

    pub fn list_bot_memory_history(
        &self,
        bot_id: BotId,
        limit: usize,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<BotMemoryHistoryEntry>>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.list_memory_history(bot_id, limit).await?)
        });

        async move { task.await.context("list bot memory history task failed")? }
    }

    pub fn create_bot_item(
        &self,
        request: CreateBotItemRequest,
        cx: &App,
    ) -> impl Future<Output = Result<BotItemRecord>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.create_item(request).await?)
        });

        async move { task.await.context("create bot item task failed")? }
    }

    pub fn update_bot_item(
        &self,
        request: UpdateBotItemRequest,
        cx: &App,
    ) -> impl Future<Output = Result<BotItemRecord>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.update_item(request).await?)
        });

        async move { task.await.context("update bot item task failed")? }
    }

    pub fn get_bot_item_detail(
        &self,
        item_ref: BotItemRef,
        cx: &App,
    ) -> impl Future<Output = Result<BotItemDetail>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.get_item_detail(item_ref).await?)
        });

        async move { task.await.context("get bot item detail task failed")? }
    }

    /// Submits an owner answer to a `NeedsYou` Bot work item. If the origin chat is dormant,
    /// attempts to reconnect and deliver the wake-up prompt off the UI thread.
    pub fn answer_bot_item(
        &self,
        item_ref: BotItemRef,
        answer_text: String,
        expected_version: Option<u64>,
        cx: &App,
    ) -> impl Future<Output = Result<AnswerBotItemResult>> + 'static + use<> {
        let service = self.bot_service();
        let bridge = self.clone();
        let inner = Arc::clone(&self.inner);

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            let mut outcome = service
                .answer_item(item_ref, answer_text, expected_version)
                .await?;

            if !outcome.woke_live_chat
                && let Some(wake_chat_id) = outcome.wake_chat_id.clone()
                && !outcome.wake_prompt.trim().is_empty()
            {
                let wake_prompt = outcome.wake_prompt.clone();
                let chat_lookup = wake_chat_id.clone();

                let chat_opt = inner
                    .db
                    .read(move |db| db.get_chat(&chat_lookup))
                    .await
                    .ok()
                    .flatten();

                if let Some(chat) = chat_opt {
                    let provider_id = chat
                        .provider_id
                        .clone()
                        .unwrap_or_else(|| chat.provider_type.as_str().into());

                    let provider_opt = inner
                        .db
                        .read(move |db| db.get_provider(&provider_id))
                        .await
                        .ok()
                        .flatten();

                    if let Some(provider) = provider_opt {
                        let start_lock = bridge.chat_start_lock(&chat.chat_id);
                        let _start_guard = start_lock.lock().await;

                        let active_result = if let Some(active) =
                            inner.chat_runtime.get_active_chat(&chat.chat_id)
                        {
                            Ok(active)
                        } else {
                            start_or_reconnect_chat(
                                &inner.chat_runtime,
                                &inner.db,
                                &inner.pending_options,
                                &inner.provider_option_templates,
                                &chat.chat_id,
                                &chat.workspace_id,
                                &provider,
                                false,
                            )
                            .await
                        };

                        match active_result {
                            Ok(active) => {
                                if let Err(err) =
                                    active.submit_prompt(wake_prompt, Vec::new(), Vec::new())
                                {
                                    warn!(
                                        chat_id = chat.chat_id.as_str(),
                                        %err,
                                        "failed to submit wake prompt to reconnected bot chat"
                                    );
                                } else {
                                    outcome.woke_live_chat = true;
                                }
                            }
                            Err(err) => {
                                warn!(
                                    chat_id = chat.chat_id.as_str(),
                                    error = %err.message,
                                    "failed to reconnect dormant bot chat after answering item"
                                );
                            }
                        }
                    }
                }
            }

            Ok::<_, anyhow::Error>(outcome)
        });

        async move { task.await.context("answer bot item task failed")? }
    }

    pub fn create_bot_automation(
        &self,
        request: CreateBotAutomationRequest,
        cx: &App,
    ) -> impl Future<Output = Result<BotAutomationRecord>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.create_automation(request).await?)
        });

        async move { task.await.context("create bot automation task failed")? }
    }

    pub fn update_bot_automation(
        &self,
        request: UpdateBotAutomationRequest,
        cx: &App,
    ) -> impl Future<Output = Result<BotAutomationRecord>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.update_automation(request).await?)
        });

        async move { task.await.context("update bot automation task failed")? }
    }

    pub fn delete_bot_automation(
        &self,
        automation_id: BotAutomationId,
        cx: &App,
    ) -> impl Future<Output = Result<bool>> + 'static + use<> {
        let service = self.bot_service();

        let task = Tokio::spawn(cx, async move {
            let service = service.context("Bot runtime is still starting")?;

            Ok::<_, anyhow::Error>(service.delete_automation(automation_id).await?)
        });

        async move { task.await.context("delete bot automation task failed")? }
    }

    pub fn run_bot_automation_now(
        &self,
        automation_id: BotAutomationId,
        cx: &App,
    ) -> impl Future<Output = Result<BotAutomationRunRecord>> + 'static + use<> {
        let scheduler = self.automation_scheduler();

        let task = Tokio::spawn(cx, async move {
            let scheduler = scheduler.context("Automation scheduler is still starting")?;

            Ok::<_, anyhow::Error>(scheduler.run_now(automation_id).await?)
        });

        async move { task.await.context("run bot automation now task failed")? }
    }
}
