//! Single-owner Tokio actor (`BotRuntimeService`) managing Bot lifecycle, Home directory sync,
//! `MEMORY.md` turn-end reconciliation, and lock-free `tokio::sync::watch` snapshots.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use nmd_base::FieldPatch;
use nmd_base::id::{BotAutomationId, BotId, BotItemId, ChatId, ProviderId, WorkspaceId};
use nmd_base::time::now_ms;
use nmd_chat::ChatRuntime;
use nmd_chat::host_events::HostEvent;
use nmd_protocol::bot::{
    BotActorType, BotAutomationPatch, BotAutomationPrecheck, BotAutomationRecord,
    BotAutomationRunRecord, BotAutomationSchedule, BotAutomationTargetMode, BotAutomationsSnapshot,
    BotCatalogSnapshot, BotItemCreateInput, BotItemRecord, BotItemStatus, BotItemUpdateInput,
    BotItemsSnapshot, BotMemoryHistoryEntry, BotRecord, BotRecordPatch, BotSummary,
    DEFAULT_BOT_MISSED_RUN_GRACE_MS,
};
use nmd_protocol::chat::TurnOutcome;
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::records::WorkspaceConfig;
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
    pub timezone: FieldPatch<String>,
    pub target_mode: Option<BotAutomationTargetMode>,
    pub precheck: FieldPatch<BotAutomationPrecheck>,
    pub enabled: Option<bool>,
    pub missed_run_grace_ms: Option<u64>,
}

enum BotCommand {
    CreateBot {
        input: CreateBotInput,
        reply: oneshot::Sender<BotResult<BotSummary>>,
    },
    UpdateBot {
        bot_id: BotId,
        patch: BotRecordPatch,
        reply: oneshot::Sender<BotResult<BotSummary>>,
    },
    DeleteBot {
        bot_id: BotId,
        remove_home_dir: bool,
        reply: oneshot::Sender<BotResult<Vec<ChatId>>>,
    },
    ReadHomeFiles {
        bot_id: BotId,
        reply: oneshot::Sender<BotResult<BotHomeFiles>>,
    },
    SaveSoul {
        bot_id: BotId,
        content: String,
        reply: oneshot::Sender<BotResult<()>>,
    },
    SaveOwnerMemory {
        bot_id: BotId,
        content: String,
        reply: oneshot::Sender<BotResult<Option<BotMemoryHistoryEntry>>>,
    },
    ForgetMemory {
        bot_id: BotId,
        query: String,
        author_chat_id: Option<ChatId>,
        reply: oneshot::Sender<BotResult<MemoryForgetResult>>,
    },
    UndoMemoryHistory {
        bot_id: BotId,
        history_id: i64,
        reply: oneshot::Sender<BotResult<BotMemoryHistoryEntry>>,
    },
    ListMemoryHistory {
        bot_id: BotId,
        limit: usize,
        reply: oneshot::Sender<BotResult<Vec<BotMemoryHistoryEntry>>>,
    },
    CreateItem {
        request: CreateBotItemRequest,
        reply: oneshot::Sender<BotResult<BotItemRecord>>,
    },
    UpdateItem {
        request: UpdateBotItemRequest,
        reply: oneshot::Sender<BotResult<BotItemRecord>>,
    },
    ListItems {
        bot_id: Option<BotId>,
        status: Option<BotItemStatus>,
        limit: Option<usize>,
        reply: oneshot::Sender<BotResult<Vec<BotItemRecord>>>,
    },
    GetItemDetail {
        item_ref: BotItemRef,
        reply: oneshot::Sender<BotResult<BotItemDetail>>,
    },
    AnswerItem {
        item_ref: BotItemRef,
        answer_text: String,
        expected_version: Option<u64>,
        reply: oneshot::Sender<BotResult<AnswerBotItemResult>>,
    },
    CreateAutomation {
        request: CreateBotAutomationRequest,
        reply: oneshot::Sender<BotResult<BotAutomationRecord>>,
    },
    UpdateAutomation {
        request: UpdateBotAutomationRequest,
        reply: oneshot::Sender<BotResult<BotAutomationRecord>>,
    },
    DeleteAutomation {
        automation_id: BotAutomationId,
        reply: oneshot::Sender<BotResult<bool>>,
    },
    ListAutomations {
        bot_id: Option<BotId>,
        include_disabled: bool,
        reply: oneshot::Sender<BotResult<Vec<BotAutomationRecord>>>,
    },
    ListAutomationRuns {
        automation_id: BotAutomationId,
        limit: usize,
        reply: oneshot::Sender<BotResult<Vec<BotAutomationRunRecord>>>,
    },
    RefreshSnapshots {
        reply: oneshot::Sender<BotResult<()>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Cloneable async handle to the single-owner Bot runtime actor.
#[derive(Clone)]
pub struct BotRuntimeService {
    cmd_tx: mpsc::UnboundedSender<BotCommand>,
    catalog_rx: watch::Receiver<Arc<BotCatalogSnapshot>>,
    items_rx: watch::Receiver<Arc<BotItemsSnapshot>>,
    automations_rx: watch::Receiver<Arc<BotAutomationsSnapshot>>,
    bots_root: PathBuf,
    turn_context: Arc<BotTurnContext>,
    _actor_guard: Arc<ActorTaskSlot>,
}

struct ActorTaskSlot {
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl BotRuntimeService {
    /// Starts the Bot actor, hydrates initial snapshots and `MEMORY.md` baselines, and registers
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

        actor.hydrate_on_start().await?;

        let handle = tokio::spawn(actor.run(cmd_rx, host_events_rx));

        let service = Self {
            cmd_tx,
            catalog_rx,
            items_rx,
            automations_rx,
            bots_root: config.bots_root,
            turn_context: Arc::clone(&turn_context),
            _actor_guard: Arc::new(ActorTaskSlot {
                handle: Mutex::new(Some(handle)),
            }),
        };

        let mcp_provider = Arc::new(BotMcpToolProvider::new(service.clone()));

        config
            .chat_runtime
            .register_builtin_tool_provider(mcp_provider);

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

    /// Lock-free snapshot of all configured Bots and their derived badges.
    pub fn catalog_snapshot(&self) -> Arc<BotCatalogSnapshot> {
        Arc::clone(&*self.catalog_rx.borrow())
    }

    pub fn subscribe_catalog(&self) -> watch::Receiver<Arc<BotCatalogSnapshot>> {
        self.catalog_rx.clone()
    }

    /// Lock-free snapshot of all Bot items.
    pub fn items_snapshot(&self) -> Arc<BotItemsSnapshot> {
        Arc::clone(&*self.items_rx.borrow())
    }

    pub fn subscribe_items(&self) -> watch::Receiver<Arc<BotItemsSnapshot>> {
        self.items_rx.clone()
    }

    /// Lock-free snapshot of all Bot automations and recent runs.
    pub fn automations_snapshot(&self) -> Arc<BotAutomationsSnapshot> {
        Arc::clone(&*self.automations_rx.borrow())
    }

    pub fn subscribe_automations(&self) -> watch::Receiver<Arc<BotAutomationsSnapshot>> {
        self.automations_rx.clone()
    }

    pub async fn create_bot(&self, input: CreateBotInput) -> BotResult<BotSummary> {
        self.request(|reply| BotCommand::CreateBot { input, reply })
            .await
    }

    pub async fn update_bot(&self, bot_id: BotId, patch: BotRecordPatch) -> BotResult<BotSummary> {
        self.request(|reply| BotCommand::UpdateBot {
            bot_id,
            patch,
            reply,
        })
        .await
    }

    pub async fn delete_bot(&self, bot_id: BotId, remove_home_dir: bool) -> BotResult<Vec<ChatId>> {
        self.request(|reply| BotCommand::DeleteBot {
            bot_id,
            remove_home_dir,
            reply,
        })
        .await
    }

    pub async fn read_home_files(&self, bot_id: BotId) -> BotResult<BotHomeFiles> {
        self.request(|reply| BotCommand::ReadHomeFiles { bot_id, reply })
            .await
    }

    pub async fn save_soul(&self, bot_id: BotId, content: String) -> BotResult<()> {
        self.request(|reply| BotCommand::SaveSoul {
            bot_id,
            content,
            reply,
        })
        .await
    }

    pub async fn save_owner_memory(
        &self,
        bot_id: BotId,
        content: String,
    ) -> BotResult<Option<BotMemoryHistoryEntry>> {
        self.request(|reply| BotCommand::SaveOwnerMemory {
            bot_id,
            content,
            reply,
        })
        .await
    }

    pub async fn forget_memory(
        &self,
        bot_id: BotId,
        query: String,
        author_chat_id: Option<ChatId>,
    ) -> BotResult<MemoryForgetResult> {
        self.request(|reply| BotCommand::ForgetMemory {
            bot_id,
            query,
            author_chat_id,
            reply,
        })
        .await
    }

    pub async fn undo_memory_history(
        &self,
        bot_id: BotId,
        history_id: i64,
    ) -> BotResult<BotMemoryHistoryEntry> {
        self.request(|reply| BotCommand::UndoMemoryHistory {
            bot_id,
            history_id,
            reply,
        })
        .await
    }

    pub async fn list_memory_history(
        &self,
        bot_id: BotId,
        limit: usize,
    ) -> BotResult<Vec<BotMemoryHistoryEntry>> {
        self.request(|reply| BotCommand::ListMemoryHistory {
            bot_id,
            limit,
            reply,
        })
        .await
    }

    pub async fn create_item(&self, request: CreateBotItemRequest) -> BotResult<BotItemRecord> {
        self.request(|reply| BotCommand::CreateItem { request, reply })
            .await
    }

    pub async fn update_item(&self, request: UpdateBotItemRequest) -> BotResult<BotItemRecord> {
        self.request(|reply| BotCommand::UpdateItem { request, reply })
            .await
    }

    pub async fn list_items(
        &self,
        bot_id: Option<BotId>,
        status: Option<BotItemStatus>,
        limit: Option<usize>,
    ) -> BotResult<Vec<BotItemRecord>> {
        self.request(|reply| BotCommand::ListItems {
            bot_id,
            status,
            limit,
            reply,
        })
        .await
    }

    pub async fn get_item_detail(&self, item_ref: BotItemRef) -> BotResult<BotItemDetail> {
        self.request(|reply| BotCommand::GetItemDetail { item_ref, reply })
            .await
    }

    pub async fn answer_item(
        &self,
        item_ref: BotItemRef,
        answer_text: String,
        expected_version: Option<u64>,
    ) -> BotResult<AnswerBotItemResult> {
        self.request(|reply| BotCommand::AnswerItem {
            item_ref,
            answer_text,
            expected_version,
            reply,
        })
        .await
    }

    pub async fn create_automation(
        &self,
        request: CreateBotAutomationRequest,
    ) -> BotResult<BotAutomationRecord> {
        self.request(|reply| BotCommand::CreateAutomation { request, reply })
            .await
    }

    pub async fn update_automation(
        &self,
        request: UpdateBotAutomationRequest,
    ) -> BotResult<BotAutomationRecord> {
        self.request(|reply| BotCommand::UpdateAutomation { request, reply })
            .await
    }

    pub async fn delete_automation(&self, automation_id: BotAutomationId) -> BotResult<bool> {
        self.request(|reply| BotCommand::DeleteAutomation {
            automation_id,
            reply,
        })
        .await
    }

    pub async fn list_automations(
        &self,
        bot_id: Option<BotId>,
        include_disabled: bool,
    ) -> BotResult<Vec<BotAutomationRecord>> {
        self.request(|reply| BotCommand::ListAutomations {
            bot_id,
            include_disabled,
            reply,
        })
        .await
    }

    pub async fn list_automation_runs(
        &self,
        automation_id: BotAutomationId,
        limit: usize,
    ) -> BotResult<Vec<BotAutomationRunRecord>> {
        self.request(|reply| BotCommand::ListAutomationRuns {
            automation_id,
            limit,
            reply,
        })
        .await
    }

    pub async fn refresh_snapshots(&self) -> BotResult<()> {
        self.request(|reply| BotCommand::RefreshSnapshots { reply })
            .await
    }

    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();

        if self.cmd_tx.send(BotCommand::Shutdown { reply }).is_ok() {
            let _ = rx.await;
        }

        let handle = self._actor_guard.handle.lock().take();

        if let Some(task) = handle {
            let _ = task.await;
        }
    }

    async fn request<T>(
        &self,
        make_cmd: impl FnOnce(oneshot::Sender<BotResult<T>>) -> BotCommand,
    ) -> BotResult<T> {
        let (reply_tx, reply_rx) = oneshot::channel();

        self.cmd_tx
            .send(make_cmd(reply_tx))
            .map_err(|_| BotError::Internal("Bot runtime actor has shut down".to_string()))?;

        reply_rx
            .await
            .map_err(|_| BotError::Internal("Bot runtime actor dropped reply".to_string()))?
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
    async fn hydrate_on_start(&mut self) -> BotResult<()> {
        let bots = self.db.read(|db| db.list_bots()).await?;

        let root = self.bots_root.clone();

        let seed_inputs: Vec<(BotId, String, String)> = bots
            .iter()
            .map(|bot| (bot.id.clone(), bot.slug.clone(), bot.name.clone()))
            .collect();

        let hydrated = spawn_blocking(move || {
            let mut results = Vec::with_capacity(seed_inputs.len());

            for (bot_id, slug, name) in seed_inputs {
                let Ok(home_dir) = resolve_bot_home_dir(&root, &slug) else {
                    continue;
                };

                let files = match initialize_bot_home(&home_dir, &name, None) {
                    Ok(files) => files,
                    Err(error) => {
                        warn!(
                            bot_id = bot_id.as_str(),
                            slug = %slug,
                            %error,
                            "failed to initialize bot home directory during startup"
                        );

                        BotHomeFiles::default()
                    }
                };

                results.push((bot_id, files));
            }

            results
        })
        .await
        .map_err(|err| BotError::Internal(format!("Bot startup hydration task failed: {err}")))?;

        for (bot_id, files) in hydrated {
            self.memory_guard.seed(bot_id.clone(), &files.memory);

            self.specialty_cache
                .insert(bot_id, extract_specialty_preview(&files.soul));
        }

        self.refresh_all_snapshots().await?;

        Ok(())
    }

    async fn run(
        mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<BotCommand>,
        mut host_events_rx: broadcast::Receiver<HostEvent>,
    ) {
        loop {
            tokio::select! {
                Some(cmd) = cmd_rx.recv() => {
                    match cmd {
                        BotCommand::CreateBot { input, reply } => {
                            let _ = reply.send(self.handle_create_bot(input).await);
                        }
                        BotCommand::UpdateBot { bot_id, patch, reply } => {
                            let _ = reply.send(self.handle_update_bot(bot_id, patch).await);
                        }
                        BotCommand::DeleteBot { bot_id, remove_home_dir, reply } => {
                            let _ = reply.send(self.handle_delete_bot(bot_id, remove_home_dir).await);
                        }
                        BotCommand::ReadHomeFiles { bot_id, reply } => {
                            let _ = reply.send(self.handle_read_home_files(bot_id).await);
                        }
                        BotCommand::SaveSoul { bot_id, content, reply } => {
                            let _ = reply.send(self.handle_save_soul(bot_id, content).await);
                        }
                        BotCommand::SaveOwnerMemory { bot_id, content, reply } => {
                            let _ = reply.send(self.handle_save_owner_memory(bot_id, content).await);
                        }
                        BotCommand::ForgetMemory { bot_id, query, author_chat_id, reply } => {
                            let _ = reply.send(
                                self.handle_forget_memory(bot_id, query, author_chat_id).await,
                            );
                        }
                        BotCommand::UndoMemoryHistory { bot_id, history_id, reply } => {
                            let _ = reply.send(
                                self.handle_undo_memory_history(bot_id, history_id).await,
                            );
                        }
                        BotCommand::ListMemoryHistory { bot_id, limit, reply } => {
                            let _ = reply.send(self.handle_list_memory_history(bot_id, limit).await);
                        }
                        BotCommand::CreateItem { request, reply } => {
                            let _ = reply.send(self.handle_create_item(request).await);
                        }
                        BotCommand::UpdateItem { request, reply } => {
                            let _ = reply.send(self.handle_update_item(request).await);
                        }
                        BotCommand::ListItems {
                            bot_id,
                            status,
                            limit,
                            reply,
                        } => {
                            let _ = reply.send(self.handle_list_items(bot_id, status, limit).await);
                        }
                        BotCommand::GetItemDetail { item_ref, reply } => {
                            let _ = reply.send(self.handle_get_item_detail(item_ref).await);
                        }
                        BotCommand::AnswerItem {
                            item_ref,
                            answer_text,
                            expected_version,
                            reply,
                        } => {
                            let _ = reply.send(
                                self.handle_answer_item(item_ref, answer_text, expected_version)
                                    .await,
                            );
                        }
                        BotCommand::CreateAutomation { request, reply } => {
                            let _ = reply.send(self.handle_create_automation(request).await);
                        }
                        BotCommand::UpdateAutomation { request, reply } => {
                            let _ = reply.send(self.handle_update_automation(request).await);
                        }
                        BotCommand::DeleteAutomation {
                            automation_id,
                            reply,
                        } => {
                            let _ = reply.send(self.handle_delete_automation(automation_id).await);
                        }
                        BotCommand::ListAutomations {
                            bot_id,
                            include_disabled,
                            reply,
                        } => {
                            let _ = reply.send(
                                self.handle_list_automations(bot_id, include_disabled).await,
                            );
                        }
                        BotCommand::ListAutomationRuns {
                            automation_id,
                            limit,
                            reply,
                        } => {
                            let _ = reply.send(
                                self.handle_list_automation_runs(automation_id, limit).await,
                            );
                        }
                        BotCommand::RefreshSnapshots { reply } => {
                            let _ = reply.send(self.refresh_all_snapshots().await);
                        }
                        BotCommand::Shutdown { reply } => {
                            let _ = reply.send(());

                            break;
                        }
                    }
                }

                event = host_events_rx.recv() => {
                    match event {
                        Ok(HostEvent::TurnSettled {
                            chat_id,
                            workspace_id,
                            outcome,
                            ..
                        }) => {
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
                    }
                }
                else => break,
            }
        }
    }

    async fn handle_create_bot(&mut self, input: CreateBotInput) -> BotResult<BotSummary> {
        let name = input.name.trim().to_string();

        if name.is_empty() {
            return Err(BotError::InvalidInput(
                "Bot name cannot be empty".to_string(),
            ));
        }

        let provider_id = input.provider_id.clone();

        let (provider_exists, existing_bots) = self
            .db
            .read(move |db| {
                let exists = db.get_provider(&provider_id)?.is_some();
                let bots = db.list_bots()?;

                Ok((exists, bots))
            })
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

        let (slug, home_dir, files) = spawn_blocking(move || -> BotResult<_> {
            fs::create_dir_all(&bots_root)?;

            let slug = allocate_unique_slug(&name_for_fs, |candidate| {
                existing_slugs.iter().any(|existing| existing == candidate)
                    || bots_root.join(candidate).exists()
            });

            let home_dir = resolve_bot_home_dir(&bots_root, &slug)?;
            let files = initialize_bot_home(&home_dir, &name_for_fs, description.as_deref())?;

            Ok((slug, home_dir, files))
        })
        .await
        .map_err(|err| BotError::Internal(format!("Bot home init task failed: {err}")))??;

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
            model_override: normalize_opt_string(input.model_override),
            thought_level_override: normalize_opt_string(input.thought_level_override),
            permission_mode: normalize_opt_string(input.permission_mode),
            avatar_emoji: normalize_opt_string(input.avatar_emoji),
            avatar_color: normalize_opt_string(input.avatar_color),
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
            .insert(bot_id.clone(), specialty_preview.clone());

        self.refresh_catalog_snapshot().await?;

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
        mut patch: BotRecordPatch,
    ) -> BotResult<BotSummary> {
        if let Some(ref name) = patch.name {
            let trimmed = name.trim().to_string();

            if trimmed.is_empty() {
                return Err(BotError::InvalidInput(
                    "Bot name cannot be empty".to_string(),
                ));
            }

            patch.name = Some(trimmed);
        }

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

            let _ = spawn_blocking(move || sync_managed_home_files(&home_dir, &next_name)).await;
        }

        self.refresh_catalog_snapshot().await?;

        let summary = self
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
            });

        Ok(summary)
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

    async fn handle_read_home_files(&self, bot_id: BotId) -> BotResult<BotHomeFiles> {
        let bot = self.require_bot(&bot_id).await?;
        let home_dir = resolve_bot_home_dir(&self.bots_root, &bot.slug)?;

        spawn_blocking(move || read_bot_home_files(&home_dir))
            .await
            .map_err(|err| BotError::Internal(format!("Read bot home task failed: {err}")))?
    }

    async fn handle_save_soul(&mut self, bot_id: BotId, content: String) -> BotResult<()> {
        let bot = self.require_bot(&bot_id).await?;
        let home_dir = resolve_bot_home_dir(&self.bots_root, &bot.slug)?;
        let soul_path = home_dir.join(SOUL_FILE_NAME);
        let content_for_write = content.clone();

        spawn_blocking(move || atomic_write_text(&soul_path, &content_for_write))
            .await
            .map_err(|err| BotError::Internal(format!("Write SOUL.md task failed: {err}")))??;

        let next_preview = extract_specialty_preview(&content);

        self.specialty_cache.insert(bot_id.clone(), next_preview);

        if bot.first_run && !is_starter_soul(&content) {
            let bot_id_patch = bot_id.clone();
            let now = now_ms();

            let _ = self
                .db
                .write(move |db| {
                    db.update_bot(
                        &bot_id_patch,
                        BotRecordPatch {
                            first_run: Some(false),
                            ..BotRecordPatch::default()
                        },
                        now,
                    )
                })
                .await;
        }

        self.refresh_catalog_snapshot().await?;

        Ok(())
    }

    async fn handle_save_owner_memory(
        &mut self,
        bot_id: BotId,
        content: String,
    ) -> BotResult<Option<BotMemoryHistoryEntry>> {
        let bot = self.require_bot(&bot_id).await?;
        let home_dir = resolve_bot_home_dir(&self.bots_root, &bot.slug)?;
        let home_for_read = home_dir.clone();

        let files = spawn_blocking(move || read_bot_home_files(&home_for_read))
            .await
            .map_err(|err| BotError::Internal(format!("Read MEMORY.md task failed: {err}")))??;

        let Some((before_text, after_text)) =
            self.memory_guard
                .apply_owner_save(&bot_id, &files.memory, &content)
        else {
            return Ok(None);
        };

        let memory_path = home_dir.join(MEMORY_FILE_NAME);
        let write_text = after_text.clone();

        spawn_blocking(move || atomic_write_text(&memory_path, &write_text))
            .await
            .map_err(|err| BotError::Internal(format!("Write MEMORY.md task failed: {err}")))??;

        let entry = self
            .append_memory_history(
                &bot_id,
                BotActorType::Owner,
                None,
                "Edited MEMORY.md",
                &before_text,
                &after_text,
            )
            .await?;

        Ok(Some(entry))
    }

    async fn handle_forget_memory(
        &mut self,
        bot_id: BotId,
        query: String,
        author_chat_id: Option<ChatId>,
    ) -> BotResult<MemoryForgetResult> {
        let bot = self.require_bot(&bot_id).await?;
        let home_dir = resolve_bot_home_dir(&self.bots_root, &bot.slug)?;
        let home_for_read = home_dir.clone();

        let files = spawn_blocking(move || read_bot_home_files(&home_for_read))
            .await
            .map_err(|err| BotError::Internal(format!("Read MEMORY.md task failed: {err}")))??;

        let outcome = self
            .memory_guard
            .apply_forget(&bot_id, &files.memory, &query)?;

        if outcome.removed_lines.is_empty() {
            return Ok(MemoryForgetResult {
                removed_lines: Vec::new(),
                history_entry: None,
            });
        }

        let memory_path = home_dir.join(MEMORY_FILE_NAME);
        let write_text = outcome.after_text.clone();

        spawn_blocking(move || atomic_write_text(&memory_path, &write_text))
            .await
            .map_err(|err| BotError::Internal(format!("Write MEMORY.md task failed: {err}")))??;

        let summary = if outcome.removed_lines.len() == 1 {
            format!("Forgot memory entry: {}", query.trim())
        } else {
            format!(
                "Forgot {} memory entries matching: {}",
                outcome.removed_lines.len(),
                query.trim()
            )
        };

        let entry = self
            .append_memory_history(
                &bot_id,
                BotActorType::Bot,
                author_chat_id,
                &summary,
                &outcome.before_text,
                &outcome.after_text,
            )
            .await?;

        Ok(MemoryForgetResult {
            removed_lines: outcome.removed_lines,
            history_entry: Some(entry),
        })
    }

    async fn handle_undo_memory_history(
        &mut self,
        bot_id: BotId,
        history_id: i64,
    ) -> BotResult<BotMemoryHistoryEntry> {
        let bot = self.require_bot(&bot_id).await?;

        let Some(target) = self
            .db
            .read(move |db| db.get_bot_memory_history_entry(history_id))
            .await?
        else {
            return Err(BotError::NotFound(format!(
                "Memory history entry `{history_id}` not found"
            )));
        };

        if target.bot_id != bot_id {
            return Err(BotError::InvalidInput(format!(
                "Memory history entry `{history_id}` does not belong to bot `{bot_id}`"
            )));
        }

        let home_dir = resolve_bot_home_dir(&self.bots_root, &bot.slug)?;
        let home_for_read = home_dir.clone();

        let files = spawn_blocking(move || read_bot_home_files(&home_for_read))
            .await
            .map_err(|err| BotError::Internal(format!("Read MEMORY.md task failed: {err}")))??;

        let (before_text, after_text) =
            match self
                .memory_guard
                .apply_owner_save(&bot_id, &files.memory, &target.before_text)
            {
                Some(pair) => pair,
                None => (files.memory.clone(), target.before_text.clone()),
            };

        let memory_path = home_dir.join(MEMORY_FILE_NAME);
        let write_text = after_text.clone();

        spawn_blocking(move || atomic_write_text(&memory_path, &write_text))
            .await
            .map_err(|err| BotError::Internal(format!("Write MEMORY.md task failed: {err}")))??;

        let summary = format!("Undo: {}", target.summary);

        self.append_memory_history(
            &bot_id,
            BotActorType::Owner,
            None,
            &summary,
            &before_text,
            &after_text,
        )
        .await
    }

    async fn handle_list_memory_history(
        &self,
        bot_id: BotId,
        limit: usize,
    ) -> BotResult<Vec<BotMemoryHistoryEntry>> {
        let _ = self.require_bot(&bot_id).await?;

        let entries = self
            .db
            .read(move |db| db.list_bot_memory_history(&bot_id, limit))
            .await?;

        Ok(entries)
    }

    async fn handle_create_item(
        &mut self,
        request: CreateBotItemRequest,
    ) -> BotResult<BotItemRecord> {
        let bot = self.require_bot(&request.bot_id).await?;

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
            wait_note: normalize_opt_string(request.wait_note),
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

        self.refresh_items_and_catalog_snapshots().await?;

        if should_emit_needs_you_attention(None, None, &created) {
            let attention = build_needs_you_attention_event(&bot, &created, now);

            self.chat_runtime.emit_attention(attention);
        }

        Ok(created)
    }

    async fn handle_update_item(
        &mut self,
        request: UpdateBotItemRequest,
    ) -> BotResult<BotItemRecord> {
        let current = self.resolve_item(&request.item_ref).await?;
        let bot = self.require_bot(&current.bot_id).await?;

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

        self.refresh_items_and_catalog_snapshots().await?;

        if should_emit_needs_you_attention(Some(prev_status), prev_ask.as_deref(), &updated) {
            let attention = build_needs_you_attention_event(&bot, &updated, now);

            self.chat_runtime.emit_attention(attention);
        }

        Ok(updated)
    }

    async fn handle_list_items(
        &self,
        bot_id: Option<BotId>,
        status: Option<BotItemStatus>,
        limit: Option<usize>,
    ) -> BotResult<Vec<BotItemRecord>> {
        if let Some(ref bot_id) = bot_id {
            let _ = self.require_bot(bot_id).await?;
        }

        let items = self
            .db
            .read(move |db| db.list_bot_items(bot_id.as_ref(), status, limit))
            .await?;

        Ok(items)
    }

    async fn handle_get_item_detail(&self, item_ref: BotItemRef) -> BotResult<BotItemDetail> {
        let item = self.resolve_item(&item_ref).await?;
        let item_id = item.id.clone();

        let events = self
            .db
            .read(move |db| db.list_bot_item_events(&item_id, None))
            .await?;

        Ok(BotItemDetail { item, events })
    }

    async fn handle_answer_item(
        &mut self,
        item_ref: BotItemRef,
        answer_text: String,
        expected_version: Option<u64>,
    ) -> BotResult<AnswerBotItemResult> {
        let trimmed = answer_text.trim().to_string();

        if trimmed.is_empty() {
            return Err(BotError::InvalidInput(
                "Answer text cannot be empty".to_string(),
            ));
        }

        let current = self.resolve_item(&item_ref).await?;
        let bot = self.require_bot(&current.bot_id).await?;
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

        self.refresh_items_and_catalog_snapshots().await?;

        let wake_chat_id = updated
            .origin_chat_id
            .clone()
            .or_else(|| bot.home_chat_id.clone());

        let wake_prompt = format_item_answer_prompt(&updated, &trimmed);

        let mut woke_live_chat = false;

        if let Some(ref chat_id) = wake_chat_id {
            if let Some(active) = self.chat_runtime.get_active_chat(chat_id)
                && active.is_live()
            {
                match active.submit_prompt(wake_prompt.clone(), Vec::new(), Vec::new()) {
                    Ok(()) => {
                        woke_live_chat = true;
                    }
                    Err(error) => {
                        warn!(
                            chat_id = chat_id.as_str(),
                            item_number = updated.number,
                            %error,
                            "failed to submit wake-up prompt to live bot chat; queueing context note"
                        );

                        self.turn_context.enqueue_chat_note(
                            chat_id,
                            format_item_answer_context_note(&updated, &trimmed),
                        );
                    }
                }
            } else {
                self.turn_context.enqueue_chat_note(
                    chat_id,
                    format_item_answer_context_note(&updated, &trimmed),
                );
            }
        }

        Ok(AnswerBotItemResult {
            item: updated,
            wake_chat_id,
            woke_live_chat,
            wake_prompt,
        })
    }

    async fn resolve_item(&self, item_ref: &BotItemRef) -> BotResult<BotItemRecord> {
        match item_ref {
            BotItemRef::Id(item_id) => {
                let id = item_id.clone();

                self.db
                    .read(move |db| db.get_bot_item(&id))
                    .await?
                    .ok_or_else(|| {
                        BotError::NotFound(format!("Bot item `{}` not found", item_id.as_str()))
                    })
            }
            BotItemRef::Number { bot_id, number } => {
                let bot_id_read = bot_id.clone();
                let num = *number;

                self.db
                    .read(move |db| db.get_bot_item_by_number(&bot_id_read, num))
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

    async fn refresh_items_and_catalog_snapshots(&mut self) -> BotResult<()> {
        let items = self
            .db
            .read(|db| db.list_bot_items(None, None, None))
            .await?;

        publish_if_changed(&self.items_tx, BotItemsSnapshot { items });

        self.refresh_catalog_snapshot().await
    }

    async fn handle_create_automation(
        &mut self,
        request: CreateBotAutomationRequest,
    ) -> BotResult<BotAutomationRecord> {
        let _ = self.require_bot(&request.bot_id).await?;

        let name = request.name.trim().to_string();

        if name.is_empty() {
            return Err(BotError::InvalidInput(
                "Automation name cannot be empty".to_string(),
            ));
        }

        let prompt = request.prompt.trim().to_string();

        if prompt.is_empty() {
            return Err(BotError::InvalidInput(
                "Automation prompt cannot be empty".to_string(),
            ));
        }

        let timezone = normalize_opt_string(request.timezone);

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

        self.refresh_automations_and_catalog_snapshots().await?;

        Ok(record)
    }

    async fn handle_update_automation(
        &mut self,
        request: UpdateBotAutomationRequest,
    ) -> BotResult<BotAutomationRecord> {
        let id_read = request.automation_id.clone();

        let Some(existing) = self
            .db
            .read(move |db| db.get_bot_automation(&id_read))
            .await?
        else {
            return Err(BotError::NotFound(format!(
                "Bot automation `{}` not found",
                request.automation_id.as_str()
            )));
        };

        let next_name = match request.name {
            Some(raw) => {
                let trimmed = raw.trim().to_string();

                if trimmed.is_empty() {
                    return Err(BotError::InvalidInput(
                        "Automation name cannot be empty".to_string(),
                    ));
                }

                Some(trimmed)
            }
            None => None,
        };

        let next_prompt = match request.prompt {
            Some(raw) => {
                let trimmed = raw.trim().to_string();

                if trimmed.is_empty() {
                    return Err(BotError::InvalidInput(
                        "Automation prompt cannot be empty".to_string(),
                    ));
                }

                Some(trimmed)
            }
            None => None,
        };

        let mut effective_tz = existing.timezone.clone();

        let tz_patch = match request.timezone {
            FieldPatch::Unchanged => FieldPatch::Unchanged,
            FieldPatch::Clear => {
                effective_tz = None;

                FieldPatch::Clear
            }
            FieldPatch::Set(raw) => match normalize_opt_string(Some(raw)) {
                Some(clean) => {
                    effective_tz = Some(clean.clone());

                    FieldPatch::Set(clean)
                }
                None => {
                    effective_tz = None;

                    FieldPatch::Clear
                }
            },
        };

        let effective_schedule = request.schedule.as_ref().unwrap_or(&existing.schedule);

        validate_schedule(effective_schedule, effective_tz.as_deref())?;

        let precheck_patch = match request.precheck {
            FieldPatch::Unchanged => FieldPatch::Unchanged,
            FieldPatch::Clear => FieldPatch::Clear,
            FieldPatch::Set(pre) => match sanitize_precheck(Some(pre))? {
                Some(clean) => FieldPatch::Set(clean),
                None => FieldPatch::Clear,
            },
        };

        let effective_enabled = request.enabled.unwrap_or(existing.enabled);

        let schedule_or_tz_changed =
            request.schedule.is_some() || !matches!(tz_patch, FieldPatch::Unchanged);

        let enabled_changed = request.enabled.is_some_and(|val| val != existing.enabled);

        let now = now_ms();

        let next_run_patch = if !effective_enabled {
            FieldPatch::Clear
        } else if schedule_or_tz_changed || enabled_changed || existing.next_run_at_ms.is_none() {
            let next_run = compute_next_run_at_ms(
                &existing.id,
                effective_schedule,
                effective_tz.as_deref(),
                now,
            )?;

            FieldPatch::from_option(next_run)
        } else {
            FieldPatch::Unchanged
        };

        let once_patch = request.schedule.as_ref().map(|sched| sched.is_once());

        let patch = BotAutomationPatch {
            name: next_name,
            prompt: next_prompt,
            schedule: request.schedule,
            timezone: tz_patch,
            target_mode: request.target_mode,
            precheck: precheck_patch,
            enabled: request.enabled,
            once: once_patch,
            missed_run_grace_ms: request.missed_run_grace_ms,
            next_run_at_ms: next_run_patch,
            last_run_at_ms: FieldPatch::Unchanged,
        };

        let id_write = request.automation_id.clone();

        let updated = self
            .db
            .write(move |db| db.update_bot_automation(&id_write, patch, now))
            .await
            .map_err(map_storage_error)?;

        self.refresh_automations_and_catalog_snapshots().await?;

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
            self.refresh_automations_and_catalog_snapshots().await?;
        }

        Ok(deleted)
    }

    async fn handle_list_automations(
        &self,
        bot_id: Option<BotId>,
        include_disabled: bool,
    ) -> BotResult<Vec<BotAutomationRecord>> {
        if let Some(ref bot_id) = bot_id {
            let _ = self.require_bot(bot_id).await?;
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

    async fn handle_list_automation_runs(
        &self,
        automation_id: BotAutomationId,
        limit: usize,
    ) -> BotResult<Vec<BotAutomationRunRecord>> {
        let runs = self
            .db
            .read(move |db| db.list_bot_automation_runs(&automation_id, limit))
            .await?;

        Ok(runs)
    }

    async fn refresh_automations_and_catalog_snapshots(&mut self) -> BotResult<()> {
        let (automations, recent_runs) = self
            .db
            .read(|db| {
                let automations = db.list_bot_automations(None)?;
                let recent_runs = db.list_recent_bot_automation_runs(None, 200)?;

                Ok((automations, recent_runs))
            })
            .await?;

        publish_if_changed(
            &self.automations_tx,
            BotAutomationsSnapshot {
                automations,
                recent_runs,
            },
        );

        self.refresh_catalog_snapshot().await
    }

    async fn handle_turn_settled(
        &mut self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        outcome: TurnOutcome,
    ) {
        let ws_id = workspace_id.clone();

        let Ok(Some(bot)) = self
            .db
            .read(move |db| db.get_bot_by_workspace_id(&ws_id))
            .await
        else {
            return;
        };

        let Ok(home_dir) = resolve_bot_home_dir(&self.bots_root, &bot.slug) else {
            return;
        };

        let home_for_read = home_dir.clone();

        let Ok(Ok(files)) = spawn_blocking(move || read_bot_home_files(&home_for_read)).await
        else {
            return;
        };

        let reconcile = self
            .memory_guard
            .reconcile_after_turn(&bot.id, &files.memory);

        if reconcile.needs_write_back {
            let memory_path = home_dir.join(MEMORY_FILE_NAME);
            let final_text = reconcile.final_text.clone();

            match spawn_blocking(move || atomic_write_text(&memory_path, &final_text)).await {
                Ok(Ok(())) => {
                    self.turn_context
                        .record_restored_memory(&bot.id, reconcile.restored_lines);
                }
                Ok(Err(error)) => {
                    warn!(
                        bot_id = bot.id.as_str(),
                        %error,
                        "failed to restore removed lines to MEMORY.md"
                    );
                }
                Err(error) => {
                    warn!(
                        bot_id = bot.id.as_str(),
                        %error,
                        "MEMORY.md restore task panicked"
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

        if bot.first_run && (outcome == TurnOutcome::Completed || !is_starter_soul(&files.soul)) {
            let bot_id_patch = bot.id.clone();
            let now = now_ms();

            if self
                .db
                .write(move |db| {
                    db.update_bot(
                        &bot_id_patch,
                        BotRecordPatch {
                            first_run: Some(false),
                            ..BotRecordPatch::default()
                        },
                        now,
                    )
                })
                .await
                .is_ok()
            {
                catalog_dirty = true;
            }
        }

        if catalog_dirty {
            let _ = self.refresh_catalog_snapshot().await;
        }
    }

    async fn require_bot(&self, bot_id: &BotId) -> BotResult<BotRecord> {
        let id = bot_id.clone();

        self.db
            .read(move |db| db.get_bot(&id))
            .await?
            .ok_or_else(|| BotError::NotFound(format!("Bot `{}` not found", bot_id.as_str())))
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

        let entry = self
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
            .await?;

        Ok(entry)
    }

    async fn refresh_all_snapshots(&mut self) -> BotResult<()> {
        let (bots, needs_you_counts, items, automations, recent_runs, non_terminal_runs) = self
            .db
            .read(|db| {
                let bots = db.list_bots()?;
                let needs_you_counts = db.count_bot_needs_you_items()?;
                let items = db.list_bot_items(None, None, None)?;
                let automations = db.list_bot_automations(None)?;
                let recent_runs = db.list_recent_bot_automation_runs(None, 200)?;
                let non_terminal_runs = db.list_non_terminal_bot_automation_runs()?;

                Ok((
                    bots,
                    needs_you_counts,
                    items,
                    automations,
                    recent_runs,
                    non_terminal_runs,
                ))
            })
            .await?;

        let mut active_run_counts: HashMap<BotId, u32> = HashMap::new();

        for run in non_terminal_runs {
            let entry = active_run_counts.entry(run.bot_id).or_insert(0);

            *entry = entry.saturating_add(1);
        }

        let catalog = BotCatalogSnapshot {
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
        };

        publish_if_changed(&self.catalog_tx, catalog);

        publish_if_changed(&self.items_tx, BotItemsSnapshot { items });

        publish_if_changed(
            &self.automations_tx,
            BotAutomationsSnapshot {
                automations,
                recent_runs,
            },
        );

        Ok(())
    }

    async fn refresh_catalog_snapshot(&mut self) -> BotResult<()> {
        let (bots, needs_you_counts, non_terminal_runs) = self
            .db
            .read(|db| {
                let bots = db.list_bots()?;
                let needs_you_counts = db.count_bot_needs_you_items()?;
                let non_terminal_runs = db.list_non_terminal_bot_automation_runs()?;

                Ok((bots, needs_you_counts, non_terminal_runs))
            })
            .await?;

        let mut active_run_counts: HashMap<BotId, u32> = HashMap::new();

        for run in non_terminal_runs {
            let entry = active_run_counts.entry(run.bot_id).or_insert(0);

            *entry = entry.saturating_add(1);
        }

        let catalog = BotCatalogSnapshot {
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
        };

        publish_if_changed(&self.catalog_tx, catalog);

        Ok(())
    }
}

fn publish_if_changed<T: PartialEq>(tx: &watch::Sender<Arc<T>>, next: T) {
    if **tx.borrow() != next {
        tx.send_replace(Arc::new(next));
    }
}

fn normalize_opt_string(raw: Option<String>) -> Option<String> {
    raw.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn sanitize_precheck(
    raw: Option<BotAutomationPrecheck>,
) -> BotResult<Option<BotAutomationPrecheck>> {
    let Some(mut precheck) = raw else {
        return Ok(None);
    };

    precheck.command = precheck.command.trim().to_string();

    if precheck.command.is_empty() {
        return Err(BotError::InvalidInput(
            "Precheck command cannot be empty".to_string(),
        ));
    }

    precheck.timeout_secs = precheck
        .timeout_secs
        .clamp(MIN_PRECHECK_TIMEOUT_SECS, MAX_PRECHECK_TIMEOUT_SECS);

    Ok(Some(precheck))
}

fn map_storage_error(err: StorageError) -> BotError {
    match err {
        StorageError::NotFound(msg) => BotError::NotFound(msg),
        StorageError::Conflict(msg) => BotError::Conflict(msg),
        StorageError::InvalidInput(msg) => BotError::InvalidInput(msg),
        other => BotError::Storage(other),
    }
}
