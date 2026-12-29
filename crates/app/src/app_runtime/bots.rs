//! Async Bot runtime, Home workspace, and Bot chat bridge on `AppRuntime`.

use std::cmp::Reverse;
use std::future::Future;
use std::path::PathBuf;
use std::result;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context as _, Result};
use gpui::App;
use nmd_bot::{
    AutomationSchedulerConfig, AutomationSchedulerService, BotRuntimeService, BotServiceConfig,
    CreateBotChatRequest, CreateBotInput, is_valid_bot_slug,
};
use nmd_protocol::bot::{BotRecord, BotSessionMode, BotSummary};
use nmd_protocol::workspace::ChatType;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatListFilter, ChatRecord, WorkspaceConfig};
use nmd_storage::{DbRead, StorageError};
use tracing::warn;

use crate::app_runtime::{AppRuntime, call_tokio, shutdown_with_timeout};

fn read_bot_workspaces_and_chats(
    db: DbRead<'_>,
) -> result::Result<(Vec<WorkspaceConfig>, Vec<ChatRecord>), StorageError> {
    let workspaces = db.list_bot_home_workspaces()?;
    let mut chats = Vec::new();

    for workspace in &workspaces {
        let mut ws_chats = db.list_chats(&ChatListFilter {
            workspace_id: Some(workspace.id.clone()),
            include_archived: false,
            include_bot_homes: true,
            chat_type: Some(ChatType::Main),
            parent_chat_id: None,
        })?;
        chats.append(&mut ws_chats);
    }

    chats.sort_by_key(|chat| Reverse(chat.updated_at_ms));

    Ok((workspaces, chats))
}

impl AppRuntime {
    pub fn bots_enabled(&self) -> bool {
        self.inner.bots_enabled.load(Ordering::Acquire)
    }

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

    /// Reconciles running Bot and Automation services with `self.inner.bots_enabled` on Tokio.
    /// Returns `true` if Bot services are running at the end of reconciliation.
    pub(crate) async fn sync_bot_services_in_tokio(&self) -> bool {
        let _guard = self.inner.bot_lifecycle_lock.lock().await;

        if !self.bots_enabled() {
            self.stop_bot_services_locked().await;
            return false;
        }

        if self.inner.bot_service.lock().is_some() {
            return true;
        }

        let db = self.inner.db.clone();
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let bots_root = self.inner.bots_root.clone();

        let bot_service = BotRuntimeService::start(BotServiceConfig {
            db: db.clone(),
            chat_runtime: Arc::clone(&runtime),
            bots_root,
        })
        .await
        .map_err(|error| warn!(%error, "failed to start BotRuntimeService"))
        .ok();

        if !self.bots_enabled() {
            if let Some(service) = bot_service {
                shutdown_with_timeout(service.shutdown()).await;
            }
            return false;
        }

        let automation_scheduler = match bot_service.clone() {
            Some(service) => AutomationSchedulerService::start(AutomationSchedulerConfig::new(
                db,
                Arc::clone(&runtime),
                service,
            ))
            .await
            .map_err(|error| warn!(%error, "failed to start AutomationSchedulerService"))
            .ok(),
            None => None,
        };

        if !self.bots_enabled() {
            if let Some(scheduler) = automation_scheduler {
                shutdown_with_timeout(scheduler.shutdown()).await;
            }
            if let Some(service) = bot_service {
                shutdown_with_timeout(service.shutdown()).await;
            }

            return false;
        }

        let running = bot_service.is_some();
        *self.inner.bot_service.lock() = bot_service;
        *self.inner.automation_scheduler.lock() = automation_scheduler;

        running
    }

    pub(crate) async fn stop_bot_services_in_tokio(&self) {
        let _guard = self.inner.bot_lifecycle_lock.lock().await;
        self.stop_bot_services_locked().await;
    }

    async fn stop_bot_services_locked(&self) {
        let scheduler = self.inner.automation_scheduler.lock().take();

        if let Some(scheduler) = scheduler {
            shutdown_with_timeout(scheduler.shutdown()).await;
        }

        let bot_service = self.inner.bot_service.lock().take();

        if let Some(bot_service) = bot_service {
            shutdown_with_timeout(bot_service.shutdown()).await;
        }
    }

    /// Updates the desired Bot feature state and reconciles background Bot services off-thread.
    pub fn set_bots_enabled(
        &self,
        enabled: bool,
        cx: &App,
    ) -> impl Future<Output = Result<bool>> + 'static + use<> {
        self.inner.bots_enabled.store(enabled, Ordering::Release);
        let ready = self.inner.runtime_services_ready.load(Ordering::Acquire);
        let runtime = self.clone();

        call_tokio(cx, "bot lifecycle task failed", async move {
            if !ready && runtime.bots_enabled() {
                return Ok(false);
            }
            Ok(runtime.sync_bot_services_in_tokio().await)
        })
    }

    pub fn load_bot_state_snapshot(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<(Vec<WorkspaceConfig>, Vec<ChatRecord>)>> + 'static + use<>
    {
        self.call_runtime_flushed(cx, |rt| async move {
            rt.db().read(read_bot_workspaces_and_chats).await
        })
    }

    pub(crate) fn call_bot_service<T, E, F, Fut>(
        &self,
        cx: &App,
        op: F,
    ) -> impl Future<Output = Result<T>> + 'static + use<T, E, F, Fut>
    where
        T: Send + 'static,
        E: Into<anyhow::Error> + Send + 'static,
        F: FnOnce(BotRuntimeService) -> Fut + Send + 'static,
        Fut: Future<Output = result::Result<T, E>> + Send + 'static,
    {
        let enabled = self.bots_enabled();
        let service = self.bot_service();

        call_tokio(cx, "bot service task failed", async move {
            if !enabled {
                anyhow::bail!("Bots feature is disabled");
            }
            let service = service.context("Bot runtime is still starting")?;
            op(service).await.map_err(Into::into)
        })
    }

    pub fn list_bot_chats(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<ChatRecord>>> + 'static + use<> {
        self.call_runtime_flushed(cx, |rt| async move {
            rt.db()
                .read(|db| read_bot_workspaces_and_chats(db).map(|(_, chats)| chats))
                .await
        })
    }

    pub fn create_bot(
        &self,
        input: CreateBotInput,
        cx: &App,
    ) -> impl Future<Output = Result<(BotSummary, WorkspaceConfig)>> + 'static + use<> {
        let db = self.inner.db.clone();

        self.call_bot_service(cx, move |service| async move {
            let summary = service.create_bot(input).await?;
            let ws_id = summary.bot.workspace_id.clone();
            let workspace = db
                .read(move |db| db.get_workspace(&ws_id))
                .await?
                .context("Bot home workspace missing after creation")?;

            Ok::<_, anyhow::Error>((summary, workspace))
        })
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
        self.call_bot_service(cx, move |service| async move {
            service
                .create_bot_chat(CreateBotChatRequest {
                    bot,
                    provider,
                    title,
                    set_as_home_chat,
                    mode: BotSessionMode::Normal,
                    is_worker_session: false,
                    workspace_id_override: None,
                    cwd_override: None,
                    model_override: None,
                    thought_level_override: None,
                    permission_mode: None,
                    automation_id: None,
                    automation_run_id: None,
                })
                .await
        })
    }
}
