//! Async Bot runtime, Home workspace, and Bot chat bridge on `AppRuntime`.

use std::cmp::Reverse;
use std::future::Future;
use std::path::PathBuf;
use std::result;

use anyhow::{Context as _, Result};
use gpui::App;
use nmd_bot::{
    AutomationSchedulerService, BotRuntimeService, CreateBotChatRequest, CreateBotInput,
    is_valid_bot_slug,
};
use nmd_protocol::bot::{BotRecord, BotSessionMode, BotSummary};
use nmd_protocol::workspace::ChatType;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatListFilter, ChatRecord, WorkspaceConfig};

use crate::app_runtime::{AppRuntime, call_tokio};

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
        let service = self.bot_service();
        call_tokio(cx, "bot service task failed", async move {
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
                .read(|db| {
                    let mut chats = Vec::new();

                    for workspace in db.list_bot_home_workspaces()? {
                        let mut ws_chats = db.list_chats(&ChatListFilter {
                            workspace_id: Some(workspace.id),
                            include_archived: false,
                            include_bot_homes: true,
                            chat_type: Some(ChatType::Main),
                            parent_chat_id: None,
                        })?;
                        chats.append(&mut ws_chats);
                    }

                    chats.sort_by_key(|chat| Reverse(chat.updated_at_ms));

                    Ok(chats)
                })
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
