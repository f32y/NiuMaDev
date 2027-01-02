//! Single-owner Tokio actor (`BotRuntimeService`) managing Bot lifecycle, Home directory sync,
//! `MEMORY.md` turn-end reconciliation, and lock-free `tokio::sync::watch` snapshots.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use nmd_base::FieldUpdate;
use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId, ProviderId, TranscriptItemId,
    WorkspaceId,
};
use nmd_base::time::now_ms;
use nmd_chat::ChatRuntime;
use nmd_chat::active_chat::{ActiveChat, PromptInjector};
use nmd_chat::agent_client::BoxFuture;
use nmd_chat::harness::HarnessRegistry;
use nmd_chat::host_events::HostEvent;
use nmd_chat::mcp::BuiltinToolProvider;
use nmd_chat::runtime::{ResumeChatRequest, new_local_chat_record};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPipeline, BotAutomationPrecheck, BotAutomationRecord,
    BotAutomationRunRecord, BotAutomationSchedule, BotAutomationTargetMode, BotAutomationUpdate,
    BotAutomationsSnapshot, BotCatalogSnapshot, BotItemCreateInput, BotItemRecord, BotItemStatus,
    BotItemUpdateInput, BotItemsSnapshot, BotMemoryHistoryEntry, BotRecord, BotSessionMeta,
    BotSessionMode, BotSummary, BotUpdate, DEFAULT_BOT_MISSED_RUN_GRACE_MS,
    MAX_BOT_PIPELINE_CONCURRENT_ITEMS, MAX_BOT_PIPELINE_TARGETS,
    MAX_BOT_PIPELINE_TASK_TIMEOUT_SECS, MIN_BOT_PIPELINE_TASK_TIMEOUT_SECS,
};
use nmd_protocol::chat::{AssistantMessageItem, TranscriptItem, TurnOutcome};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use nmd_storage::{DEFAULT_BOT_MEMORY_HISTORY_RETENTION, Database, StorageError};
use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, spawn_blocking};
use tracing::warn;
use uuid::Uuid;

use crate::error::{BotError, BotResult};
use crate::home::{
    BotHomeFiles, MEMORY_FILE_NAME, SOUL_FILE_NAME, allocate_unique_slug, atomic_write_text,
    extract_specialty_preview, initialize_bot_home, is_starter_soul, read_bot_home_files,
    resolve_bot_home_dir, sync_managed_home_files,
};
use crate::items::{
    AnswerBotItemResult, BotItemDetail, BotItemRef, CreateBotItemRequest, UpdateBotItemRequest,
    build_needs_you_attention_event, format_item_answer_context_note, format_item_answer_prompt,
    should_emit_needs_you_attention, validate_item_create, validate_item_update,
};
use crate::mcp_tools::BotMcpToolProvider;
use crate::memory_guard::BotMemoryGuard;
use crate::precheck::{MAX_PRECHECK_TIMEOUT_SECS, MIN_PRECHECK_TIMEOUT_SECS};
use crate::schedule::{compute_next_run_at_ms, validate_schedule};
use crate::turn_context::BotTurnContext;

/// Startup configuration for `BotRuntimeService`.
pub struct BotServiceConfig {
    pub db: Database,
    pub chat_runtime: Arc<ChatRuntime>,
    pub bots_root: PathBuf,
}

/// Input payload for creating a new persistent Bot.
#[derive(Clone, Debug)]
pub struct CreateBotInput {
    pub name: String,
    pub description: Option<String>,
    pub provider_id: ProviderId,
    pub model_override: Option<String>,
    pub thought_level_override: Option<String>,
    pub permission_mode: Option<String>,
    pub avatar_emoji: Option<String>,
    pub avatar_color: Option<String>,
}

/// Request payload for creating a persisted Bot conversation with Bot config overrides applied.
#[derive(Clone, Debug)]
pub struct CreateBotChatRequest {
    pub bot: BotRecord,
    pub provider: ProviderConfig,
    pub title: Option<String>,
    pub set_as_home_chat: bool,
    pub mode: BotSessionMode,
    pub is_worker_session: bool,
    pub workspace_id_override: Option<WorkspaceId>,
    pub cwd_override: Option<String>,
    pub model_override: Option<String>,
    pub thought_level_override: Option<String>,
    pub permission_mode: Option<String>,
    pub automation_id: Option<BotAutomationId>,
    pub automation_run_id: Option<BotAutomationRunId>,
}

/// Result returned by `BotRuntimeService::forget_memory`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryForgetResult {
    pub removed_lines: Vec<String>,
    pub history_entry: Option<BotMemoryHistoryEntry>,
}

/// Request payload for creating a scheduled Bot automation or one-shot reminder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateBotAutomationRequest {
    pub bot_id: BotId,
    pub name: String,
    pub prompt: String,
    pub schedule: BotAutomationSchedule,
    pub timezone: Option<String>,
    pub target_mode: BotAutomationTargetMode,
    pub precheck: Option<BotAutomationPrecheck>,
    pub pipeline: Option<BotAutomationPipeline>,
    pub enabled: bool,
    pub missed_run_grace_ms: Option<u64>,
}

/// Request payload for updating an existing Bot automation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateBotAutomationRequest {
    pub automation_id: BotAutomationId,
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub schedule: Option<BotAutomationSchedule>,
    pub timezone: FieldUpdate<String>,
    pub target_mode: Option<BotAutomationTargetMode>,
    pub precheck: FieldUpdate<BotAutomationPrecheck>,
    pub pipeline: FieldUpdate<BotAutomationPipeline>,
    pub enabled: Option<bool>,
    pub missed_run_grace_ms: Option<u64>,
}

type BotActorOp = Box<dyn FnOnce(&mut BotActor) -> BoxFuture<'_, ()> + Send>;

enum BotCommand {
    Run(BotActorOp),
    Shutdown { reply: oneshot::Sender<()> },
}

pub(crate) struct BackgroundActorSlot {
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl BackgroundActorSlot {
    pub(crate) fn new(handle: JoinHandle<()>) -> Arc<Self> {
        Arc::new(Self {
            handle: Mutex::new(Some(handle)),
        })
    }

    pub(crate) async fn join(&self) {
        let handle = self.handle.lock().take();

        if let Some(task) = handle {
            let _ = task.await;
        }
    }
}

pub(crate) async fn send_actor_request<Cmd, T>(
    cmd_tx: &mpsc::UnboundedSender<Cmd>,
    actor_name: &str,
    make_cmd: impl FnOnce(oneshot::Sender<BotResult<T>>) -> Cmd,
) -> BotResult<T> {
    let (reply_tx, reply_rx) = oneshot::channel();
    cmd_tx
        .send(make_cmd(reply_tx))
        .map_err(|_| BotError::Internal(format!("{actor_name} has shut down")))?;

    reply_rx
        .await
        .map_err(|_| BotError::Internal(format!("{actor_name} dropped reply")))?
}

pub(crate) async fn shutdown_actor<Cmd>(
    cmd_tx: &mpsc::UnboundedSender<Cmd>,
    slot: &BackgroundActorSlot,
    make_shutdown: impl FnOnce(oneshot::Sender<()>) -> Cmd,
) {
    let (reply, rx) = oneshot::channel();

    if cmd_tx.send(make_shutdown(reply)).is_ok() {
        let _ = rx.await;
    }

    slot.join().await;
}

macro_rules! watch_accessors {
    ($(#[doc = $doc:literal] $snap:ident / $sub:ident => $field:ident: $ty:ty;)*) => {
        $(
            #[doc = $doc]
            pub fn $snap(&self) -> Arc<$ty> {
                Arc::clone(&*self.$field.borrow())
            }

            pub fn $sub(&self) -> watch::Receiver<Arc<$ty>> {
                self.$field.clone()
            }
        )*
    };
}

macro_rules! actor_methods {
    ($(pub async fn $name:ident(&self $(, $arg:ident: $ty:ty)*) -> BotResult<$ret:ty> => $handler:ident;)*) => {
        $(
            pub async fn $name(&self $(, $arg: $ty)*) -> BotResult<$ret> {
                self.run_actor(move |actor| Box::pin(actor.$handler($($arg),*)))
                    .await
            }
        )*
    };
}

/// Cloneable async handle to the single-owner Bot runtime actor.
#[derive(Clone)]
pub struct BotRuntimeService {
    db: Database,
    chat_runtime: Arc<ChatRuntime>,
    cmd_tx: mpsc::UnboundedSender<BotCommand>,
    catalog_rx: watch::Receiver<Arc<BotCatalogSnapshot>>,
    items_rx: watch::Receiver<Arc<BotItemsSnapshot>>,
    automations_rx: watch::Receiver<Arc<BotAutomationsSnapshot>>,
    bots_root: PathBuf,
    turn_context: Arc<BotTurnContext>,
    mcp_tool_provider: Weak<dyn BuiltinToolProvider>,
    _actor_guard: Arc<BackgroundActorSlot>,
}

impl BotRuntimeService {
    /// Starts the Bot actor, loads initial snapshots and `MEMORY.md` baselines, and registers
    /// `BotMcpToolProvider` and `BotTurnContext` on `config.chat_runtime`.
    pub async fn start(config: BotServiceConfig) -> BotResult<Self> {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (catalog_tx, catalog_rx) = watch::channel(Arc::new(BotCatalogSnapshot::default()));
        let (items_tx, items_rx) = watch::channel(Arc::new(BotItemsSnapshot::default()));
        let (automations_tx, automations_rx) =
            watch::channel(Arc::new(BotAutomationsSnapshot::default()));

        let turn_context = Arc::new(BotTurnContext::new(
            config.bots_root.clone(),
            catalog_rx.clone(),
            Arc::downgrade(&config.chat_runtime),
        ));

        let host_events_rx = config.chat_runtime.subscribe_host_events();
        let db_for_handle = config.db.clone();

        let mut actor = BotActor {
            db: config.db,
            chat_runtime: Arc::clone(&config.chat_runtime),
            bots_root: config.bots_root.clone(),
            memory_guard: BotMemoryGuard::new(),
            specialty_cache: HashMap::new(),
            turn_context: Arc::clone(&turn_context),
            catalog_tx,
            items_tx,
            automations_tx,
        };
        actor.load_bots_on_start().await?;
        let handle = tokio::spawn(actor.run(cmd_rx, host_events_rx));

        let mut service = Self {
            db: db_for_handle,
            chat_runtime: Arc::clone(&config.chat_runtime),
            cmd_tx,
            catalog_rx,
            items_rx,
            automations_rx,
            bots_root: config.bots_root,
            turn_context: Arc::clone(&turn_context),
            mcp_tool_provider: Weak::<BotMcpToolProvider>::new(),
            _actor_guard: BackgroundActorSlot::new(handle),
        };

        let provider: Arc<dyn BuiltinToolProvider> =
            Arc::new(BotMcpToolProvider::new(service.clone()));
        service.mcp_tool_provider = Arc::downgrade(&provider);
        config.chat_runtime.register_builtin_tool_provider(provider);
        config.chat_runtime.set_prompt_injector(Some(turn_context));

        Ok(service)
    }

    pub fn bots_root(&self) -> &PathBuf {
        &self.bots_root
    }

    pub fn bot_home_dir(&self, slug: &str) -> BotResult<PathBuf> {
        resolve_bot_home_dir(&self.bots_root, slug)
    }

    pub fn turn_context(&self) -> &Arc<BotTurnContext> {
        &self.turn_context
    }

    watch_accessors! {
        /// Lock-free snapshot of all configured Bots and their derived badges.
        catalog_snapshot / subscribe_catalog => catalog_rx: BotCatalogSnapshot;
        /// Lock-free snapshot of all Bot items.
        items_snapshot / subscribe_items => items_rx: BotItemsSnapshot;
        /// Lock-free snapshot of all Bot automations and recent runs.
        automations_snapshot / subscribe_automations => automations_rx: BotAutomationsSnapshot;
    }

    actor_methods! {
        pub async fn create_bot(&self, input: CreateBotInput) -> BotResult<BotSummary> => handle_create_bot;
        pub async fn update_bot(&self, bot_id: BotId, patch: BotUpdate) -> BotResult<BotSummary> => handle_update_bot;
        pub async fn delete_bot(&self, bot_id: BotId, remove_home_dir: bool) -> BotResult<Vec<ChatId>> => handle_delete_bot;
        pub async fn save_soul(&self, bot_id: BotId, content: String) -> BotResult<()> => handle_save_soul;
        pub async fn save_owner_memory(&self, bot_id: BotId, content: String) -> BotResult<Option<BotMemoryHistoryEntry>> => handle_save_owner_memory;
        pub async fn forget_memory(&self, bot_id: BotId, query: String, author_chat_id: Option<ChatId>) -> BotResult<MemoryForgetResult> => handle_forget_memory;
        pub async fn undo_memory_history(&self, bot_id: BotId, history_id: i64) -> BotResult<BotMemoryHistoryEntry> => handle_undo_memory_history;
        pub async fn create_item(&self, request: CreateBotItemRequest) -> BotResult<BotItemRecord> => handle_create_item;
        pub async fn update_item(&self, request: UpdateBotItemRequest) -> BotResult<BotItemRecord> => handle_update_item;
        pub async fn create_automation(&self, request: CreateBotAutomationRequest) -> BotResult<BotAutomationRecord> => handle_create_automation;
        pub async fn update_automation(&self, request: UpdateBotAutomationRequest) -> BotResult<BotAutomationRecord> => handle_update_automation;
        pub async fn delete_automation(&self, automation_id: BotAutomationId) -> BotResult<bool> => handle_delete_automation;
        pub async fn refresh_snapshots(&self) -> BotResult<()> => refresh_all_snapshots;
    }

    /// Creates and persists a new main conversation inside a Bot's Home workspace with
    /// `BotSessionMeta` and Bot model, thought-level, and permission-mode overrides applied,
    /// registering a dormant `ActiveChat` and updating `bot.home_chat_id` when requested.
    pub async fn create_bot_chat(&self, request: CreateBotChatRequest) -> BotResult<ChatRecord> {
        let workspace_id = request
            .workspace_id_override
            .unwrap_or_else(|| request.bot.workspace_id.clone());

        let cwd = match trim_non_empty(request.cwd_override) {
            Some(override_cwd) => override_cwd,
            None => resolve_bot_home_dir(&self.bots_root, &request.bot.slug)?
                .to_string_lossy()
                .into_owned(),
        };

        let mut record = new_local_chat_record(
            &workspace_id,
            &request.provider,
            cwd,
            request.title.as_deref(),
        );

        if request.is_worker_session {
            // Worker sessions run on arbitrary target providers and must not inherit Bot Home
            // provider-specific model, thought-level, or permission overrides.
            record.last_model_id = trim_non_empty(request.model_override);
            record.last_thought_level = trim_non_empty(request.thought_level_override);
            record.last_mode_id = trim_non_empty(request.permission_mode);
        } else {
            record.last_model_id = trim_non_empty(request.model_override)
                .or_else(|| request.bot.model_override.clone());
            record.last_thought_level = trim_non_empty(request.thought_level_override)
                .or_else(|| request.bot.thought_level_override.clone());
            record.last_mode_id = trim_non_empty(request.permission_mode)
                .or_else(|| request.bot.permission_mode.clone());
        }

        record.backend_meta.bot_session = Some(BotSessionMeta {
            bot_id: request.bot.id.clone(),
            mode: request.mode,
            is_home_chat: request.set_as_home_chat,
            is_worker_session: request.is_worker_session,
            automation_id: request.automation_id,
            automation_run_id: request.automation_run_id,
        });

        self.chat_runtime.persist_local_chat(&record).await?;
        self.chat_runtime
            .register_new_local_chat(record.clone(), &request.provider);

        if request.set_as_home_chat {
            let _ = self
                .update_bot(
                    request.bot.id,
                    BotUpdate {
                        home_chat_id: FieldUpdate::Set(record.chat_id.clone()),
                        ..BotUpdate::default()
                    },
                )
                .await;
        }

        Ok(record)
    }

    /// Returns an existing persisted Home Chat for `bot`, creating one if none exists.
    pub async fn ensure_home_chat(&self, bot: &BotRecord) -> BotResult<ChatId> {
        if let Some(chat_id) = bot.home_chat_id.clone() {
            let lookup = chat_id.clone();

            if self
                .db
                .read(move |db| db.get_chat(&lookup))
                .await?
                .is_some()
            {
                return Ok(chat_id);
            }
        }

        let provider_id = bot.provider_id.clone();

        let provider = self
            .db
            .read(move |db| db.get_provider(&provider_id))
            .await?
            .ok_or_else(|| {
                BotError::NotFound(format!(
                    "Provider `{}` not found for bot `{}`",
                    bot.provider_id.as_str(),
                    bot.name
                ))
            })?;

        let record = self
            .create_bot_chat(CreateBotChatRequest {
                bot: bot.clone(),
                provider,
                title: Some(bot.name.clone()),
                set_as_home_chat: true,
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
            .await?;

        Ok(record.chat_id)
    }

    /// Posts a local assistant message directly into the Bot's Home Chat transcript (updating the
    /// live session if active and persisting to SQLite) without invoking an LLM turn.
    pub async fn post_direct_message_to_home_chat(
        &self,
        bot: &BotRecord,
        text: String,
    ) -> BotResult<ChatId> {
        let home_chat_id = self.ensure_home_chat(bot).await?;
        let trimmed = text.trim().to_string();

        if trimmed.is_empty() {
            return Ok(home_chat_id);
        }

        if let Some(active) = self.chat_runtime.get_active_chat(&home_chat_id) {
            active.append_local_assistant_message(trimmed).await?;
            return Ok(home_chat_id);
        }

        let chat_id_write = home_chat_id.clone();
        let now = now_ms();

        self.db
            .write(move |db| {
                let tail = db.read().get_transcript_tail(&chat_id_write, 1)?;
                let next_seq = tail
                    .last_seq
                    .map(|seq| usize::try_from(seq + 1).unwrap_or(tail.total_items))
                    .unwrap_or(tail.total_items);

                let next_turn = tail
                    .items
                    .last()
                    .map(TranscriptItem::turn)
                    .unwrap_or(0)
                    .saturating_add(1);

                let item = TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn: next_turn,
                    text: trimmed,
                    text_bytes: None,
                    text_omitted: false,
                    images: None,
                    async_questions: None,
                    streaming: false,
                    created_at_ms: now,
                }));

                db.append_transcript_items(&chat_id_write, next_seq, &[item])
            })
            .await?;

        Ok(home_chat_id)
    }

    /// Best-effort cancellation of any active turn running in `chat_id`.
    pub async fn cancel_chat_turn(&self, chat_id: &ChatId) {
        if let Some(active) = self.chat_runtime.get_active_chat(chat_id) {
            let _ = active.cancel_turn().await;
        }
    }

    /// Returns a live `ActiveChat` for `chat_id`, resuming dormant sessions and applying
    /// persisted chat or Bot model, thought-level, and permission-mode overrides.
    pub async fn ensure_live_bot_chat(
        &self,
        chat_id: &ChatId,
        bot: Option<&BotRecord>,
    ) -> BotResult<Arc<ActiveChat>> {
        if let Some(live) = self
            .chat_runtime
            .get_active_chat(chat_id)
            .filter(|chat| chat.is_live())
        {
            return Ok(live);
        }

        let chat_lookup = chat_id.clone();

        let chat = self
            .db
            .read(move |db| db.get_chat(&chat_lookup))
            .await?
            .ok_or_else(|| BotError::NotFound(format!("Chat `{}` not found", chat_id.as_str())))?;

        let is_worker = chat
            .backend_meta
            .bot_session
            .as_ref()
            .is_some_and(|meta| meta.is_worker_session);
        let effective_bot = if is_worker { None } else { bot };

        let provider_id = chat
            .provider_id
            .clone()
            .or_else(|| effective_bot.map(|record| record.provider_id.clone()))
            .unwrap_or_else(|| ProviderId::from(chat.provider_type.as_str()));

        let provider_lookup = provider_id.clone();

        let provider = self
            .db
            .read(move |db| db.get_provider(&provider_lookup))
            .await?
            .ok_or_else(|| {
                BotError::NotFound(format!("Provider `{}` not found", provider_id.as_str()))
            })?;

        let mcp_servers = self
            .chat_runtime
            .effective_mcp_servers(&chat.workspace_id)
            .await
            .unwrap_or_default();

        let active = self
            .chat_runtime
            .resume_chat(ResumeChatRequest {
                chat_id: chat.chat_id.clone(),
                provider: provider.clone(),
                mcp_servers,
                allow_html_file_read: false,
                bot_context: None,
            })
            .await?;

        apply_bot_chat_overrides(
            self.chat_runtime.harnesses(),
            &active,
            &provider,
            &chat,
            effective_bot,
        )
        .await;

        Ok(active)
    }

    /// Ensures `chat_id` is live and submits `prompt_text` with an optional correlation token.
    pub async fn wake_and_submit_prompt(
        &self,
        chat_id: &ChatId,
        bot: Option<&BotRecord>,
        prompt_text: String,
        correlation_id: Option<String>,
    ) -> BotResult<Arc<ActiveChat>> {
        let active = self.ensure_live_bot_chat(chat_id, bot).await?;
        active
            .submit_prompt_with_correlation(prompt_text, Vec::new(), Vec::new(), correlation_id)
            .await?;
        Ok(active)
    }

    /// Records an owner answer on a `NeedsYou` work item and wakes its target Bot chat through the
    /// unified live-or-dormant submit path, queueing a fallback context note only if wake fails.
    pub async fn answer_item(
        &self,
        item_ref: BotItemRef,
        answer_text: String,
        expected_version: Option<u64>,
    ) -> BotResult<AnswerBotItemResult> {
        let persisted = self
            .run_actor(move |actor| {
                Box::pin(actor.handle_answer_item(item_ref, answer_text, expected_version))
            })
            .await?;

        let mut woke_live_chat = false;

        if let Some(ref chat_id) = persisted.wake_chat_id {
            match self
                .wake_and_submit_prompt(
                    chat_id,
                    Some(&persisted.bot),
                    persisted.wake_prompt.clone(),
                    None,
                )
                .await
            {
                Ok(_) => woke_live_chat = true,
                Err(error) => {
                    warn!(
                        chat_id = chat_id.as_str(),
                        item_number = persisted.item.number,
                        %error,
                        "failed to wake or submit prompt to bot chat; queueing context note"
                    );

                    self.turn_context.enqueue_chat_note(
                        chat_id,
                        format_item_answer_context_note(&persisted.item, &persisted.trimmed_answer),
                    );
                }
            }
        }

        Ok(AnswerBotItemResult {
            item: persisted.item,
            wake_chat_id: persisted.wake_chat_id,
            woke_live_chat,
            wake_prompt: persisted.wake_prompt,
        })
    }

    pub async fn read_home_files(&self, bot_id: BotId) -> BotResult<BotHomeFiles> {
        let bot = require_bot(&self.db, &bot_id).await?;
        let home_dir = resolve_bot_home_dir(&self.bots_root, &bot.slug)?;

        run_blocking_io("Read bot home", move || read_bot_home_files(&home_dir)).await
    }

    pub async fn list_memory_history(
        &self,
        bot_id: BotId,
        limit: usize,
    ) -> BotResult<Vec<BotMemoryHistoryEntry>> {
        let _ = require_bot(&self.db, &bot_id).await?;

        Ok(self
            .db
            .read(move |db| db.list_bot_memory_history(&bot_id, limit))
            .await?)
    }

    pub async fn list_items(
        &self,
        bot_id: Option<BotId>,
        status: Option<BotItemStatus>,
        limit: Option<usize>,
    ) -> BotResult<Vec<BotItemRecord>> {
        if let Some(ref bot_id) = bot_id {
            let _ = require_bot(&self.db, bot_id).await?;
        }

        Ok(self
            .db
            .read(move |db| db.list_bot_items(bot_id.as_ref(), status, limit))
            .await?)
    }

    pub async fn get_item_detail(&self, item_ref: BotItemRef) -> BotResult<BotItemDetail> {
        let item = resolve_item(&self.db, &item_ref).await?;
        let item_id = item.id.clone();

        let events = self
            .db
            .read(move |db| db.list_bot_item_events(&item_id, None))
            .await?;

        Ok(BotItemDetail { item, events })
    }

    pub async fn list_automations(
        &self,
        bot_id: Option<BotId>,
        include_disabled: bool,
    ) -> BotResult<Vec<BotAutomationRecord>> {
        if let Some(ref bot_id) = bot_id {
            let _ = require_bot(&self.db, bot_id).await?;
        }

        let mut automations = self
            .db
            .read(move |db| db.list_bot_automations(bot_id.as_ref()))
            .await?;

        if !include_disabled {
            automations.retain(|entry| entry.enabled);
        }

        Ok(automations)
    }

    pub async fn list_automation_runs(
        &self,
        automation_id: BotAutomationId,
        limit: usize,
    ) -> BotResult<Vec<BotAutomationRunRecord>> {
        Ok(self
            .db
            .read(move |db| db.list_bot_automation_runs(&automation_id, limit))
            .await?)
    }

    pub async fn shutdown(&self) {
        if let Some(provider) = self.mcp_tool_provider.upgrade() {
            self.chat_runtime
                .unregister_builtin_tool_provider(&provider);
        }

        let injector: Arc<dyn PromptInjector> = self.turn_context.clone();
        self.chat_runtime.unregister_prompt_injector(&injector);

        shutdown_actor(&self.cmd_tx, &self._actor_guard, |reply| {
            BotCommand::Shutdown { reply }
        })
        .await;
    }

    async fn run_actor<T, F>(&self, op: F) -> BotResult<T>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut BotActor) -> BoxFuture<'a, BotResult<T>> + Send + 'static,
    {
        send_actor_request(&self.cmd_tx, "Bot runtime actor", |reply_tx| {
            BotCommand::Run(Box::new(move |actor| {
                Box::pin(async move {
                    let _ = reply_tx.send(op(actor).await);
                })
            }))
        })
        .await
    }
}

struct BotActor {
    db: Database,
    chat_runtime: Arc<ChatRuntime>,
    bots_root: PathBuf,
    memory_guard: BotMemoryGuard,
    specialty_cache: HashMap<BotId, Option<String>>,
    turn_context: Arc<BotTurnContext>,
    catalog_tx: watch::Sender<Arc<BotCatalogSnapshot>>,
    items_tx: watch::Sender<Arc<BotItemsSnapshot>>,
    automations_tx: watch::Sender<Arc<BotAutomationsSnapshot>>,
}

impl BotActor {
    async fn load_bots_on_start(&mut self) -> BotResult<()> {
        let bots = self.db.read(|db| db.list_bots()).await?;
        let root = self.bots_root.clone();

        let seed_inputs: Vec<(BotId, String, String)> = bots
            .into_iter()
            .map(|bot| (bot.id, bot.slug, bot.name))
            .collect();

        let instruction_shims = self.chat_runtime.harnesses().collect_instruction_shims();

        let loaded_bots = run_blocking_io("Bot startup load", move || {
            let mut results = Vec::with_capacity(seed_inputs.len());

            for (bot_id, slug, name) in seed_inputs {
                let Ok(home_dir) = resolve_bot_home_dir(&root, &slug) else {
                    continue;
                };

                let files = initialize_bot_home(&home_dir, &name, None, &instruction_shims)
                    .unwrap_or_else(|error| {
                        warn!(
                            bot_id = bot_id.as_str(),
                            slug = %slug,
                            %error,
                            "failed to initialize bot home directory during startup"
                        );

                        BotHomeFiles::default()
                    });
                results.push((bot_id, files));
            }

            Ok(results)
        })
        .await?;

        for (bot_id, files) in loaded_bots {
            self.memory_guard.seed(bot_id.clone(), &files.memory);
            self.specialty_cache
                .insert(bot_id, extract_specialty_preview(&files.soul));
        }

        self.refresh_all_snapshots().await
    }

    async fn run(
        mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<BotCommand>,
        mut host_events_rx: broadcast::Receiver<HostEvent>,
    ) {
        loop {
            tokio::select! {
                Some(cmd) = cmd_rx.recv() => match cmd {
                    BotCommand::Run(op) => op(&mut self).await,
                    BotCommand::Shutdown { reply } => {
                        let _ = reply.send(());
                        break;
                    }
                },

                event = host_events_rx.recv() => match event {
                    Ok(HostEvent::TurnSettled { chat_id, workspace_id, outcome, .. }) => {
                        self.handle_turn_settled(chat_id, workspace_id, outcome).await;
                    }
                    Ok(HostEvent::ChatDeleted { chat_id }) => {
                        self.turn_context.clear_chat(&chat_id);
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "bot actor lagged behind host event bus");
                        let _ = self.refresh_all_snapshots().await;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                else => break,
            }
        }
    }

    async fn handle_create_bot(&mut self, input: CreateBotInput) -> BotResult<BotSummary> {
        let name = require_non_empty(&input.name, "Bot name cannot be empty")?;
        let provider_id = input.provider_id.clone();

        let (provider_exists, existing_bots) = self
            .db
            .read(move |db| Ok((db.get_provider(&provider_id)?.is_some(), db.list_bots()?)))
            .await?;

        if !provider_exists {
            return Err(BotError::NotFound(format!(
                "Provider `{}` not found",
                input.provider_id.as_str()
            )));
        }

        let existing_slugs: Vec<String> = existing_bots.iter().map(|b| b.slug.clone()).collect();

        let next_sort_order = existing_bots
            .iter()
            .map(|b| b.sort_order)
            .max()
            .map_or(0, |max| max.saturating_add(1));

        let bots_root = self.bots_root.clone();
        let name_for_fs = name.clone();
        let description = input.description.clone();
        let instruction_shims = self.chat_runtime.harnesses().collect_instruction_shims();

        let (slug, home_dir, files) = run_blocking_io("Bot home init", move || {
            fs::create_dir_all(&bots_root)?;

            let slug = allocate_unique_slug(&name_for_fs, |candidate| {
                existing_slugs.iter().any(|existing| existing == candidate)
                    || bots_root.join(candidate).exists()
            });
            let home_dir = resolve_bot_home_dir(&bots_root, &slug)?;

            let files = initialize_bot_home(
                &home_dir,
                &name_for_fs,
                description.as_deref(),
                &instruction_shims,
            )?;

            Ok((slug, home_dir, files))
        })
        .await?;

        let now = now_ms();
        let bot_id = BotId::from(Uuid::new_v4().to_string());
        let workspace_id = WorkspaceId::from(Uuid::new_v4().to_string());

        let home_workspace = WorkspaceConfig {
            id: workspace_id.clone(),
            name: name.clone(),
            root_path: home_dir.to_string_lossy().into_owned(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: Some(input.provider_id.clone()),
            workspace_type: WorkspaceType::BotHome,
            bot_id: Some(bot_id.clone()),
            temporary: false,
            pinned: false,
            created_at_ms: now,
            updated_at_ms: now,
        };

        let bot = BotRecord {
            id: bot_id.clone(),
            name,
            slug,
            workspace_id,
            provider_id: input.provider_id,
            model_override: trim_non_empty(input.model_override),
            thought_level_override: trim_non_empty(input.thought_level_override),
            permission_mode: trim_non_empty(input.permission_mode),
            avatar_emoji: trim_non_empty(input.avatar_emoji),
            avatar_color: trim_non_empty(input.avatar_color),
            home_chat_id: None,
            first_run: is_starter_soul(&files.soul),
            paused: false,
            sort_order: next_sort_order,
            config: json!({}),
            created_at_ms: now,
            updated_at_ms: now,
        };
        let bot_write = bot.clone();
        self.db
            .write(move |db| db.create_bot_with_home_workspace(&home_workspace, &bot_write))
            .await?;

        self.memory_guard.seed(bot_id.clone(), &files.memory);
        let specialty_preview = extract_specialty_preview(&files.soul);
        self.specialty_cache
            .insert(bot_id, specialty_preview.clone());
        self.refresh_snapshots(false, false).await?;

        Ok(BotSummary {
            bot,
            specialty_preview,
            needs_you_count: 0,
            active_run_count: 0,
        })
    }

    async fn handle_update_bot(
        &mut self,
        bot_id: BotId,
        mut patch: BotUpdate,
    ) -> BotResult<BotSummary> {
        patch.name = patch
            .name
            .as_deref()
            .map(|raw| require_non_empty(raw, "Bot name cannot be empty"))
            .transpose()?;

        let name_updated = patch.name.is_some();
        let bot_id_write = bot_id.clone();
        let now = now_ms();

        let updated = self
            .db
            .write(move |db| db.update_bot(&bot_id_write, patch, now))
            .await
            .map_err(map_storage_error)?;

        if name_updated {
            let home_dir = resolve_bot_home_dir(&self.bots_root, &updated.slug)?;
            let next_name = updated.name.clone();
            let instruction_shims = self.chat_runtime.harnesses().collect_instruction_shims();
            let _ = spawn_blocking(move || {
                sync_managed_home_files(&home_dir, &next_name, &instruction_shims)
            })
            .await;
        }

        self.refresh_snapshots(false, false).await?;

        Ok(self
            .catalog_tx
            .borrow()
            .bots
            .iter()
            .find(|entry| entry.bot.id == bot_id)
            .cloned()
            .unwrap_or_else(|| BotSummary {
                specialty_preview: self.specialty_cache.get(&bot_id).cloned().flatten(),
                bot: updated,
                needs_you_count: 0,
                active_run_count: 0,
            }))
    }

    async fn handle_delete_bot(
        &mut self,
        bot_id: BotId,
        remove_home_dir: bool,
    ) -> BotResult<Vec<ChatId>> {
        let bot_id_read = bot_id.clone();

        let Some(bot) = self.db.read(move |db| db.get_bot(&bot_id_read)).await? else {
            return Ok(Vec::new());
        };

        let active_bot_chats: Vec<ChatId> = self
            .chat_runtime
            .active_chats_snapshot()
            .into_iter()
            .filter(|(_, chat)| chat.workspace_id() == bot.workspace_id)
            .map(|(chat_id, _)| chat_id)
            .collect();

        for chat_id in &active_bot_chats {
            self.chat_runtime
                .close_chat_without_db(chat_id, false)
                .await;
            self.turn_context.clear_chat(chat_id);
        }

        let bot_id_delete = bot_id.clone();
        let deleted_chats = self
            .db
            .write(move |db| db.delete_bot(&bot_id_delete))
            .await?;

        for chat_id in &deleted_chats {
            self.turn_context.clear_chat(chat_id);
        }

        self.memory_guard.remove_bot(&bot_id);
        self.specialty_cache.remove(&bot_id);
        self.turn_context.clear_bot(&bot_id);

        if remove_home_dir && let Ok(home_dir) = resolve_bot_home_dir(&self.bots_root, &bot.slug) {
            let _ = spawn_blocking(move || {
                if home_dir.exists() {
                    let _ = fs::remove_dir_all(&home_dir);
                }
            })
            .await;
        }

        self.refresh_all_snapshots().await?;

        Ok(deleted_chats)
    }

    async fn handle_save_soul(&mut self, bot_id: BotId, content: String) -> BotResult<()> {
        let bot = require_bot(&self.db, &bot_id).await?;
        let home_dir = resolve_bot_home_dir(&self.bots_root, &bot.slug)?;

        write_text_blocking(
            home_dir.join(SOUL_FILE_NAME),
            content.clone(),
            "Write SOUL.md",
        )
        .await?;

        self.specialty_cache
            .insert(bot_id.clone(), extract_specialty_preview(&content));

        if bot.first_run && !is_starter_soul(&content) {
            let _ = self.clear_first_run(&bot_id).await;
        }

        self.refresh_snapshots(false, false).await
    }

    async fn mutate_memory_file<T, F>(
        &mut self,
        bot_id: &BotId,
        author_type: BotActorType,
        author_chat_id: Option<ChatId>,
        mutate: F,
    ) -> BotResult<(Option<BotMemoryHistoryEntry>, T)>
    where
        F: FnOnce(&mut BotMemoryGuard, &str) -> BotResult<(Option<(String, String, String)>, T)>,
    {
        let bot = require_bot(&self.db, bot_id).await?;
        let home_dir = resolve_bot_home_dir(&self.bots_root, &bot.slug)?;
        let home_for_read = home_dir.clone();
        let files = run_blocking_io("Read MEMORY.md", move || {
            read_bot_home_files(&home_for_read)
        })
        .await?;

        let (change, value) = mutate(&mut self.memory_guard, &files.memory)?;

        let Some((before_text, after_text, summary)) = change else {
            return Ok((None, value));
        };

        write_text_blocking(
            home_dir.join(MEMORY_FILE_NAME),
            after_text.clone(),
            "Write MEMORY.md",
        )
        .await?;

        let entry = self
            .append_memory_history(
                bot_id,
                author_type,
                author_chat_id,
                &summary,
                &before_text,
                &after_text,
            )
            .await?;

        Ok((Some(entry), value))
    }

    async fn handle_save_owner_memory(
        &mut self,
        bot_id: BotId,
        content: String,
    ) -> BotResult<Option<BotMemoryHistoryEntry>> {
        let (entry, ()) = self
            .mutate_memory_file(&bot_id, BotActorType::Owner, None, |guard, current| {
                let change = guard
                    .apply_owner_save(&bot_id, current, &content)
                    .map(|(before, after)| (before, after, "Edited MEMORY.md".to_string()));
                Ok((change, ()))
            })
            .await?;

        Ok(entry)
    }

    async fn handle_forget_memory(
        &mut self,
        bot_id: BotId,
        query: String,
        author_chat_id: Option<ChatId>,
    ) -> BotResult<MemoryForgetResult> {
        let (history_entry, removed_lines) = self
            .mutate_memory_file(
                &bot_id,
                BotActorType::Bot,
                author_chat_id,
                |guard, current| {
                    let outcome = guard.apply_forget(&bot_id, current, &query)?;

                    if outcome.removed_lines.is_empty() {
                        return Ok((None, Vec::new()));
                    }

                    let summary = if outcome.removed_lines.len() == 1 {
                        format!("Forgot memory entry: {}", query.trim())
                    } else {
                        format!(
                            "Forgot {} memory entries matching: {}",
                            outcome.removed_lines.len(),
                            query.trim()
                        )
                    };

                    Ok((
                        Some((outcome.before_text, outcome.after_text, summary)),
                        outcome.removed_lines,
                    ))
                },
            )
            .await?;

        Ok(MemoryForgetResult {
            removed_lines,
            history_entry,
        })
    }

    async fn handle_undo_memory_history(
        &mut self,
        bot_id: BotId,
        history_id: i64,
    ) -> BotResult<BotMemoryHistoryEntry> {
        let target = self
            .db
            .read(move |db| db.get_bot_memory_history_entry(history_id))
            .await?
            .ok_or_else(|| {
                BotError::NotFound(format!("Memory history entry `{history_id}` not found"))
            })?;

        if target.bot_id != bot_id {
            return Err(BotError::InvalidInput(format!(
                "Memory history entry `{history_id}` does not belong to bot `{bot_id}`"
            )));
        }

        let summary = format!("Undo: {}", target.summary);

        let (entry, ()) = self
            .mutate_memory_file(&bot_id, BotActorType::Owner, None, |guard, current| {
                let (before, after) = guard
                    .apply_owner_save(&bot_id, current, &target.before_text)
                    .unwrap_or_else(|| (current.to_string(), target.before_text.clone()));
                Ok((Some((before, after, summary)), ()))
            })
            .await?;

        entry.ok_or_else(|| BotError::Internal("Undo memory write produced no history".to_string()))
    }

    async fn handle_create_item(
        &mut self,
        request: CreateBotItemRequest,
    ) -> BotResult<BotItemRecord> {
        let bot = require_bot(&self.db, &request.bot_id).await?;
        let question = validate_item_create(&request.title, request.status, request.question)?;
        let now = now_ms();

        let input = BotItemCreateInput {
            id: BotItemId::from(Uuid::new_v4().to_string()),
            bot_id: request.bot_id,
            origin_chat_id: request.origin_chat_id,
            title: request.title.trim().to_string(),
            description: request.description,
            done_means: request.done_means,
            status: request.status,
            wait_note: trim_non_empty(request.wait_note),
            question,
            links: request.links,
            actor_type: request.actor_type,
            now_ms: now,
        };

        let created = self
            .db
            .write(move |db| db.create_bot_item(input))
            .await
            .map_err(map_storage_error)?;

        self.refresh_snapshots(true, false).await?;
        self.maybe_emit_needs_you_attention(&bot, None, None, &created, now);

        Ok(created)
    }

    async fn handle_update_item(
        &mut self,
        request: UpdateBotItemRequest,
    ) -> BotResult<BotItemRecord> {
        let current = resolve_item(&self.db, &request.item_ref).await?;
        let bot = require_bot(&self.db, &current.bot_id).await?;
        let question_patch = validate_item_update(&current, request.status, request.question)?;
        let prev_status = current.status;
        let prev_ask = current.question.as_ref().map(|q| q.ask.clone());
        let item_id = current.id.clone();
        let now = now_ms();

        let input = BotItemUpdateInput {
            expected_version: request.expected_version,
            title: request.title,
            description: request.description,
            done_means: request.done_means,
            status: request.status,
            wait_note: request.wait_note,
            question: question_patch,
            append_links: request.append_links,
            comment: request.comment,
            actor_type: Some(request.actor_type),
            now_ms: now,
        };

        let updated = self
            .db
            .write(move |db| db.update_bot_item(&item_id, input))
            .await
            .map_err(map_storage_error)?;

        self.refresh_snapshots(true, false).await?;

        self.maybe_emit_needs_you_attention(
            &bot,
            Some(prev_status),
            prev_ask.as_deref(),
            &updated,
            now,
        );

        Ok(updated)
    }

    async fn handle_answer_item(
        &mut self,
        item_ref: BotItemRef,
        answer_text: String,
        expected_version: Option<u64>,
    ) -> BotResult<AnsweredItemContext> {
        let trimmed = require_non_empty(&answer_text, "Answer text cannot be empty")?;
        let current = resolve_item(&self.db, &item_ref).await?;
        let bot = require_bot(&self.db, &current.bot_id).await?;
        let item_id = current.id.clone();
        let answer_write = trimmed.clone();
        let now = now_ms();

        let updated = self
            .db
            .write(move |db| {
                db.answer_bot_item_question(&item_id, &answer_write, expected_version, now)
            })
            .await
            .map_err(map_storage_error)?;

        self.refresh_snapshots(true, false).await?;

        let wake_chat_id = updated
            .origin_chat_id
            .clone()
            .or_else(|| bot.home_chat_id.clone());
        let wake_prompt = format_item_answer_prompt(&updated, &trimmed);

        Ok(AnsweredItemContext {
            item: updated,
            bot,
            wake_chat_id,
            wake_prompt,
            trimmed_answer: trimmed,
        })
    }

    async fn handle_create_automation(
        &mut self,
        request: CreateBotAutomationRequest,
    ) -> BotResult<BotAutomationRecord> {
        let _ = require_bot(&self.db, &request.bot_id).await?;
        let name = require_non_empty(&request.name, "Automation name cannot be empty")?;
        let pipeline = sanitize_pipeline(request.pipeline)?;

        let prompt = if pipeline.is_some() {
            request.prompt.trim().to_string()
        } else {
            require_non_empty(&request.prompt, "Automation prompt cannot be empty")?
        };

        let timezone = trim_non_empty(request.timezone);
        validate_schedule(&request.schedule, timezone.as_deref())?;
        let precheck = sanitize_precheck(request.precheck)?;
        let now = now_ms();
        let id = BotAutomationId::from(Uuid::new_v4().to_string());
        let once = request.schedule.is_once();

        let next_run_at_ms = if request.enabled {
            compute_next_run_at_ms(&id, &request.schedule, timezone.as_deref(), now)?
        } else {
            None
        };

        let record = BotAutomationRecord {
            id,
            bot_id: request.bot_id,
            name,
            prompt,
            schedule: request.schedule,
            timezone,
            target_mode: request.target_mode,
            precheck,
            pipeline,
            enabled: request.enabled,
            once,
            missed_run_grace_ms: request
                .missed_run_grace_ms
                .unwrap_or(DEFAULT_BOT_MISSED_RUN_GRACE_MS),
            next_run_at_ms,
            last_run_at_ms: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        let record_write = record.clone();
        self.db
            .write(move |db| db.upsert_bot_automation(&record_write))
            .await?;

        self.refresh_snapshots(false, true).await?;

        Ok(record)
    }

    async fn handle_update_automation(
        &mut self,
        request: UpdateBotAutomationRequest,
    ) -> BotResult<BotAutomationRecord> {
        let existing = require_automation(&self.db, &request.automation_id).await?;

        let next_name = request
            .name
            .as_deref()
            .map(|raw| require_non_empty(raw, "Automation name cannot be empty"))
            .transpose()?;

        let pipeline_patch = match request.pipeline {
            FieldUpdate::Unchanged => FieldUpdate::Unchanged,
            FieldUpdate::Clear => FieldUpdate::Clear,
            FieldUpdate::Set(pipe) => FieldUpdate::from_option(sanitize_pipeline(Some(pipe))?),
        };

        let has_effective_pipeline = match &pipeline_patch {
            FieldUpdate::Unchanged => existing.pipeline.is_some(),
            FieldUpdate::Clear => false,
            FieldUpdate::Set(_) => true,
        };

        let next_prompt = match request.prompt.as_deref() {
            Some(raw) if has_effective_pipeline => Some(raw.trim().to_string()),
            Some(raw) => Some(require_non_empty(raw, "Automation prompt cannot be empty")?),
            None => {
                if !has_effective_pipeline && existing.prompt.trim().is_empty() {
                    return Err(BotError::InvalidInput(
                        "Automation prompt cannot be empty when pipeline is cleared".to_string(),
                    ));
                }

                None
            }
        };

        let tz_patch = match request.timezone {
            FieldUpdate::Unchanged => FieldUpdate::Unchanged,
            FieldUpdate::Clear => FieldUpdate::Clear,
            FieldUpdate::Set(raw) => FieldUpdate::from_option(trim_non_empty(Some(raw))),
        };

        let effective_tz = match &tz_patch {
            FieldUpdate::Unchanged => existing.timezone.as_deref(),
            FieldUpdate::Clear => None,
            FieldUpdate::Set(tz) => Some(tz.as_str()),
        };

        let effective_schedule = request.schedule.as_ref().unwrap_or(&existing.schedule);
        validate_schedule(effective_schedule, effective_tz)?;

        let precheck_patch = match request.precheck {
            FieldUpdate::Unchanged => FieldUpdate::Unchanged,
            FieldUpdate::Clear => FieldUpdate::Clear,
            FieldUpdate::Set(pre) => FieldUpdate::from_option(sanitize_precheck(Some(pre))?),
        };

        let effective_enabled = request.enabled.unwrap_or(existing.enabled);
        let schedule_or_tz_changed =
            request.schedule.is_some() || !matches!(tz_patch, FieldUpdate::Unchanged);
        let enabled_changed = request.enabled.is_some_and(|val| val != existing.enabled);
        let now = now_ms();

        let next_run_patch = if !effective_enabled {
            FieldUpdate::Clear
        } else if schedule_or_tz_changed || enabled_changed || existing.next_run_at_ms.is_none() {
            FieldUpdate::from_option(compute_next_run_at_ms(
                &existing.id,
                effective_schedule,
                effective_tz,
                now,
            )?)
        } else {
            FieldUpdate::Unchanged
        };

        let once_patch = request.schedule.as_ref().map(|sched| sched.is_once());

        let patch = BotAutomationUpdate {
            name: next_name,
            prompt: next_prompt,
            schedule: request.schedule,
            timezone: tz_patch,
            target_mode: request.target_mode,
            precheck: precheck_patch,
            pipeline: pipeline_patch,
            enabled: request.enabled,
            once: once_patch,
            missed_run_grace_ms: request.missed_run_grace_ms,
            next_run_at_ms: next_run_patch,
            last_run_at_ms: FieldUpdate::Unchanged,
        };

        let id_write = request.automation_id;

        let updated = self
            .db
            .write(move |db| db.update_bot_automation(&id_write, patch, now))
            .await
            .map_err(map_storage_error)?;

        self.refresh_snapshots(false, true).await?;

        Ok(updated)
    }

    async fn handle_delete_automation(
        &mut self,
        automation_id: BotAutomationId,
    ) -> BotResult<bool> {
        let deleted = self
            .db
            .write(move |db| db.delete_bot_automation(&automation_id))
            .await?;

        if deleted {
            self.refresh_snapshots(false, true).await?;
        }

        Ok(deleted)
    }

    async fn is_worker_session(&self, chat_id: &ChatId) -> bool {
        if let Some(active) = self.chat_runtime.get_active_chat(chat_id) {
            return active
                .bot_session()
                .is_some_and(|meta| meta.is_worker_session);
        }

        let lookup = chat_id.clone();

        self.db
            .read(move |db| db.get_chat(&lookup))
            .await
            .ok()
            .flatten()
            .and_then(|record| record.backend_meta.bot_session)
            .is_some_and(|meta| meta.is_worker_session)
    }

    async fn handle_turn_settled(
        &mut self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        outcome: TurnOutcome,
    ) {
        if self.is_worker_session(&chat_id).await {
            return;
        }

        let Ok(Some(bot)) = self
            .db
            .read(move |db| db.get_bot_by_workspace_id(&workspace_id))
            .await
        else {
            return;
        };

        let Ok(home_dir) = resolve_bot_home_dir(&self.bots_root, &bot.slug) else {
            return;
        };

        let home_for_read = home_dir.clone();

        let Ok(files) = run_blocking_io("Read MEMORY.md", move || {
            read_bot_home_files(&home_for_read)
        })
        .await
        else {
            return;
        };

        let reconcile = self
            .memory_guard
            .reconcile_after_turn(&bot.id, &files.memory);

        if reconcile.needs_write_back {
            match write_text_blocking(
                home_dir.join(MEMORY_FILE_NAME),
                reconcile.final_text,
                "Restore MEMORY.md",
            )
            .await
            {
                Ok(()) => {
                    self.turn_context
                        .record_restored_memory(&bot.id, reconcile.restored_lines);
                }
                Err(error) => {
                    warn!(
                        bot_id = bot.id.as_str(),
                        %error,
                        "failed to restore removed lines to MEMORY.md"
                    );
                }
            }
        }

        if let Some(diff) = reconcile.history_diff {
            let _ = self
                .append_memory_history(
                    &bot.id,
                    BotActorType::Bot,
                    Some(chat_id),
                    &diff.summary,
                    &diff.before_text,
                    &diff.after_text,
                )
                .await;
        }

        let mut catalog_dirty = false;
        let next_preview = extract_specialty_preview(&files.soul);

        if self.specialty_cache.get(&bot.id) != Some(&next_preview) {
            self.specialty_cache.insert(bot.id.clone(), next_preview);
            catalog_dirty = true;
        }

        if bot.first_run
            && (outcome == TurnOutcome::Completed || !is_starter_soul(&files.soul))
            && self.clear_first_run(&bot.id).await
        {
            catalog_dirty = true;
        }

        if catalog_dirty {
            let _ = self.refresh_snapshots(false, false).await;
        }
    }

    async fn clear_first_run(&self, bot_id: &BotId) -> bool {
        let bot_id_patch = bot_id.clone();
        let now = now_ms();

        self.db
            .write(move |db| {
                db.update_bot(
                    &bot_id_patch,
                    BotUpdate {
                        first_run: Some(false),
                        ..BotUpdate::default()
                    },
                    now,
                )
            })
            .await
            .is_ok()
    }

    fn maybe_emit_needs_you_attention(
        &self,
        bot: &BotRecord,
        prev_status: Option<BotItemStatus>,
        prev_ask: Option<&str>,
        item: &BotItemRecord,
        now: u64,
    ) {
        if should_emit_needs_you_attention(prev_status, prev_ask, item) {
            self.chat_runtime
                .emit_attention(build_needs_you_attention_event(bot, item, now));
        }
    }

    async fn append_memory_history(
        &self,
        bot_id: &BotId,
        author_type: BotActorType,
        author_chat_id: Option<ChatId>,
        summary: &str,
        before_text: &str,
        after_text: &str,
    ) -> BotResult<BotMemoryHistoryEntry> {
        let bot_id_write = bot_id.clone();
        let summary = summary.to_string();
        let before_text = before_text.to_string();
        let after_text = after_text.to_string();
        let now = now_ms();

        Ok(self
            .db
            .write(move |db| {
                db.append_bot_memory_history(
                    &bot_id_write,
                    author_type,
                    author_chat_id.as_ref(),
                    &summary,
                    &before_text,
                    &after_text,
                    now,
                    DEFAULT_BOT_MEMORY_HISTORY_RETENTION,
                )
            })
            .await?)
    }

    fn build_catalog_snapshot(
        &self,
        bots: Vec<BotRecord>,
        needs_you_counts: HashMap<BotId, u32>,
        non_terminal_runs: Vec<BotAutomationRunRecord>,
    ) -> BotCatalogSnapshot {
        let mut active_run_counts: HashMap<BotId, u32> = HashMap::new();

        for run in non_terminal_runs {
            let entry = active_run_counts.entry(run.bot_id).or_insert(0);
            *entry = entry.saturating_add(1);
        }

        BotCatalogSnapshot {
            bots: bots
                .into_iter()
                .map(|bot| {
                    let specialty_preview = self.specialty_cache.get(&bot.id).cloned().flatten();
                    let needs_you_count = needs_you_counts.get(&bot.id).copied().unwrap_or(0);
                    let active_run_count = active_run_counts.get(&bot.id).copied().unwrap_or(0);

                    BotSummary {
                        bot,
                        specialty_preview,
                        needs_you_count,
                        active_run_count,
                    }
                })
                .collect(),
        }
    }

    async fn refresh_all_snapshots(&mut self) -> BotResult<()> {
        self.refresh_snapshots(true, true).await
    }

    async fn refresh_snapshots(
        &mut self,
        include_items: bool,
        include_automations: bool,
    ) -> BotResult<()> {
        let (bots, needs_you_counts, non_terminal_runs, items, automations_data) = self
            .db
            .read(move |db| {
                let bots = db.list_bots()?;
                let needs_you_counts = db.count_bot_needs_you_items()?;
                let non_terminal_runs = db.list_non_terminal_bot_automation_runs()?;

                let items = if include_items {
                    Some(db.list_bot_items(None, None, None)?)
                } else {
                    None
                };

                let automations_data = if include_automations {
                    Some((
                        db.list_bot_automations(None)?,
                        db.list_recent_bot_automation_runs(None, 200)?,
                    ))
                } else {
                    None
                };

                Ok((
                    bots,
                    needs_you_counts,
                    non_terminal_runs,
                    items,
                    automations_data,
                ))
            })
            .await?;

        let catalog = self.build_catalog_snapshot(bots, needs_you_counts, non_terminal_runs);
        publish_if_changed(&self.catalog_tx, catalog);

        if let Some(items) = items {
            publish_if_changed(&self.items_tx, BotItemsSnapshot { items });
        }

        if let Some((automations, recent_runs)) = automations_data {
            publish_if_changed(
                &self.automations_tx,
                BotAutomationsSnapshot {
                    automations,
                    recent_runs,
                },
            );
        }

        Ok(())
    }
}

struct AnsweredItemContext {
    item: BotItemRecord,
    bot: BotRecord,
    wake_chat_id: Option<ChatId>,
    wake_prompt: String,
    trimmed_answer: String,
}

async fn apply_bot_chat_overrides(
    harnesses: &HarnessRegistry,
    active: &ActiveChat,
    provider: &ProviderConfig,
    chat: &ChatRecord,
    bot: Option<&BotRecord>,
) {
    let harness = harnesses.get(provider.ty());

    let mode_target = chat
        .last_mode_id
        .as_deref()
        .or_else(|| bot.and_then(|record| record.permission_mode.as_deref()))
        .and_then(|raw| match harness {
            Some(entry) => entry.config_ops().normalize_mode_id(raw),
            None => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
        });

    if let Some(target_mode) = mode_target
        && !active.phase().is_working()
    {
        let live_options = active.config_options();
        let already_matches = live_options
            .iter()
            .find(|opt| opt.is_mode())
            .is_some_and(|opt| opt.current_value == target_mode);

        if !already_matches && let Err(error) = active.set_mode(target_mode.clone()).await {
            warn!(
                chat_id = chat.chat_id.as_str(),
                mode_id = target_mode.as_str(),
                %error,
                "failed to apply bot permission mode override"
            );
        }
    }

    let thought_target = chat
        .last_thought_level
        .as_deref()
        .or_else(|| bot.and_then(|record| record.thought_level_override.as_deref()))
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let model_target = chat
        .last_model_id
        .as_deref()
        .or_else(|| bot.and_then(|record| record.model_override.as_deref()))
        .map(str::trim)
        .filter(|val| !val.is_empty());

    if let Some(raw_model) = model_target {
        let live_options = active.config_options();
        let model_opt = live_options.iter().find(|opt| opt.is_model());

        let resolved_model = model_opt
            .and_then(|opt| {
                harness.and_then(|entry| {
                    entry
                        .config_ops()
                        .match_saved_model_slug(raw_model, &opt.options)
                })
            })
            .unwrap_or(raw_model);

        let model_id = model_opt.map_or_else(|| "model".to_string(), |opt| opt.id.clone());
        let already_matches = model_opt.is_some_and(|opt| opt.current_value == resolved_model);

        if !already_matches
            && let Err(error) = active
                .set_config_option_with_options(
                    model_id,
                    resolved_model.to_string(),
                    false,
                    thought_target.is_none(),
                )
                .await
        {
            warn!(
                chat_id = chat.chat_id.as_str(),
                model = resolved_model,
                %error,
                "failed to apply bot model override"
            );
        }
    }

    if let Some(target_thought) = thought_target {
        let live_options = active.config_options();
        let thought_opt = live_options.iter().find(|opt| opt.is_thought_level());
        let thought_id =
            thought_opt.map_or_else(|| "thought_level".to_string(), |opt| opt.id.clone());
        let force_sync =
            harness.is_some_and(|entry| entry.capabilities().requires_startup_thought_level_sync);
        let already_matches =
            !force_sync && thought_opt.is_some_and(|opt| opt.current_value == target_thought);

        if !already_matches
            && let Err(error) = active
                .set_config_option_with_options(thought_id, target_thought.clone(), false, false)
                .await
        {
            warn!(
                chat_id = chat.chat_id.as_str(),
                thought_level = target_thought.as_str(),
                %error,
                "failed to apply bot thought level override"
            );
        }
    }
}

async fn run_blocking_io<T: Send + 'static>(
    label: &'static str,
    op: impl FnOnce() -> BotResult<T> + Send + 'static,
) -> BotResult<T> {
    spawn_blocking(op)
        .await
        .map_err(|err| BotError::Internal(format!("{label} task failed: {err}")))?
}

async fn write_text_blocking(path: PathBuf, text: String, label: &'static str) -> BotResult<()> {
    run_blocking_io(label, move || atomic_write_text(&path, &text)).await
}

pub(crate) async fn require_bot(db: &Database, bot_id: &BotId) -> BotResult<BotRecord> {
    let id = bot_id.clone();
    db.read(move |db| db.get_bot(&id))
        .await?
        .ok_or_else(|| BotError::NotFound(format!("Bot `{}` not found", bot_id.as_str())))
}

pub(crate) async fn require_automation(
    db: &Database,
    automation_id: &BotAutomationId,
) -> BotResult<BotAutomationRecord> {
    let id = automation_id.clone();

    db.read(move |db| db.get_bot_automation(&id))
        .await?
        .ok_or_else(|| {
            BotError::NotFound(format!(
                "Bot automation `{}` not found",
                automation_id.as_str()
            ))
        })
}

async fn resolve_item(db: &Database, item_ref: &BotItemRef) -> BotResult<BotItemRecord> {
    match item_ref {
        BotItemRef::Id(item_id) => {
            let id = item_id.clone();
            db.read(move |db| db.get_bot_item(&id))
                .await?
                .ok_or_else(|| {
                    BotError::NotFound(format!("Bot item `{}` not found", item_id.as_str()))
                })
        }
        BotItemRef::Number { bot_id, number } => {
            let bot_id_read = bot_id.clone();
            let num = *number;

            db.read(move |db| db.get_bot_item_by_number(&bot_id_read, num))
                .await?
                .ok_or_else(|| {
                    BotError::NotFound(format!(
                        "Bot item #{number} not found for bot `{}`",
                        bot_id.as_str()
                    ))
                })
        }
    }
}

fn require_non_empty(raw: &str, message: &str) -> BotResult<String> {
    let trimmed = raw.trim().to_string();

    if trimmed.is_empty() {
        return Err(BotError::InvalidInput(message.to_string()));
    }

    Ok(trimmed)
}

fn publish_if_changed<T: PartialEq>(tx: &watch::Sender<Arc<T>>, next: T) {
    if **tx.borrow() != next {
        tx.send_replace(Arc::new(next));
    }
}

pub(crate) fn trim_non_empty(raw: Option<String>) -> Option<String> {
    raw.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn sanitize_precheck(
    raw: Option<BotAutomationPrecheck>,
) -> BotResult<Option<BotAutomationPrecheck>> {
    let Some(mut precheck) = raw else {
        return Ok(None);
    };

    precheck.command = require_non_empty(&precheck.command, "Precheck command cannot be empty")?;
    precheck.timeout_secs = precheck
        .timeout_secs
        .clamp(MIN_PRECHECK_TIMEOUT_SECS, MAX_PRECHECK_TIMEOUT_SECS);
    precheck.cwd = trim_non_empty(precheck.cwd);

    Ok(Some(precheck))
}

fn is_valid_pipeline_target_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn sanitize_pipeline(
    raw: Option<BotAutomationPipeline>,
) -> BotResult<Option<BotAutomationPipeline>> {
    let Some(mut pipeline) = raw else {
        return Ok(None);
    };

    if pipeline.targets.is_empty() {
        return Err(BotError::InvalidInput(
            "Pipeline must define at least one harness target".to_string(),
        ));
    }

    if pipeline.targets.len() > MAX_BOT_PIPELINE_TARGETS {
        return Err(BotError::InvalidInput(format!(
            "Pipeline supports at most {MAX_BOT_PIPELINE_TARGETS} harness targets"
        )));
    }

    pipeline.cwd = trim_non_empty(pipeline.cwd);
    pipeline.max_concurrent_items = pipeline
        .max_concurrent_items
        .clamp(1, MAX_BOT_PIPELINE_CONCURRENT_ITEMS);
    pipeline.task_timeout_secs = pipeline.task_timeout_secs.clamp(
        MIN_BOT_PIPELINE_TASK_TIMEOUT_SECS,
        MAX_BOT_PIPELINE_TASK_TIMEOUT_SECS,
    );
    pipeline.summary.prompt_template = pipeline.summary.prompt_template.trim().to_string();

    let mut seen_ids = HashSet::new();

    for target in &mut pipeline.targets {
        target.id = target.id.trim().to_string();

        if !is_valid_pipeline_target_id(&target.id) {
            return Err(BotError::InvalidInput(format!(
                "Invalid pipeline target id `{}`; use 1..=48 ASCII letters, digits, `-`, or `_`",
                target.id
            )));
        }

        if !seen_ids.insert(target.id.to_ascii_lowercase()) {
            return Err(BotError::InvalidInput(format!(
                "Duplicate pipeline target id `{}`",
                target.id
            )));
        }

        target.name = require_non_empty(&target.name, "Pipeline target name cannot be empty")?;
        target.prompt_template = require_non_empty(
            &target.prompt_template,
            "Pipeline target prompt template cannot be empty",
        )?;

        if target.provider_id.as_str().trim().is_empty() {
            return Err(BotError::InvalidInput(
                "Pipeline target provider_id cannot be empty".to_string(),
            ));
        }

        target.model_override = trim_non_empty(target.model_override.take());
        target.thought_level_override = trim_non_empty(target.thought_level_override.take());
        target.permission_mode = trim_non_empty(target.permission_mode.take());
        target.report_path_template = trim_non_empty(target.report_path_template.take());
    }

    Ok(Some(pipeline))
}

fn map_storage_error(err: StorageError) -> BotError {
    match err {
        StorageError::NotFound(msg) => BotError::NotFound(msg),
        StorageError::Conflict(msg) => BotError::Conflict(msg),
        StorageError::InvalidInput(msg) => BotError::InvalidInput(msg),
        other => BotError::Storage(other),
    }
}
