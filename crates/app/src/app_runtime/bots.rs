//! Async Bot runtime, Home workspace, Item, and Automation scheduler bridge on `AppRuntime`.

use std::cmp::Reverse;
use std::future::Future;
use std::path::PathBuf;
use std::result;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use gpui::App;
use nmd_base::id::{BotAutomationId, BotId, ChatId};
use nmd_bot::{
    AnswerBotItemResult, AutomationSchedulerService, BotHomeFiles, BotItemDetail, BotItemRef,
    BotRuntimeService, CreateBotAutomationRequest, CreateBotChatRequest, CreateBotInput,
    CreateBotItemRequest, UpdateBotAutomationRequest, UpdateBotItemRequest, is_valid_bot_slug,
};
use nmd_protocol::bot::{
    BotAutomationRecord, BotAutomationRunRecord, BotAutomationsSnapshot, BotCatalogSnapshot,
    BotItemRecord, BotItemsSnapshot, BotMemoryHistoryEntry, BotRecord, BotRecordPatch,
    BotSessionMode, BotSummary,
};
use nmd_protocol::workspace::ChatType;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatListFilter, ChatRecord, WorkspaceConfig};
use tokio::sync::watch;

use super::{AppRuntime, call_tokio};

macro_rules! bot_rpc {
    ($(
        $pub_fn:ident($($arg:ident: $arg_ty:ty),*) -> $ret:ty => $service_fn:ident, $label:literal;
    )*) => {
        $(
            pub fn $pub_fn(
                &self,
                $($arg: $arg_ty,)*
                cx: &App,
            ) -> impl Future<Output = Result<$ret>> + 'static + use<> {
                self.call_bot_service(cx, $label, move |service| async move {
                    service.$service_fn($($arg),*).await
                })
            }
        )*
    };
}

impl AppRuntime {
    /// Computes the Bot Home directory path purely in memory without touching the filesystem.
    pub fn bot_home_dir_for_slug(&self, slug: &str) -> Option<PathBuf> {
        is_valid_bot_slug(slug).then(|| self.inner.bots_root.join(slug))
    }

    fn bot_service(&self) -> Option<BotRuntimeService> {
        self.inner.bot_service.lock().clone()
    }

    fn automation_scheduler(&self) -> Option<AutomationSchedulerService> {
        self.inner.automation_scheduler.lock().clone()
    }

    pub fn bot_catalog_snapshot(&self) -> Arc<BotCatalogSnapshot> {
        self.bot_service()
            .map_or_else(Default::default, |s| s.catalog_snapshot())
    }

    pub fn bot_items_snapshot(&self) -> Arc<BotItemsSnapshot> {
        self.bot_service()
            .map_or_else(Default::default, |s| s.items_snapshot())
    }

    pub fn bot_automations_snapshot(&self) -> Arc<BotAutomationsSnapshot> {
        self.bot_service()
            .map_or_else(Default::default, |s| s.automations_snapshot())
    }

    pub fn subscribe_bot_catalog(&self) -> Option<watch::Receiver<Arc<BotCatalogSnapshot>>> {
        self.bot_service().map(|s| s.subscribe_catalog())
    }

    pub fn subscribe_bot_items(&self) -> Option<watch::Receiver<Arc<BotItemsSnapshot>>> {
        self.bot_service().map(|s| s.subscribe_items())
    }

    pub fn subscribe_bot_automations(
        &self,
    ) -> Option<watch::Receiver<Arc<BotAutomationsSnapshot>>> {
        self.bot_service().map(|s| s.subscribe_automations())
    }

    fn call_bot_service<T, E, F, Fut>(
        &self,
        cx: &App,
        join_err_label: &'static str,
        op: F,
    ) -> impl Future<Output = Result<T>> + 'static + use<T, E, F, Fut>
    where
        T: Send + 'static,
        E: Into<anyhow::Error> + Send + 'static,
        F: FnOnce(BotRuntimeService) -> Fut + Send + 'static,
        Fut: Future<Output = result::Result<T, E>> + Send + 'static,
    {
        let service = self.bot_service();
        call_tokio(cx, join_err_label, async move {
            let service = service.context("Bot runtime is still starting")?;
            op(service).await.map_err(Into::into)
        })
    }

    pub fn list_bot_home_workspaces(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<WorkspaceConfig>>> + 'static + use<> {
        self.call_runtime(
            cx,
            true,
            "list bot home workspaces task failed",
            |rt| async move { rt.db().read(|db| db.list_bot_home_workspaces()).await },
        )
    }

    pub fn list_bot_chats(
        &self,
        cx: &App,
    ) -> impl Future<Output = Result<Vec<ChatRecord>>> + 'static + use<> {
        self.call_runtime(cx, true, "list bot chats task failed", |rt| async move {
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

        self.call_bot_service(cx, "create bot task failed", move |service| async move {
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
        self.call_bot_service(
            cx,
            "create bot chat task failed",
            move |service| async move {
                service
                    .create_bot_chat(CreateBotChatRequest {
                        bot,
                        provider,
                        title,
                        set_as_home_chat,
                        mode: BotSessionMode::Normal,
                        automation_id: None,
                        automation_run_id: None,
                    })
                    .await
            },
        )
    }

    pub fn run_bot_automation_now(
        &self,
        automation_id: BotAutomationId,
        cx: &App,
    ) -> impl Future<Output = Result<BotAutomationRunRecord>> + 'static + use<> {
        let scheduler = self.automation_scheduler();
        call_tokio(cx, "run bot automation now task failed", async move {
            let scheduler = scheduler.context("Automation scheduler is still starting")?;
            Ok(scheduler.run_now(automation_id).await?)
        })
    }

    bot_rpc! {
        update_bot(bot_id: BotId, patch: BotRecordPatch) -> BotSummary => update_bot, "update bot task failed";
        delete_bot(bot_id: BotId, remove_home_dir: bool) -> Vec<ChatId> => delete_bot, "delete bot task failed";
        read_bot_home_files(bot_id: BotId) -> BotHomeFiles => read_home_files, "read bot home files task failed";
        save_bot_soul(bot_id: BotId, content: String) -> () => save_soul, "save bot soul task failed";
        save_bot_owner_memory(bot_id: BotId, content: String) -> Option<BotMemoryHistoryEntry> => save_owner_memory, "save bot memory task failed";
        undo_bot_memory_history(bot_id: BotId, history_id: i64) -> BotMemoryHistoryEntry => undo_memory_history, "undo bot memory task failed";
        list_bot_memory_history(bot_id: BotId, limit: usize) -> Vec<BotMemoryHistoryEntry> => list_memory_history, "list bot memory history task failed";
        create_bot_item(request: CreateBotItemRequest) -> BotItemRecord => create_item, "create bot item task failed";
        update_bot_item(request: UpdateBotItemRequest) -> BotItemRecord => update_item, "update bot item task failed";
        answer_bot_item(item_ref: BotItemRef, answer_text: String, expected_version: Option<u64>) -> AnswerBotItemResult => answer_item, "answer bot item task failed";
        get_bot_item_detail(item_ref: BotItemRef) -> BotItemDetail => get_item_detail, "get bot item detail task failed";
        create_bot_automation(request: CreateBotAutomationRequest) -> BotAutomationRecord => create_automation, "create bot automation task failed";
        update_bot_automation(request: UpdateBotAutomationRequest) -> BotAutomationRecord => update_automation, "update bot automation task failed";
        delete_bot_automation(automation_id: BotAutomationId) -> bool => delete_automation, "delete bot automation task failed";
    }
}
