//! Single-lock live chat session coordinator (`ChatCore` + `ActiveChat`) managing turn lifecycle,
//! reactive settle, view publishing, subagent/background task tracking, and storage checkpointing.

pub use nmd_protocol::chat::{RewindChatOutcome, RewoundPromptDraft};

pub use self::background_tasks::dismiss_superseded_artifact_reviews;

mod background_tasks;
mod checkpoint;
mod config;
mod events;
mod external_sync;
mod inline_images;
mod interactions;
mod queue;
mod rewind;
mod subagents;

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use gpui_tokio::spawn_blocking;
use nmd_base::FieldPatch;
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{
    BackgroundTaskId, ChatId, ExternalChatId, ProviderId, SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_chat_core::{
    is_async_question_message_answered, parse_async_question_reply_message,
    record_answered_async_question_id, record_answered_async_question_replies,
};
use nmd_protocol::bot::BotSessionMeta;
use nmd_protocol::chat::{
    ArtifactItem, ArtifactStatus, ArtifactType, BackgroundTask, BackgroundTaskStatus, BlobRef,
    ChatConfigOption, ChatPatch, ChatPhase, ChatSnapshot, ConversationOutline, FileReference,
    NoticeItem, NoticeLevel, NoticeType, PermissionPrompt, PlanStep, QuestionPrompt,
    QueuePauseReason, QueuedPromptItem, SlashCommand, SubagentStatus, TranscriptItem,
    TurnCheckpointRecord, TurnOutcome, TurnStatusItem, UrlPrompt, UserMessageItem, ViewSlotPatch,
    ViewSlots, derive_last_model_activity_at_ms, settle_turn_plan_steps,
};
use nmd_protocol::provider::ProviderType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::records::{ChatRecord, ChatRecordPatch, StoredSubagentRecord};
use parking_lot::{Mutex, RwLock};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use uuid::Uuid;

use self::background_tasks::{
    max_user_message_turn, settle_pending_artifact_reviews, upsert_background_task,
};
use self::config::{
    apply_client_full_access_overlay, config_options_have_native_full_access,
    extract_selected_model_and_thought,
};
use self::external_sync::ExternalSyncState;
use self::inline_images::{is_duplicate_error_text, load_prompt_images};
use self::interactions::{PendingPermission, PendingQuestion, PendingUrl};
use crate::agent_client::{
    BoxFuture, ClientCapabilities, ClientEvent, ClientSessionPolicy, OwnedProcessTree,
    PermissionDecision, PromptOutcome, PromptStopReason, PromptSubmission, SharedAgentClient,
    SteerOutcome, UrlDecision, is_nameable_prompt_text, normalize_chat_title,
};
use crate::drivers::driver_for_kind;
use crate::error::ChatError;
use crate::mcp_approvals::McpApprovalStore;
use crate::metrics_tracker::{MetricsUpdate, SessionMetricsTracker, parse_cached_turn_metrics};
use crate::prompt_queue::PromptQueue;
use crate::quota::ProviderQuotaService;
use crate::subagent_coordinator::SubagentCoordinator;
use crate::thought_level_memory::{ModelThoughtLevelMemory, SessionThoughtLevelTracker};
use crate::time::now_ms;
use crate::transcript_reducer::TranscriptReducer;
use crate::view_publisher::ViewPublisherConfig;

const REACTIVE_AFTER_TASK_SETTLE_MS: u64 = 3_500;
const REACTIVE_STREAM_IDLE_SETTLE_MS: u64 = 1_500;
const BACKGROUND_WORK_POLL_INTERVAL_MS: u64 = 1_500;

#[derive(Default)]
struct BackgroundTaskSlot {
    task: Option<BackgroundTask>,
    start_index: Option<usize>,
    settled_index: Option<usize>,
}

pub(super) struct AsyncQuestionSource<'a> {
    pub(super) message_id: String,
    pub(super) pending_request_id: Option<&'a str>,
}

struct ChatCore {
    provider_id: ProviderId,
    provider_kind: ProviderType,
    external_chat_id: ExternalChatId,
    client: Option<SharedAgentClient>,
    capabilities: ClientCapabilities,
    publisher: TranscriptReducer,
    subagents: SubagentCoordinator,
    queue: PromptQueue,
    pending_steer: Option<QueuedPromptItem>,
    active_turn_started_at_ms: Option<u64>,
    turn_plan_updated: bool,
    turn_in_flight: bool,
    waiting_for_background_work: bool,
    reactive_activity_epoch: u64,
    background_tasks: HashMap<BackgroundTaskId, BackgroundTaskSlot>,
    artifact_indices: HashMap<String, usize>,
    pending_permissions: Vec<PendingPermission>,
    pending_questions: Vec<PendingQuestion>,
    answered_async_questions: HashSet<String>,
    pending_urls: Vec<PendingUrl>,
    pending_handoff_text: Option<String>,
    handoff_in_flight: Option<String>,
    turn_checkpoints: BTreeMap<u32, TurnCheckpointRecord>,
    metrics_tracker: SessionMetricsTracker,
    thought_level_tracker: SessionThoughtLevelTracker,
    session_allowed_mcp_servers: HashSet<String>,
    mcp_approvals: Option<Arc<Mutex<McpApprovalStore>>>,
    quota_service: Option<ProviderQuotaService>,
    auto_allow_mcp_in_auto_mode: bool,
    last_mode_id: Option<String>,
    driver_has_native_full_access: bool,
    full_access_active: bool,
    auto_title: String,
    custom_title: Option<String>,
    flush_scheduled: bool,
    tearing_down: bool,
    closed: bool,
}

impl ChatCore {
    pub(super) fn session_policy(&self) -> ClientSessionPolicy {
        self.capabilities
            .session_policy
            .unwrap_or_else(|| driver_for_kind(self.provider_kind).default_session_policy())
    }

    fn take_turn_plan_snapshot(&mut self, outcome: TurnOutcome) -> Option<Vec<PlanStep>> {
        let should_attach = self.turn_plan_updated && !self.publisher.slots().plan.is_empty();

        self.turn_plan_updated = false;

        if !should_attach {
            return None;
        }

        let settled = settle_turn_plan_steps(&self.publisher.slots().plan, outcome);

        if let Cow::Owned(steps) = settled {
            self.publisher
                .replace_slot(ViewSlotPatch::Plan(steps.clone()));

            Some(steps)
        } else {
            Some(self.publisher.slots().plan.clone())
        }
    }

    fn is_in_auto_mode(&self) -> bool {
        if let Some(mode_opt) = self
            .publisher
            .slots()
            .config_options
            .iter()
            .find(|opt| opt.id == "mode" || opt.category.as_deref() == Some("mode"))
        {
            return mode_opt.current_value.trim().eq_ignore_ascii_case("auto");
        }

        self.last_mode_id
            .as_deref()
            .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("auto"))
    }

    fn should_auto_allow_all_mcp(&self) -> bool {
        self.session_policy().auto_allows_mcp_in_auto_mode
            && self.auto_allow_mcp_in_auto_mode
            && self.is_in_auto_mode()
    }
}

impl ChatCore {
    fn record_answered_async_question_ids(&mut self, ids: &[String]) {
        for id in ids {
            record_answered_async_question_id(&mut self.answered_async_questions, id);
        }
    }

    fn is_async_question_message_answered(&self, message_id: &str, question_count: usize) -> bool {
        is_async_question_message_answered(
            &self.answered_async_questions,
            message_id,
            question_count,
        )
    }

    pub(super) fn rebuild_answered_async_questions(&mut self) {
        let mut answered = collect_answered_async_questions(self.publisher.items());

        answered.extend(self.queue.async_question_message_ids().map(str::to_owned));

        if let Some(id) = self
            .pending_steer
            .as_ref()
            .and_then(|item| item.async_question_message_id.as_deref())
        {
            answered.insert(id.to_owned());
        }

        self.answered_async_questions = answered;
    }

    pub(super) fn release_async_question_reservation(&mut self, message_id: &str) {
        let still_queued = self.queue.contains_reply(message_id)
            || self
                .pending_steer
                .as_ref()
                .and_then(|item| item.async_question_message_id.as_deref())
                == Some(message_id);

        if !still_queued {
            self.answered_async_questions.remove(message_id);
        }
    }

    pub(super) fn release_queued_item_reservation(&mut self, item: &QueuedPromptItem) {
        if let Some(id) = item.async_question_message_id.as_deref() {
            self.release_async_question_reservation(id);
        }
    }

    pub(super) fn prune_orphaned_async_questions(&mut self) -> bool {
        let before = self.pending_questions.len();
        let items = self.publisher.items();

        self.pending_questions.retain(|entry| {
            if !entry.prompt.is_async() {
                return true;
            }

            let Some(msg_id) = entry.prompt.source_message_id.as_deref() else {
                return true;
            };

            items.iter().any(|item| {
                matches!(
                    item,
                    TranscriptItem::AssistantMessage(msg)
                        if msg.async_questions.as_ref().is_some_and(|aq| aq.message_id == msg_id)
                )
            })
        });

        self.pending_questions.len() != before
    }

    fn prune_answered_async_questions(&mut self) -> bool {
        let before = self.pending_questions.len();

        let answered_set = &self.answered_async_questions;

        self.pending_questions.retain(|entry| {
            if !entry.prompt.is_async() {
                return true;
            }

            let Some(msg_id) = entry.prompt.source_message_id.as_deref() else {
                return true;
            };

            !is_async_question_message_answered(answered_set, msg_id, entry.prompt.questions.len())
        });

        self.pending_questions.len() != before
    }

    fn order_pending_questions(&mut self) {
        // Blocking/optional RPC questions always precede async message questions while preserving
        // arrival order within each group.
        self.pending_questions
            .sort_by_key(|entry| entry.prompt.is_async());
    }

    fn settle_async_question(&mut self, source: AsyncQuestionSource<'_>) {
        self.answered_async_questions.insert(source.message_id);

        if let Some(request_id) = source.pending_request_id {
            self.pending_questions
                .retain(|entry| entry.prompt.question_request_id != request_id);

            self.sync_pending_slots();
        }
    }

    fn sync_pending_slots(&mut self) {
        self.order_pending_questions();

        let perms: Vec<PermissionPrompt> = self
            .pending_permissions
            .iter()
            .map(|entry| entry.prompt.clone())
            .collect();

        let questions: Vec<QuestionPrompt> = self
            .pending_questions
            .iter()
            .map(|entry| entry.prompt.clone())
            .collect();

        let urls: Vec<UrlPrompt> = self
            .pending_urls
            .iter()
            .map(|entry| entry.prompt.clone())
            .collect();

        let has_waiting = self.has_blocking_pending_interactions();

        self.publisher
            .replace_slot(ViewSlotPatch::PendingPermissions(perms));

        self.publisher
            .replace_slot(ViewSlotPatch::PendingQuestions(questions));

        self.publisher
            .replace_slot(ViewSlotPatch::PendingUrlElicitations(urls));

        if has_waiting && self.publisher.slots().phase == ChatPhase::Prompting {
            self.publisher
                .replace_slot(ViewSlotPatch::Phase(ChatPhase::AwaitingPermission));
        } else if !has_waiting && self.publisher.slots().phase == ChatPhase::AwaitingPermission {
            self.publisher
                .replace_slot(ViewSlotPatch::Phase(ChatPhase::Prompting));
        }
    }

    fn sync_queue_slots(&mut self) {
        self.publisher
            .replace_slot(ViewSlotPatch::QueuedPrompts(self.queue.snapshot()));

        self.publisher
            .replace_slot(ViewSlotPatch::QueuePausedReason(self.queue.paused_reason()));
    }

    fn effective_title(&self) -> &str {
        self.custom_title
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(self.auto_title.as_str())
    }

    fn is_ready_for_turn(&self) -> bool {
        !self.closed
            && !self.tearing_down
            && self.client.is_some()
            && matches!(
                self.publisher.slots().phase,
                ChatPhase::Ready | ChatPhase::Idle | ChatPhase::Error
            )
    }

    fn cancel_blocking_pending_interactions(&mut self) {
        for pending in self.pending_permissions.drain(..) {
            let _ = pending.responder.send(PermissionDecision::Cancelled);
        }

        let mut remaining_questions = Vec::new();

        for pending in self.pending_questions.drain(..) {
            if pending.prompt.blocks_turn() {
                pending.cancel_if_blocking();
            } else {
                remaining_questions.push(pending);
            }
        }

        self.pending_questions = remaining_questions;

        for pending in self.pending_urls.drain(..) {
            let _ = pending.responder.send(UrlDecision::Cancelled);
        }

        self.sync_pending_slots();
    }

    fn cancel_all_pending_interactions(&mut self) {
        for pending in self.pending_permissions.drain(..) {
            let _ = pending.responder.send(PermissionDecision::Cancelled);
        }

        for pending in self.pending_questions.drain(..) {
            pending.cancel_if_blocking();
        }

        for pending in self.pending_urls.drain(..) {
            let _ = pending.responder.send(UrlDecision::Cancelled);
        }

        self.sync_pending_slots();
    }

    fn has_blocking_pending_interactions(&self) -> bool {
        !self.pending_permissions.is_empty()
            || !self.pending_urls.is_empty()
            || self
                .pending_questions
                .iter()
                .any(|entry| entry.prompt.blocks_turn())
    }

    fn has_pending_interactions(&self) -> bool {
        self.has_blocking_pending_interactions()
    }

    fn has_active_background_work(&self) -> bool {
        let has_active_bg = self
            .background_tasks
            .values()
            .filter_map(|slot| slot.task.as_ref())
            .any(|task| task.status.is_active());

        has_active_bg || self.subagents.has_active()
    }

    fn has_awaited_background_work(&self) -> bool {
        let has_active_bg = self
            .background_tasks
            .values()
            .filter_map(|slot| slot.task.as_ref())
            .any(BackgroundTask::is_active_awaited);

        has_active_bg || self.subagents.has_active()
    }

    fn is_metrics_external_wait_active(&self) -> bool {
        self.publisher.has_in_progress_tool_calls()
            || self.has_pending_interactions()
            || (self.waiting_for_background_work && self.has_awaited_background_work())
    }

    fn sync_metrics_external_wait(&mut self, now: u64) {
        let waiting = self.is_metrics_external_wait_active();

        self.metrics_tracker.set_external_wait(waiting, now);
    }

    fn reactive_settle_plan(&self, delay_ms: u64) -> Option<(u64, u64)> {
        if self.closed
            || self.turn_in_flight
            || !self.waiting_for_background_work
            || self.has_awaited_background_work()
            || self.publisher.has_in_progress_tool_calls()
            || self.has_pending_interactions()
        {
            return None;
        }

        Some((self.reactive_activity_epoch, delay_ms))
    }

    fn note_reactive_model_activity(
        &mut self,
        now: u64,
        flush_immediately: &mut bool,
    ) -> ReactiveSettleAction {
        if self.turn_in_flight {
            return ReactiveSettleAction::None;
        }

        if !self.waiting_for_background_work {
            if !self.session_policy().supports_reactive_background_activity
                || self.publisher.slots().phase != ChatPhase::Ready
            {
                return ReactiveSettleAction::None;
            }

            self.waiting_for_background_work = true;
            self.active_turn_started_at_ms = Some(now);

            self.publisher
                .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(Some(now)));

            self.publisher
                .replace_slot(ViewSlotPatch::Phase(ChatPhase::Prompting));

            *flush_immediately = true;
        }

        self.reactive_activity_epoch = self.reactive_activity_epoch.saturating_add(1);

        if self.has_awaited_background_work()
            || self.publisher.has_in_progress_tool_calls()
            || self.has_pending_interactions()
        {
            ReactiveSettleAction::Cancel
        } else {
            ReactiveSettleAction::Schedule {
                epoch: self.reactive_activity_epoch,
                delay_ms: REACTIVE_STREAM_IDLE_SETTLE_MS,
            }
        }
    }

    fn note_background_work_updated(&mut self) -> ReactiveSettleAction {
        if self.turn_in_flight || !self.waiting_for_background_work {
            return ReactiveSettleAction::None;
        }

        self.reactive_activity_epoch = self.reactive_activity_epoch.saturating_add(1);

        if self.has_awaited_background_work()
            || self.publisher.has_in_progress_tool_calls()
            || self.has_pending_interactions()
        {
            ReactiveSettleAction::Cancel
        } else {
            ReactiveSettleAction::Schedule {
                epoch: self.reactive_activity_epoch,
                delay_ms: REACTIVE_AFTER_TASK_SETTLE_MS,
            }
        }
    }

    fn settle_active_background_work(
        &mut self,
        bg_status: BackgroundTaskStatus,
        subagent_status: SubagentStatus,
        only_non_background_subagents: bool,
        now: u64,
    ) {
        let active_bg_ids: Vec<BackgroundTaskId> = self
            .background_tasks
            .iter()
            .filter(|(_, slot)| {
                slot.task
                    .as_ref()
                    .is_some_and(BackgroundTask::is_active_awaited)
            })
            .map(|(id, _)| id.clone())
            .collect();

        for task_id in active_bg_ids {
            if let Some(mut task) = self
                .background_tasks
                .get(&task_id)
                .and_then(|slot| slot.task.clone())
            {
                task.status = bg_status;
                task.settled_at_ms = Some(now);
                task.duration_ms = Some(now.saturating_sub(task.started_at_ms));
                task.can_stop = Some(false);

                upsert_background_task(self, task, now);
            }
        }

        self.subagents.settle_active(
            subagent_status,
            only_non_background_subagents,
            now,
            &mut self.publisher,
        );
    }

    fn stamp_subagent_attribution(
        &self,
        subagent_id: Option<&SubagentId>,
        subagent_label: &mut Option<String>,
    ) {
        if subagent_label.is_none()
            && let Some(id) = subagent_id
            && let Some(label) = self.subagents.resolve_label(id)
        {
            *subagent_label = Some(label);
        }
    }

    fn rebind_pending_interaction_subagent(
        &mut self,
        from: &SubagentId,
        to: &SubagentId,
        resolved_label: Option<&str>,
    ) {
        let mut changed = false;

        for entry in &mut self.pending_permissions {
            if entry.prompt.subagent_id.as_ref() == Some(from) {
                entry.prompt.subagent_id = Some(to.clone());

                if let Some(label) = resolved_label {
                    entry.prompt.subagent_label = Some(label.to_string());
                }

                changed = true;
            }
        }

        for entry in &mut self.pending_questions {
            if entry.prompt.subagent_id.as_ref() == Some(from) {
                entry.prompt.subagent_id = Some(to.clone());

                if let Some(label) = resolved_label {
                    entry.prompt.subagent_label = Some(label.to_string());
                }

                changed = true;
            }
        }

        for entry in &mut self.pending_urls {
            if entry.prompt.subagent_id.as_ref() == Some(from) {
                entry.prompt.subagent_id = Some(to.clone());

                if let Some(label) = resolved_label {
                    entry.prompt.subagent_label = Some(label.to_string());
                }

                changed = true;
            }
        }

        if changed {
            self.sync_pending_slots();
        }
    }
}

enum ReactiveSettleAction {
    None,
    Cancel,
    Schedule { epoch: u64, delay_ms: u64 },
}

/// Extension trait injecting an optional invisible prompt prefix ahead of each agent prompt
/// submission while keeping the user transcript message unmodified.
pub trait PromptInjector: Send + Sync + 'static {
    fn prepare_prompt_prefix<'a>(
        &'a self,
        chat_id: &'a ChatId,
        workspace_id: &'a WorkspaceId,
        user_text: &'a str,
    ) -> BoxFuture<'a, Option<String>>;

    /// Invoked off-lock when a turn settles so stateful injectors can commit or roll back
    /// speculative delivery state before the next turn runs.
    fn on_turn_finished<'a>(
        &'a self,
        _chat_id: &'a ChatId,
        _workspace_id: &'a WorkspaceId,
        _outcome: TurnOutcome,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

pub struct ActiveChatInit {
    pub record: ChatRecord,
    pub initial_items: Vec<TranscriptItem>,
    pub initial_slots: ViewSlots,
    pub capabilities: ClientCapabilities,
    pub client: Option<SharedAgentClient>,
    pub events_rx: Option<mpsc::UnboundedReceiver<ClientEvent>>,
    pub publisher_config: ViewPublisherConfig,
    pub db: Database,
    pub blobs: Arc<BlobStore>,
    pub thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    pub mcp_approvals: Option<Arc<Mutex<McpApprovalStore>>>,
    pub auto_allow_mcp_in_auto_mode: bool,
    pub prompt_injector: Option<Arc<dyn PromptInjector>>,
}

struct EventPump {
    task: JoinHandle<()>,
    sync_tx: mpsc::UnboundedSender<oneshot::Sender<()>>,
}

#[derive(Default)]
struct ActiveChatTasks {
    background_checkpoint: Option<JoinHandle<()>>,
    pump: Option<EventPump>,
    turn: Option<JoinHandle<()>>,
    reactive_settle: Option<JoinHandle<()>>,
    background_poll: Option<JoinHandle<()>>,
    external_watermark: Option<JoinHandle<()>>,
}

/// Live chat execution host managing one conversation's state machine, streaming patches,
/// pending interactive approvals, prompt queue, and WAL persistence checkpoints.
pub struct ActiveChat {
    chat_id: ChatId,
    workspace_id: WorkspaceId,
    cwd: String,
    bot_session: Option<BotSessionMeta>,
    core: Mutex<ChatCore>,
    db: Database,
    blobs: Arc<BlobStore>,
    prompt_injector: RwLock<Option<Arc<dyn PromptInjector>>>,
    tokio_handle: Mutex<Option<TokioHandle>>,
    config_mutation_lock: AsyncMutex<()>,
    // Steers may run concurrently, but must commit before this turn's status and queue drain.
    steer_barrier: AsyncRwLock<()>,
    checkpoint_lock: AsyncMutex<()>,
    tasks: Mutex<ActiveChatTasks>,
    external_sync: Arc<ExternalSyncState>,
    coalesce_ms: AtomicU64,
    is_live: AtomicBool,
    host_observer_attached: AtomicBool,
    in_flight_subagent_loads: Mutex<HashSet<SubagentId>>,
}

impl ActiveChat {
    /// Synchronously constructs a dormant `ActiveChat` for a brand-new empty local conversation
    /// without issuing any SQLite reads.
    pub fn open_empty(init: ActiveChatInit) -> Arc<Self> {
        Self::build_active_chat(init, Vec::new(), true)
    }

    pub async fn open(init: ActiveChatInit) -> Arc<Self> {
        let initial_item_len = init.initial_items.len();
        let chat_id_for_open = init.record.chat_id.clone();

        let (stored_subagents, matches_persisted_len) = init
            .db
            .read(move |db| {
                let subs = db
                    .list_chat_subagents(&chat_id_for_open)
                    .unwrap_or_default();

                let matches = if initial_item_len > 0 {
                    db.transcript_matches_contiguous_len(&chat_id_for_open, initial_item_len)
                        .unwrap_or(false)
                } else {
                    false
                };

                Ok((subs, matches))
            })
            .await
            .unwrap_or_default();

        Self::build_active_chat(init, stored_subagents, matches_persisted_len)
    }

    fn build_active_chat(
        init: ActiveChatInit,
        stored_subagents: Vec<StoredSubagentRecord>,
        matches_persisted_len: bool,
    ) -> Arc<Self> {
        let ActiveChatInit {
            record,
            initial_items,
            initial_slots,
            capabilities,
            client,
            events_rx,
            publisher_config,
            db,
            blobs,
            thought_level_memory,
            mcp_approvals,
            auto_allow_mcp_in_auto_mode,
            prompt_injector,
        } = init;

        let mut initial_items = initial_items;

        dismiss_superseded_artifact_reviews(&mut initial_items);

        let max_user_turn = max_user_message_turn(&initial_items);

        let mut background_tasks: HashMap<BackgroundTaskId, BackgroundTaskSlot> = HashMap::new();
        let mut artifact_indices = HashMap::new();
        let mut seeded_plan_artifact: Option<ArtifactItem> = None;

        for (index, item) in initial_items.iter().enumerate() {
            match item {
                TranscriptItem::BackgroundTask(task) => {
                    let slot = background_tasks.entry(task.task_id.clone()).or_default();

                    if task.is_settlement_entry() {
                        slot.settled_index = Some(index);
                    } else {
                        slot.start_index = Some(index);
                    }
                }
                TranscriptItem::Artifact(artifact) => {
                    artifact_indices.insert(artifact.artifact_id.clone(), index);

                    if artifact.artifact_type == ArtifactType::Plan {
                        seeded_plan_artifact = Some((**artifact).clone());
                    }
                }
                _ => {}
            }
        }

        let mut subagents = SubagentCoordinator::new(record.chat_id.clone());

        if !stored_subagents.is_empty() {
            subagents.seed_from_storage(stored_subagents);
        }

        let mut initial_slots = initial_slots;

        let seeded_subagents = subagents.ordered_summaries();

        if initial_slots.subagents.is_none() && !seeded_subagents.is_empty() {
            initial_slots.subagents = Some(seeded_subagents);
        }

        if let Some(plan_artifact) = initial_slots.latest_plan_artifact.as_mut()
            && plan_artifact.status == ArtifactStatus::AwaitingReview
            && max_user_turn.is_some_and(|turn| plan_artifact.turn < turn)
        {
            plan_artifact.status = ArtifactStatus::Dismissed;
        }

        if initial_slots.latest_plan_artifact.is_none() && seeded_plan_artifact.is_some() {
            initial_slots.latest_plan_artifact = seeded_plan_artifact;
        }

        let driver_has_native_full_access =
            config_options_have_native_full_access(&initial_slots.config_options);

        let driver_policy = capabilities
            .session_policy
            .unwrap_or_else(|| driver_for_kind(record.provider_type).default_session_policy());

        let mut full_access_active = !driver_has_native_full_access
            && driver_policy.supports_client_side_full_access_overlay
            && record.last_mode_id.as_deref() == Some("full-access");

        apply_client_full_access_overlay(
            &mut initial_slots.config_options,
            &mut full_access_active,
        );

        if initial_slots.rewind_capabilities.is_none() {
            initial_slots.rewind_capabilities = Some(if client.is_some() {
                capabilities.rewind_capabilities()
            } else {
                driver_for_kind(record.provider_type).rewind_capabilities()
            });
        }

        if initial_slots.last_model_activity_at_ms.is_none() {
            initial_slots.last_model_activity_at_ms =
                derive_last_model_activity_at_ms(&initial_items);
        }

        let turn_checkpoints = record.backend_meta.turn_checkpoints.clone();
        let initial_metrics = parse_cached_turn_metrics(&record.backend_meta);
        let auto_title = normalize_chat_title(&record.title);

        let custom_title = record
            .custom_title
            .as_deref()
            .map(normalize_chat_title)
            .filter(|val| !val.is_empty());

        initial_slots.title = custom_title.clone().unwrap_or_else(|| auto_title.clone());

        if initial_slots.turn_metrics.is_none() {
            initial_slots.turn_metrics = initial_metrics.clone();
        }

        let resolved_provider_id = record
            .provider_id
            .clone()
            .unwrap_or_else(|| ProviderId::from(record.provider_type.as_str()));

        let mut thought_level_tracker =
            SessionThoughtLevelTracker::new(resolved_provider_id.clone(), thought_level_memory);

        let (initial_model, initial_thought) =
            extract_selected_model_and_thought(&initial_slots.config_options);

        thought_level_tracker.seed_if_absent(initial_model.as_deref(), initial_thought.as_deref());

        let answered_async_questions = collect_answered_async_questions(&initial_items);

        let initial_coalesce_ms = publisher_config.coalesce_ms;
        let initial_is_live = client.is_some();

        let mut publisher = TranscriptReducer::new(
            record.chat_id.clone(),
            initial_items,
            initial_slots,
            publisher_config,
        );

        if matches_persisted_len {
            publisher.mark_all_persisted();
        }

        let core = Mutex::new(ChatCore {
            provider_id: resolved_provider_id,
            provider_kind: record.provider_type,
            external_chat_id: record.external_chat_id.clone(),
            client,
            capabilities,
            publisher,
            subagents,
            queue: PromptQueue::new(),
            pending_steer: None,
            active_turn_started_at_ms: None,
            turn_plan_updated: false,
            turn_in_flight: false,
            waiting_for_background_work: false,
            reactive_activity_epoch: 0,
            background_tasks,
            artifact_indices,
            pending_permissions: Vec::new(),
            pending_questions: Vec::new(),
            answered_async_questions,
            pending_urls: Vec::new(),
            pending_handoff_text: record.pending_handoff_text.clone(),
            handoff_in_flight: None,
            turn_checkpoints,
            metrics_tracker: SessionMetricsTracker::new(initial_metrics),
            thought_level_tracker,
            session_allowed_mcp_servers: HashSet::new(),
            mcp_approvals,
            quota_service: None,
            auto_allow_mcp_in_auto_mode,
            last_mode_id: record.last_mode_id.clone(),
            driver_has_native_full_access,
            full_access_active,
            auto_title,
            custom_title,
            flush_scheduled: false,
            tearing_down: false,
            closed: false,
        });

        let bot_session = record.backend_meta.bot_session.clone();

        let active = Arc::new(Self {
            chat_id: record.chat_id,
            workspace_id: record.workspace_id,
            cwd: record.cwd,
            bot_session,
            core,
            db,
            blobs,
            prompt_injector: RwLock::new(prompt_injector),
            tokio_handle: Mutex::new(TokioHandle::try_current().ok()),
            config_mutation_lock: AsyncMutex::new(()),
            steer_barrier: AsyncRwLock::new(()),
            checkpoint_lock: AsyncMutex::new(()),
            tasks: Mutex::new(ActiveChatTasks::default()),
            external_sync: Arc::new(ExternalSyncState::new()),
            coalesce_ms: AtomicU64::new(initial_coalesce_ms),
            is_live: AtomicBool::new(initial_is_live),
            host_observer_attached: AtomicBool::new(false),
            in_flight_subagent_loads: Mutex::new(HashSet::new()),
        });

        if let Some(rx) = events_rx {
            active.attach_event_stream(rx);
        }

        active
    }

    pub fn chat_id(&self) -> ChatId {
        self.chat_id.clone()
    }

    pub fn pending_handoff_text(&self) -> Option<String> {
        self.core.lock().pending_handoff_text.clone()
    }

    pub fn clear_pending_handoff(&self) {
        let mut core = self.core.lock();

        core.pending_handoff_text = None;
        core.handoff_in_flight = None;
    }

    pub fn set_pending_handoff(&self, text: Option<String>) {
        let mut core = self.core.lock();

        core.pending_handoff_text = text;
        core.handoff_in_flight = None;
    }

    pub fn last_item_id(&self) -> Option<TranscriptItemId> {
        self.core
            .lock()
            .publisher
            .items()
            .last()
            .map(|item| item.id().clone())
    }

    pub fn workspace_id(&self) -> WorkspaceId {
        self.workspace_id.clone()
    }

    pub(crate) fn set_quota_service(&self, service: ProviderQuotaService) {
        self.core.lock().quota_service = Some(service);
    }

    pub(crate) fn live_client_if_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Option<SharedAgentClient> {
        let core = self.core.lock();

        if core.closed || &core.provider_id != provider_id {
            return None;
        }

        core.client.clone()
    }

    /// Estimates backend in-memory heap usage held by this active chat runtime.
    pub fn estimate_memory_bytes(&self) -> usize {
        let core = self.core.lock();

        let items_bytes: usize = core
            .publisher
            .items()
            .iter()
            .map(TranscriptItem::estimated_bytes)
            .sum();

        let bg_tasks_bytes: usize = core
            .background_tasks
            .values()
            .filter_map(|slot| slot.task.as_ref())
            .map(|task| {
                size_of::<BackgroundTask>()
                    + task.group_id.capacity()
                    + task.label.capacity()
                    + task.command.as_ref().map_or(0, String::capacity)
                    + task.cwd.as_ref().map_or(0, String::capacity)
                    + task.progress.as_ref().map_or(0, String::capacity)
                    + task.summary.as_ref().map_or(0, String::capacity)
                    + task.error.as_ref().map_or(0, String::capacity)
                    + task.output_preview.as_ref().map_or(0, String::capacity)
                    + task.output_file.as_ref().map_or(0, String::capacity)
            })
            .sum();

        let slots_plan_bytes: usize = core
            .publisher
            .slots()
            .plan
            .iter()
            .map(|step| size_of::<PlanStep>() + step.content.capacity())
            .sum();

        let strings = self.cwd.capacity()
            + core.auto_title.capacity()
            + core.custom_title.as_ref().map_or(0, String::capacity)
            + core
                .pending_handoff_text
                .as_ref()
                .map_or(0, String::capacity)
            + core.handoff_in_flight.as_ref().map_or(0, String::capacity);

        size_of::<Self>()
            + size_of::<ChatCore>()
            + items_bytes
            + bg_tasks_bytes
            + slots_plan_bytes
            + strings
    }

    /// Returns external OS process trees currently attached to this active chat's agent client.
    pub fn process_trees(&self) -> Vec<OwnedProcessTree> {
        let client = self.core.lock().client.clone();

        client.map_or_else(Vec::new, |client| client.process_trees())
    }

    pub fn provider_id(&self) -> ProviderId {
        self.core.lock().provider_id.clone()
    }

    pub fn provider_kind(&self) -> ProviderType {
        self.core.lock().provider_kind
    }

    pub fn cwd(&self) -> String {
        self.cwd.clone()
    }

    pub fn external_chat_id(&self) -> ExternalChatId {
        self.core.lock().external_chat_id.clone()
    }

    pub fn phase(&self) -> ChatPhase {
        self.core.lock().publisher.slots().phase
    }

    pub fn is_live(&self) -> bool {
        self.is_live.load(Ordering::Acquire)
    }

    pub fn is_queue_paused_by_error(&self) -> bool {
        self.core.lock().queue.paused_reason() == Some(QueuePauseReason::Error)
    }

    pub fn mark_auth_required(&self, message: String) {
        let mut core = self.core.lock();

        core.publisher
            .replace_slot(ViewSlotPatch::LastError(Some(message)));

        core.publisher
            .replace_slot(ViewSlotPatch::Phase(ChatPhase::AuthRequired));

        core.publisher.flush();
    }

    pub fn mark_error(&self, message: String) {
        let mut core = self.core.lock();

        core.publisher
            .replace_slot(ViewSlotPatch::LastError(Some(message)));

        core.publisher
            .replace_slot(ViewSlotPatch::Phase(ChatPhase::Error));

        core.publisher.flush();
    }

    pub fn config_options(&self) -> Vec<ChatConfigOption> {
        self.core.lock().publisher.slots().config_options.clone()
    }

    pub fn set_coalesce_ms(&self, coalesce_ms: u64) {
        self.coalesce_ms.store(coalesce_ms, Ordering::Relaxed);
    }

    pub fn attach(
        &self,
        page_size: Option<usize>,
    ) -> (ChatSnapshot, broadcast::Receiver<ChatPatch>) {
        let core = self.core.lock();

        (
            core.publisher.snapshot(page_size),
            core.publisher.subscribe(),
        )
    }

    /// Atomically returns catchup patches since `from_revision`, the current revision, and a
    /// live patch receiver under a single lock so no intermediate patch can be missed.
    pub fn attach_since(
        &self,
        from_revision: u64,
    ) -> Option<(Vec<ChatPatch>, u64, broadcast::Receiver<ChatPatch>)> {
        let core = self.core.lock();
        let patches = core.publisher.patches_since(from_revision)?;
        let current_revision = core.publisher.revision();
        let rx = core.publisher.subscribe();

        Some((patches, current_revision, rx))
    }

    pub fn snapshot(&self, page_size: Option<usize>) -> ChatSnapshot {
        self.core.lock().publisher.snapshot(page_size)
    }

    pub fn slots(&self) -> ViewSlots {
        self.core.lock().publisher.slots().clone()
    }

    pub fn patches_since(&self, from_revision: u64) -> Option<Vec<ChatPatch>> {
        self.core.lock().publisher.patches_since(from_revision)
    }

    pub fn outline(&self) -> ConversationOutline {
        self.core.lock().publisher.outline()
    }

    pub fn recent_user_prompts(&self, limit: usize) -> Vec<String> {
        self.core.lock().publisher.recent_user_prompts(limit)
    }

    pub fn flush_now(&self) -> Option<ChatPatch> {
        let mut core = self.core.lock();

        core.flush_scheduled = false;

        core.publisher.flush()
    }

    pub fn sync_provider(
        &self,
        provider_id: ProviderId,
        provider_kind: ProviderType,
        thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    ) {
        let mut core = self.core.lock();

        if core.provider_id == provider_id && core.provider_kind == provider_kind {
            return;
        }

        core.provider_id = provider_id.clone();
        core.provider_kind = provider_kind;
        core.last_mode_id = None;
        core.driver_has_native_full_access = false;
        core.full_access_active = false;

        let mut tracker = SessionThoughtLevelTracker::new(provider_id, thought_level_memory);

        let (active_model, active_thought) =
            extract_selected_model_and_thought(&core.publisher.slots().config_options);

        tracker.seed_if_absent(active_model.as_deref(), active_thought.as_deref());

        core.thought_level_tracker = tracker;

        core.publisher
            .replace_slot(ViewSlotPatch::RewindCapabilities(
                driver_for_kind(provider_kind).rewind_capabilities(),
            ));

        core.publisher.flush();
    }

    pub fn attach_client(
        self: &Arc<Self>,
        external_chat_id: ExternalChatId,
        capabilities: ClientCapabilities,
        client: SharedAgentClient,
        events_rx: mpsc::UnboundedReceiver<ClientEvent>,
    ) {
        if let Some(previous) = self.tasks.lock().pump.take() {
            previous.task.abort();
        }

        {
            let mut core = self.core.lock();

            core.external_chat_id = external_chat_id;
            core.capabilities = capabilities.clone();
            core.client = Some(client);

            self.is_live.store(true, Ordering::Release);

            core.closed = false;

            core.publisher
                .replace_slot(ViewSlotPatch::SupportsImages(capabilities.supports_images));

            core.publisher
                .replace_slot(ViewSlotPatch::RewindCapabilities(
                    capabilities.rewind_capabilities(),
                ));

            if let Some(steering) = capabilities.steering_mode {
                core.publisher
                    .replace_slot(ViewSlotPatch::SteeringMode(steering));
            }

            core.publisher
                .replace_slot(ViewSlotPatch::Phase(ChatPhase::Ready));

            core.publisher.replace_slot(ViewSlotPatch::LastError(None));
            core.publisher.flush();
        }

        self.attach_event_stream(events_rx);
    }

    pub fn apply_session_start_slots(
        &self,
        mut config_options: Vec<ChatConfigOption>,
        commands: Vec<SlashCommand>,
    ) {
        let mut core = self.core.lock();

        if !config_options.is_empty() {
            core.driver_has_native_full_access =
                config_options_have_native_full_access(&config_options);

            apply_client_full_access_overlay(&mut config_options, &mut core.full_access_active);

            core.publisher
                .replace_slot(ViewSlotPatch::ConfigOptions(config_options));
        }

        if !commands.is_empty() {
            core.publisher
                .replace_slot(ViewSlotPatch::Commands(commands));
        }

        core.publisher.flush();
    }

    /// Updates the status of a recorded artifact item and synchronizes `latest_plan_artifact`
    /// when it refers to the same artifact.
    pub fn set_artifact_status(
        self: &Arc<Self>,
        artifact_id: &str,
        status: ArtifactStatus,
    ) -> bool {
        let changed = {
            let mut core = self.core.lock();

            if core.closed {
                return false;
            }

            let mut changed = false;

            if let Some(&index) = core.artifact_indices.get(artifact_id)
                && let Some(TranscriptItem::Artifact(existing)) =
                    core.publisher.items().get(index).cloned()
                && existing.status != status
            {
                let mut updated = *existing;

                updated.status = status;

                core.publisher
                    .replace_item(index, TranscriptItem::Artifact(Box::new(updated)));

                changed = true;
            }

            if let Some(latest) = core.publisher.slots().latest_plan_artifact.clone()
                && latest.artifact_id == artifact_id
                && latest.status != status
            {
                let mut updated = latest;

                updated.status = status;

                core.publisher
                    .replace_slot(ViewSlotPatch::LatestPlanArtifact(Some(updated)));

                changed = true;
            }

            if changed {
                core.publisher.flush();
            }

            changed
        };

        if changed {
            self.schedule_background_checkpoint();
        }

        changed
    }

    /// Submits a prompt immediately if idle/ready, or queues it when a turn is already active.
    pub fn submit_prompt(
        self: &Arc<Self>,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), ChatError> {
        self.submit_prompt_with_source(text, attachments, references, None)
    }

    fn submit_prompt_with_source(
        self: &Arc<Self>,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        async_question: Option<AsyncQuestionSource<'_>>,
    ) -> Result<(), ChatError> {
        if text.trim().is_empty() && attachments.is_empty() && references.is_empty() {
            return Err(ChatError::invalid_request("Prompt cannot be empty"));
        }

        let start_immediately = {
            let mut core = self.core.lock();

            if core.closed {
                return Err(ChatError::not_ready("Chat is closed"));
            }

            if core.client.is_none() {
                return Err(ChatError::not_ready("Chat client is hibernated"));
            }

            let busy = matches!(
                core.publisher.slots().phase,
                ChatPhase::Prompting
                    | ChatPhase::AwaitingPermission
                    | ChatPhase::Cancelling
                    | ChatPhase::Starting
                    | ChatPhase::Replaying
            );

            if busy {
                let refs_opt = (!references.is_empty()).then_some(references);

                core.queue.enqueue_item(QueuedPromptItem {
                    id: Uuid::new_v4().to_string(),
                    text,
                    async_question_message_id: async_question
                        .as_ref()
                        .map(|source| source.message_id.clone()),
                    attachments,
                    references: refs_opt,
                    created_at_ms: now_ms(),
                    editing: None,
                })?;

                // Reserve the batch and clear its pending slot before publishing the queue.
                if let Some(source) = async_question {
                    core.settle_async_question(source);
                }

                core.sync_queue_slots();
                core.publisher.flush();

                None
            } else {
                Some((text, attachments, references, async_question))
            }
        };

        if let Some((prompt_text, prompt_attachments, prompt_refs, async_question)) =
            start_immediately
        {
            self.start_turn(prompt_text, prompt_attachments, prompt_refs, async_question)?;
        }

        Ok(())
    }

    pub async fn cancel_turn(&self) -> Result<(), ChatError> {
        self.cancel_reactive_settle();
        self.cancel_background_work_poller();

        let (client, external_chat_id, settled_background_wait) = {
            let mut core = self.core.lock();

            let Some(client) = core.client.clone() else {
                return Err(ChatError::not_ready("Chat client is not running"));
            };

            let phase = core.publisher.slots().phase;

            if !matches!(phase, ChatPhase::Prompting | ChatPhase::AwaitingPermission) {
                return Ok(());
            }

            core.cancel_blocking_pending_interactions();

            if core.waiting_for_background_work && !core.turn_in_flight {
                let ended_at_ms = now_ms();
                let started_at_ms = core.active_turn_started_at_ms.take().unwrap_or(ended_at_ms);
                let duration_ms = ended_at_ms.saturating_sub(started_at_ms);
                let turn = core.publisher.turn_counter();

                core.waiting_for_background_work = false;
                core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

                core.publisher.finish_streaming_blocks();

                core.settle_active_background_work(
                    BackgroundTaskStatus::Stopped,
                    SubagentStatus::Stopped,
                    false,
                    ended_at_ms,
                );

                core.publisher
                    .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));

                let turn_plan = core.take_turn_plan_snapshot(TurnOutcome::Cancelled);

                core.publisher
                    .push_item(TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                        id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                        turn,
                        status: TurnOutcome::Cancelled,
                        started_at_ms,
                        ended_at_ms,
                        duration_ms,
                        plan: turn_plan,
                        created_at_ms: ended_at_ms,
                    })));

                let next_model_activity = derive_last_model_activity_at_ms(core.publisher.items());

                if let MetricsUpdate::EmitNow(metrics) = core
                    .metrics_tracker
                    .settle_turn(TurnOutcome::Cancelled, ended_at_ms)
                {
                    core.publisher
                        .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
                }

                core.publisher
                    .replace_slot(ViewSlotPatch::LastModelActivityAtMs(next_model_activity));

                core.publisher
                    .replace_slot(ViewSlotPatch::Phase(ChatPhase::Ready));

                core.queue.pause(QueuePauseReason::Cancelled);
                core.sync_queue_slots();
                core.publisher.flush();

                (client, core.external_chat_id.clone(), true)
            } else {
                core.publisher
                    .replace_slot(ViewSlotPatch::Phase(ChatPhase::Cancelling));

                core.publisher.flush();

                (client, core.external_chat_id.clone(), false)
            }
        };

        self.note_local_external_activity();

        if settled_background_wait {
            self.checkpoint_to_storage().await;

            if let Some(injector) = self.prompt_injector() {
                injector
                    .on_turn_finished(&self.chat_id, &self.workspace_id, TurnOutcome::Cancelled)
                    .await;
            }
        }

        client.cancel_turn(external_chat_id).await
    }

    pub fn bot_session(&self) -> Option<&BotSessionMeta> {
        self.bot_session.as_ref()
    }

    pub fn set_prompt_injector(&self, injector: Option<Arc<dyn PromptInjector>>) {
        *self.prompt_injector.write() = injector;
    }

    fn prompt_injector(&self) -> Option<Arc<dyn PromptInjector>> {
        self.prompt_injector.read().clone()
    }

    pub fn transcript_item_count(&self) -> usize {
        self.core.lock().publisher.items().len()
    }

    /// Gracefully releases the underlying agent process while preserving persisted SQLite state.
    pub async fn hibernate(&self) {
        self.teardown_client(ChatPhase::Idle, false, true).await;
    }

    /// Releases the current agent process while marking the chat as restarting so a fresh
    /// client with updated credentials or environment can attach without flickering to idle.
    pub async fn prepare_reconnect(&self) {
        self.teardown_client(ChatPhase::Starting, false, true).await;
    }

    /// Permanently closes the active chat instance and releases all handles.
    pub async fn close(&self) {
        self.teardown_client(ChatPhase::Closed, true, true).await;
    }

    /// Closes the active chat instance without writing a trailing SQLite checkpoint.
    pub async fn close_without_checkpoint(&self) {
        self.teardown_client(ChatPhase::Closed, true, false).await;
    }

    async fn teardown_client(
        &self,
        final_phase: ChatPhase,
        mark_closed: bool,
        persist_checkpoint: bool,
    ) {
        {
            let mut tasks = self.tasks.lock();

            if let Some(handle) = tasks.reactive_settle.take() {
                handle.abort();
            }

            if let Some(handle) = tasks.background_poll.take() {
                handle.abort();
            }

            if let Some(handle) = tasks.external_watermark.take() {
                handle.abort();
            }

            if let Some(handle) = tasks.turn.take() {
                handle.abort();
            }

            if let Some(pump) = tasks.pump.take() {
                pump.task.abort();
            }
        }

        let client = {
            let mut core = self.core.lock();

            core.tearing_down = true;
            core.closed = mark_closed;

            if let Some(steered) = core.pending_steer.take() {
                core.release_queued_item_reservation(&steered);
            }

            core.turn_in_flight = false;
            core.waiting_for_background_work = false;
            core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

            core.cancel_all_pending_interactions();
            core.publisher.finish_streaming_blocks();

            core.settle_active_background_work(
                BackgroundTaskStatus::Stopped,
                SubagentStatus::Stopped,
                false,
                now_ms(),
            );

            if let Some(handoff) = core.handoff_in_flight.take()
                && core.pending_handoff_text.is_none()
            {
                core.pending_handoff_text = Some(handoff);
            }

            core.active_turn_started_at_ms = None;

            if let MetricsUpdate::EmitNow(metrics) = core
                .metrics_tracker
                .settle_turn(TurnOutcome::Cancelled, now_ms())
            {
                core.publisher
                    .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
            }

            core.publisher
                .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));

            core.publisher
                .replace_slot(ViewSlotPatch::Phase(final_phase));

            core.publisher.flush();

            core.client.clone()
        };

        if persist_checkpoint {
            let _ = self.tasks.lock().background_checkpoint.take();

            self.checkpoint_to_storage_inner(false, false).await;
        } else {
            let pending_checkpoint = self.tasks.lock().background_checkpoint.take();

            if let Some(handle) = pending_checkpoint {
                let _ = handle.await;
            }

            // Wait for any earlier background checkpoint already past the `core.closed` check.
            drop(self.checkpoint_lock.lock().await);
        }

        if let Some(client) = client {
            client.close().await;

            if persist_checkpoint {
                self.record_local_external_write_and_followup(false).await;
            }
        }

        let mut core = self.core.lock();

        core.client = None;

        self.is_live.store(false, Ordering::Release);

        core.tearing_down = false;
    }

    fn start_turn(
        self: &Arc<Self>,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        async_question: Option<AsyncQuestionSource<'_>>,
    ) -> Result<(), ChatError> {
        let runtime_handle = self
            .resolve_tokio_handle()
            .ok_or_else(|| ChatError::not_ready("Tokio runtime is unavailable"))?;

        self.cancel_reactive_settle();
        self.cancel_background_work_poller();

        self.external_sync
            .allow_local_watermark_sync
            .store(true, Ordering::Relaxed);

        self.note_local_external_activity();

        let started_at_ms = now_ms();
        let prompt_attachments = attachments.clone();
        let raw_user_text = text.clone();

        let (client, external_chat_id, submission_text, title_prompt, has_active_bg_work) = {
            let mut core = self.core.lock();

            let Some(client) = core.client.clone() else {
                return Err(ChatError::not_ready("Chat client is not running"));
            };

            core.turn_in_flight = true;
            core.turn_plan_updated = false;
            core.waiting_for_background_work = false;
            core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

            if !core.publisher.slots().plan.is_empty() {
                core.publisher.replace_slot(ViewSlotPatch::Plan(Vec::new()));
            }

            let turn = core.publisher.next_turn();

            let active_handoff = core.pending_handoff_text.take();

            if active_handoff.is_some() {
                core.handoff_in_flight = active_handoff.clone();
            }

            let submission_text = match active_handoff.as_deref() {
                Some(prefix) if !text.trim().is_empty() => format!("{prefix}\n\n{text}"),
                Some(prefix) => prefix.to_string(),
                None => text.clone(),
            };

            let title_prompt = (core.custom_title.is_none()
                && core.auto_title.is_empty()
                && is_nameable_prompt_text(&text))
            .then(|| text.clone());

            let user_item = UserMessageItem {
                id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                turn,
                text,
                attachments,
                references: (!references.is_empty()).then_some(references.clone()),
                created_at_ms: started_at_ms,
            };

            core.publisher.finish_streaming_blocks();

            settle_pending_artifact_reviews(&mut core, ArtifactStatus::Dismissed);

            core.publisher
                .push_item(TranscriptItem::UserMessage(Box::new(user_item)));

            core.active_turn_started_at_ms = Some(started_at_ms);

            if let MetricsUpdate::EmitNow(metrics) =
                core.metrics_tracker.begin_turn(turn, started_at_ms)
            {
                core.publisher
                    .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
            }

            core.publisher
                .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(Some(started_at_ms)));

            core.publisher
                .replace_slot(ViewSlotPatch::Phase(ChatPhase::Prompting));

            core.publisher.replace_slot(ViewSlotPatch::LastError(None));

            if let Some(source) = async_question {
                core.settle_async_question(source);
            }

            core.publisher.flush();

            (
                client,
                core.external_chat_id.clone(),
                submission_text,
                title_prompt,
                core.has_active_background_work(),
            )
        };

        if has_active_bg_work {
            self.ensure_background_work_poller();
        }

        let active = Arc::clone(self);

        let handle = runtime_handle.spawn(async move {
            // Wait for any in-flight model/effort/mode update to complete before dispatching the
            // prompt so sending a message right after switching models never uses the old model.
            let config_barrier = active.config_mutation_lock.lock().await;

            drop(config_barrier);

            let injected_prefix = if let Some(injector) = active.prompt_injector() {
                injector
                    .prepare_prompt_prefix(&active.chat_id, &active.workspace_id, &raw_user_text)
                    .await
            } else {
                None
            };

            let submission_text = match injected_prefix.as_deref().map(str::trim) {
                Some(prefix) if !prefix.is_empty() && !submission_text.trim().is_empty() => {
                    format!("{prefix}\n\n{submission_text}")
                }
                Some(prefix) if !prefix.is_empty() => prefix.to_string(),
                _ => submission_text,
            };

            // Decode and Base64-encode prompt image blobs off Tokio workers so disk I/O and
            // encoding never stall concurrent UI reads, event pumps, or other sessions.
            let images = if prompt_attachments.is_empty() {
                Vec::new()
            } else {
                let blobs = Arc::clone(&active.blobs);

                spawn_blocking(move || load_prompt_images(&blobs, &prompt_attachments))
                    .await
                    .unwrap_or_default()
            };

            let submission = PromptSubmission {
                text: submission_text,
                images,
                references,
                title_prompt,
            };

            let result = client.send_prompt(external_chat_id, submission).await;

            // Ensure every `ClientEvent` enqueued before `send_prompt` resolved is processed
            // before finalizing streaming blocks, pushing `TurnStatus`, or starting queued work.
            active.drain_pending_events().await;
            active.finish_turn(result, started_at_ms).await;
        });

        self.tasks.lock().turn = Some(handle);

        self.schedule_background_checkpoint();

        Ok(())
    }

    async fn try_native_steer(
        self: &Arc<Self>,
        text: &str,
        attachments: &[BlobRef],
        references: &[FileReference],
        async_question: Option<AsyncQuestionSource<'_>>,
    ) -> Result<SteerOutcome, ChatError> {
        // A waiting writer means the turn is already finishing. Never wait to steer a later turn.
        let Ok(_steer) = self.steer_barrier.try_read() else {
            return Ok(SteerOutcome::NoActiveTurn);
        };

        let (client, external_chat_id, turn) = {
            let core = self.core.lock();

            if core.closed {
                return Err(ChatError::not_ready("Chat is closed"));
            }

            let Some(client) = core.client.clone() else {
                return Err(ChatError::not_ready("Chat client is hibernated"));
            };

            if !core.turn_in_flight {
                return Ok(SteerOutcome::NoActiveTurn);
            }

            if core.publisher.slots().phase != ChatPhase::Prompting
                || core.has_blocking_pending_interactions()
                || core.pending_steer.is_some()
            {
                return Ok(SteerOutcome::Unsupported);
            }

            (
                client,
                core.external_chat_id.clone(),
                core.publisher.turn_counter(),
            )
        };

        let created_at_ms = now_ms();

        let images = if attachments.is_empty() {
            Vec::new()
        } else {
            let blobs = Arc::clone(&self.blobs);
            let prompt_attachments = attachments.to_vec();

            spawn_blocking(move || load_prompt_images(&blobs, &prompt_attachments))
                .await
                .unwrap_or_default()
        };

        let submission = PromptSubmission {
            text: text.to_owned(),
            images,
            references: references.to_vec(),
            title_prompt: None,
        };

        let outcome = client.steer_turn(external_chat_id, submission).await?;

        if outcome == SteerOutcome::Steered {
            let item = Box::new(UserMessageItem {
                id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                turn,
                text: text.to_owned(),
                attachments: attachments.to_vec(),
                references: (!references.is_empty()).then(|| references.to_vec()),
                created_at_ms,
            });

            {
                let mut core = self.core.lock();

                // Teardown can abort the turn task independently of the completion barrier.
                if !core.turn_in_flight
                    || core.publisher.turn_counter() != turn
                    || !core
                        .client
                        .as_ref()
                        .is_some_and(|live| Arc::ptr_eq(live, &client))
                {
                    return Err(ChatError::not_ready("Steered turn is no longer active"));
                }

                core.publisher.finish_streaming_blocks();
                core.publisher.push_item(TranscriptItem::UserMessage(item));

                if let Some(source) = async_question {
                    core.settle_async_question(source);
                }

                core.publisher.flush();
            }

            self.schedule_background_checkpoint();
        }

        Ok(outcome)
    }

    fn cancel_reactive_settle(&self) {
        if let Some(handle) = self.tasks.lock().reactive_settle.take() {
            handle.abort();
        }
    }

    fn cancel_background_work_poller(&self) {
        if let Some(handle) = self.tasks.lock().background_poll.take() {
            handle.abort();
        }
    }

    fn start_background_work_poller(self: &Arc<Self>) {
        self.cancel_background_work_poller();

        let Some(runtime_handle) = self.resolve_tokio_handle() else {
            return;
        };

        let active = Arc::clone(self);

        let handle = runtime_handle.spawn(async move {
            loop {
                sleep(Duration::from_millis(BACKGROUND_WORK_POLL_INTERVAL_MS)).await;

                let target = {
                    let core = active.core.lock();

                    let should_poll = !core.closed
                        && ((core.turn_in_flight && core.has_active_background_work())
                            || (core.waiting_for_background_work
                                && core.has_awaited_background_work()));

                    if !should_poll {
                        None
                    } else {
                        core.client
                            .clone()
                            .map(|client| (client, core.external_chat_id.clone()))
                    }
                };

                let Some((client, external_chat_id)) = target else {
                    break;
                };

                client.poll_background_work(external_chat_id).await;
            }
        });

        self.tasks.lock().background_poll = Some(handle);
    }

    fn ensure_background_work_poller(self: &Arc<Self>) {
        let already_running = self
            .tasks
            .lock()
            .background_poll
            .as_ref()
            .is_some_and(|handle| !handle.is_finished());

        if !already_running {
            self.start_background_work_poller();
        }
    }

    fn schedule_reactive_settle(self: &Arc<Self>, expected_epoch: u64, delay_ms: u64) {
        self.cancel_reactive_settle();

        let Some(runtime_handle) = self.resolve_tokio_handle() else {
            return;
        };

        let active = Arc::clone(self);

        let handle = runtime_handle.spawn(async move {
            sleep(Duration::from_millis(delay_ms)).await;

            active.try_settle_reactive_turn(expected_epoch).await;
        });

        self.tasks.lock().reactive_settle = Some(handle);
    }

    async fn try_settle_reactive_turn(self: &Arc<Self>, expected_epoch: u64) {
        let ended_at_ms = now_ms();

        let (settled, next_queued, clear_persisted_handoff_chat) = {
            let mut core = self.core.lock();

            if core.closed
                || core.turn_in_flight
                || !core.waiting_for_background_work
                || core.reactive_activity_epoch != expected_epoch
                || core.has_awaited_background_work()
                || core.publisher.has_in_progress_tool_calls()
                || core.has_pending_interactions()
            {
                return;
            }

            core.waiting_for_background_work = false;

            core.publisher.finish_streaming_blocks();

            let started_at_ms = core.active_turn_started_at_ms.take().unwrap_or(ended_at_ms);
            let duration_ms = ended_at_ms.saturating_sub(started_at_ms);
            let turn = core.publisher.turn_counter();

            core.publisher
                .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));

            let clear_handoff_chat = core.handoff_in_flight.take().map(|_| self.chat_id.clone());
            let turn_plan = core.take_turn_plan_snapshot(TurnOutcome::Completed);

            core.publisher
                .push_item(TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn,
                    status: TurnOutcome::Completed,
                    started_at_ms,
                    ended_at_ms,
                    duration_ms,
                    plan: turn_plan,
                    created_at_ms: ended_at_ms,
                })));

            let next_model_activity = derive_last_model_activity_at_ms(core.publisher.items());

            if let MetricsUpdate::EmitNow(metrics) = core
                .metrics_tracker
                .settle_turn(TurnOutcome::Completed, ended_at_ms)
            {
                core.publisher
                    .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
            }

            core.publisher
                .replace_slot(ViewSlotPatch::LastModelActivityAtMs(next_model_activity));

            core.publisher
                .replace_slot(ViewSlotPatch::Phase(ChatPhase::Ready));

            let popped = core.queue.pop_next();

            core.sync_queue_slots();
            core.publisher.flush();

            (true, popped, clear_handoff_chat)
        };

        if !settled {
            return;
        }

        self.cancel_background_work_poller();
        self.checkpoint_to_storage().await;

        if let Some(chat_id) = clear_persisted_handoff_chat {
            let _ = self
                .db
                .write(move |db| {
                    let patch = ChatRecordPatch {
                        pending_handoff_text: FieldPatch::Clear,
                        ..ChatRecordPatch::default()
                    };

                    db.update_chat(&chat_id, &patch)
                })
                .await;
        }

        if let Some(injector) = self.prompt_injector() {
            injector
                .on_turn_finished(&self.chat_id, &self.workspace_id, TurnOutcome::Completed)
                .await;
        }

        if let Some(item) = next_queued {
            let _ = self.start_queued_item(item);
        }
    }

    async fn finish_turn(
        self: &Arc<Self>,
        result: Result<PromptOutcome, ChatError>,
        started_at_ms: u64,
    ) {
        let ended_at_ms = now_ms();
        let duration_ms = ended_at_ms.saturating_sub(started_at_ms);

        let (next_queued, clear_persisted_handoff_chat, held_for_background, settled_outcome) = {
            let _steers_finished = self.steer_barrier.write().await;

            let mut core = self.core.lock();

            if core.closed {
                return;
            }

            core.turn_in_flight = false;

            core.publisher.finish_streaming_blocks();
            core.cancel_blocking_pending_interactions();

            let turn = core.publisher.turn_counter();
            let was_cancelling = core.publisher.slots().phase == ChatPhase::Cancelling;

            if let Ok(outcome) = &result
                && !matches!(outcome.stop_reason, PromptStopReason::Cancelled)
                && !was_cancelling
                && core.pending_steer.is_none()
                && core.session_policy().awaits_background_work_after_turn
                && core.has_awaited_background_work()
            {
                if let Some(usage) = outcome.usage {
                    core.publisher
                        .replace_slot(ViewSlotPatch::Usage(Some(usage)));
                }

                core.waiting_for_background_work = true;
                core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

                core.sync_metrics_external_wait(ended_at_ms);

                let next_model_activity = derive_last_model_activity_at_ms(core.publisher.items());

                core.publisher
                    .replace_slot(ViewSlotPatch::LastModelActivityAtMs(next_model_activity));

                core.publisher
                    .replace_slot(ViewSlotPatch::Phase(ChatPhase::Prompting));

                core.publisher.flush();

                (None, None, true, None)
            } else {
                core.waiting_for_background_work = false;
                core.active_turn_started_at_ms = None;

                core.publisher
                    .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));

                let (turn_outcome, next_phase, pause_reason) = match result {
                    Ok(outcome) => {
                        if let Some(usage) = outcome.usage {
                            core.publisher
                                .replace_slot(ViewSlotPatch::Usage(Some(usage)));
                        }

                        if matches!(outcome.stop_reason, PromptStopReason::Cancelled)
                            || was_cancelling
                        {
                            (
                                TurnOutcome::Cancelled,
                                ChatPhase::Ready,
                                Some(QueuePauseReason::Cancelled),
                            )
                        } else {
                            (TurnOutcome::Completed, ChatPhase::Ready, None)
                        }
                    }
                    Err(error) => {
                        let is_auth_required = error.code() == DomainErrorCode::AuthRequired;

                        let phase = if is_auth_required {
                            ChatPhase::AuthRequired
                        } else {
                            ChatPhase::Error
                        };

                        let error_message = error.user_message();

                        core.publisher
                            .replace_slot(ViewSlotPatch::LastError(Some(error_message.clone())));

                        let duplicate_assistant_index =
                            core.publisher.items().last().and_then(|last| {
                                if let TranscriptItem::AssistantMessage(msg) = last
                                    && msg.turn == turn
                                    && msg.images.as_ref().is_none_or(Vec::is_empty)
                                    && is_duplicate_error_text(&msg.text, &error_message)
                                {
                                    Some(core.publisher.items().len() - 1)
                                } else {
                                    None
                                }
                            });

                        if is_auth_required {
                            if let Some(index) = duplicate_assistant_index {
                                core.publisher.truncate_from(index);
                            }
                        } else {
                            let notice = TranscriptItem::Notice(Box::new(NoticeItem {
                                id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                                turn,
                                level: NoticeLevel::Error,
                                notice_type: NoticeType::General,
                                message: error_message,
                                created_at_ms: ended_at_ms,
                            }));

                            if let Some(index) = duplicate_assistant_index {
                                core.publisher.replace_item(index, notice);
                            } else {
                                core.publisher.push_item(notice);
                            }
                        }

                        (TurnOutcome::Error, phase, Some(QueuePauseReason::Error))
                    }
                };

                if turn_outcome == TurnOutcome::Cancelled {
                    let only_non_bg = core
                        .session_policy()
                        .cancel_turn_stops_only_non_background_work;

                    core.settle_active_background_work(
                        BackgroundTaskStatus::Stopped,
                        SubagentStatus::Stopped,
                        only_non_bg,
                        ended_at_ms,
                    );
                }

                let clear_handoff_chat = if turn_outcome == TurnOutcome::Completed {
                    core.handoff_in_flight.take().map(|_| self.chat_id.clone())
                } else {
                    if let Some(handoff) = core.handoff_in_flight.take()
                        && core.pending_handoff_text.is_none()
                    {
                        core.pending_handoff_text = Some(handoff);
                    }

                    None
                };

                let turn_plan = core.take_turn_plan_snapshot(turn_outcome);

                core.publisher
                    .push_item(TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                        id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                        turn,
                        status: turn_outcome,
                        started_at_ms,
                        ended_at_ms,
                        duration_ms,
                        plan: turn_plan,
                        created_at_ms: ended_at_ms,
                    })));

                let next_model_activity = derive_last_model_activity_at_ms(core.publisher.items());

                if let MetricsUpdate::EmitNow(metrics) =
                    core.metrics_tracker.settle_turn(turn_outcome, ended_at_ms)
                {
                    core.publisher
                        .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
                }

                core.publisher
                    .replace_slot(ViewSlotPatch::LastModelActivityAtMs(next_model_activity));

                core.publisher
                    .replace_slot(ViewSlotPatch::Phase(next_phase));

                let popped = if let Some(steered) = core.pending_steer.take() {
                    if turn_outcome == TurnOutcome::Error {
                        core.queue.push_front(steered);
                        core.queue.pause(QueuePauseReason::Error);
                        core.sync_queue_slots();
                        core.publisher.flush();

                        None
                    } else {
                        core.sync_queue_slots();
                        core.publisher.flush();

                        Some(steered)
                    }
                } else if let Some(reason) = pause_reason {
                    core.queue.pause(reason);
                    core.sync_queue_slots();
                    core.publisher.flush();

                    None
                } else {
                    let next = core.queue.pop_next();

                    core.sync_queue_slots();
                    core.publisher.flush();

                    next
                };

                (popped, clear_handoff_chat, false, Some(turn_outcome))
            }
        };

        self.checkpoint_to_storage().await;

        if held_for_background {
            self.start_background_work_poller();

            return;
        }

        if let Some(chat_id) = clear_persisted_handoff_chat {
            let _ = self
                .db
                .write(move |db| {
                    let patch = ChatRecordPatch {
                        pending_handoff_text: FieldPatch::Clear,
                        ..ChatRecordPatch::default()
                    };

                    db.update_chat(&chat_id, &patch)
                })
                .await;
        }

        if let Some(outcome) = settled_outcome
            && let Some(injector) = self.prompt_injector()
        {
            injector
                .on_turn_finished(&self.chat_id, &self.workspace_id, outcome)
                .await;
        }

        if let Some(item) = next_queued {
            let _ = self.start_queued_item(item);
        }
    }
}

fn collect_answered_async_questions(items: &[TranscriptItem]) -> HashSet<String> {
    let mut answered = HashSet::new();

    for item in items {
        if let TranscriptItem::UserMessage(user) = item
            && let Some(replies) = parse_async_question_reply_message(&user.text)
        {
            record_answered_async_question_replies(&mut answered, &replies);
        }
    }

    answered
}
