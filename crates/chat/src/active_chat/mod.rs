//! Single-lock live chat session coordinator (`ChatCore` + `ActiveChat`) managing turn lifecycle,
//! reactive settle, view publishing, subagent/background task tracking, and storage checkpointing.

pub use nmd_protocol::chat::{RewindChatOutcome, RewoundPromptDraft};

pub use self::background_tasks::dismiss_superseded_artifact_reviews;

mod background_tasks;
mod checkpoint;
mod config;
mod domain_events;
mod events;
mod external_sync;
mod inline_images;
mod interactions;
mod queue;
mod rewind;
mod status;
mod subagents;
mod supervisor;

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_tokio::spawn_blocking;
use nmd_base::FieldPatch;
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{
    BackgroundTaskId, ChatId, ExternalChatId, ProviderId, SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_chat_core::{
    InitialTranscriptWindow, OUTLINE_PREVIEW_MAX_CHARS, TranscriptStreamKey,
    format_assistant_reply_preview, is_async_question_message_answered,
    parse_async_question_reply_message, record_answered_async_question_id,
    record_answered_async_question_replies,
};
use nmd_protocol::bot::BotSessionMeta;
use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTask, BackgroundTaskStatus, BlobRef, ChatConfigOption, ChatPatch,
    ChatPhase, ChatSnapshot, ConversationOutline, FileReference, NoticeItem, NoticeLevel,
    NoticeType, PlanStep, QueuePauseReason, QueuedPromptItem, SlashCommand, SubagentStatus,
    TranscriptItem, TurnCheckpointRecord, TurnOutcome, TurnStatusItem, UserMessageItem,
    ViewSlotPatch, ViewSlots, derive_last_model_activity_at_ms, settle_turn_plan_steps,
};
use nmd_protocol::provider::ProviderType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::records::{ChatRecord, ChatRecordPatch, StoredSubagentRecord, TranscriptPage};
use parking_lot::Mutex;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock, broadcast, mpsc, oneshot, watch};
use uuid::Uuid;

use self::background_tasks::{
    max_user_message_turn, scan_transcript_indices, settle_pending_artifact_reviews,
    upsert_background_task,
};
use self::config::{
    apply_client_full_access_overlay, config_options_have_native_full_access,
    extract_selected_model_and_thought,
};
use self::domain_events::{
    SessionDomainEvent, emit_domain_event, extract_latest_turn_assistant_text,
};
use self::external_sync::ExternalSyncState;
use self::inline_images::{is_duplicate_error_text, load_prompt_images};
use self::interactions::PendingInteractionStore;
use self::status::{CoreGuard, SessionStatusSnapshot, SupervisorActivityFlags};
use self::supervisor::{SupervisorBoot, SupervisorCmd, SupervisorLocal};
use crate::agent_client::{
    BoxFuture, ClientCapabilities, ClientEvent, ClientSessionPolicy, OwnedProcessTree,
    PromptImagePayload, PromptOutcome, PromptStopReason, PromptSubmission, SharedAgentClient,
    SteerOutcome, is_nameable_prompt_text, normalize_chat_title,
};
use crate::drivers::driver_for_kind;
use crate::error::ChatError;
use crate::host_events::HostEventBus;
use crate::mcp_approvals::McpApprovalStore;
use crate::metrics_tracker::{MetricsUpdate, SessionMetricsTracker, parse_cached_turn_metrics};
use crate::prompt_queue::PromptQueue;
use crate::subagent_coordinator::SubagentCoordinator;
use crate::thought_level_memory::{ModelThoughtLevelMemory, SessionThoughtLevelTracker};
use crate::time::now_ms;
use crate::transcript_reducer::TranscriptReducer;
use crate::view_publisher::ViewPublisherConfig;

const REACTIVE_AFTER_TASK_SETTLE_MS: u64 = 3_500;
const REACTIVE_STREAM_IDLE_SETTLE_MS: u64 = 1_500;
const BACKGROUND_WORK_POLL_INTERVAL_MS: u64 = 1_500;
pub(crate) const MAX_HYDRATED_TRANSCRIPT_ITEMS: usize = 50_000;

pub(crate) fn initial_window_from_page(page: TranscriptPage) -> InitialTranscriptWindow {
    if page.items.is_empty() && !page.has_more_before {
        return InitialTranscriptWindow::Empty;
    }

    let first_seq = page.cursor_start_index();

    if page.has_more_before && first_seq > 0 {
        InitialTranscriptWindow::PersistedTail {
            first_seq,
            total_items: page.total_items,
            items: page.items,
        }
    } else {
        InitialTranscriptWindow::PersistedComplete(page.items)
    }
}

fn initial_window_first_seq(window: &InitialTranscriptWindow) -> usize {
    match window {
        InitialTranscriptWindow::PersistedTail { first_seq, .. } => *first_seq,
        InitialTranscriptWindow::Empty
        | InitialTranscriptWindow::CompleteUnpersisted(_)
        | InitialTranscriptWindow::PersistedComplete(_) => 0,
    }
}

fn initial_window_items_mut(window: &mut InitialTranscriptWindow) -> &mut [TranscriptItem] {
    match window {
        InitialTranscriptWindow::Empty => &mut [],
        InitialTranscriptWindow::CompleteUnpersisted(items)
        | InitialTranscriptWindow::PersistedComplete(items)
        | InitialTranscriptWindow::PersistedTail { items, .. } => items.as_mut_slice(),
    }
}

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
    last_notified_review_artifact: Option<String>,
    summary_dirty: bool,
    pending_domain_events: Vec<SessionDomainEvent>,
    interactions: PendingInteractionStore,
    answered_async_questions: HashSet<String>,
    pending_handoff_text: Option<String>,
    handoff_in_flight: Option<String>,
    turn_checkpoints: BTreeMap<u32, TurnCheckpointRecord>,
    metrics_tracker: SessionMetricsTracker,
    thought_level_tracker: SessionThoughtLevelTracker,
    session_allowed_mcp_servers: HashSet<String>,
    mcp_approvals: Option<Arc<Mutex<McpApprovalStore>>>,
    auto_allow_mcp_in_auto_mode: bool,
    last_mode_id: Option<String>,
    driver_has_native_full_access: bool,
    full_access_active: bool,
    auto_title: String,
    custom_title: Option<String>,
    prompt_injector: Option<Arc<dyn PromptInjector>>,
    in_flight_subagent_loads: HashSet<SubagentId>,
    flush_scheduled: bool,
    tearing_down: bool,
    closed: bool,
}

impl ChatCore {
    pub(super) fn push_domain_event(&mut self, event: SessionDomainEvent) {
        self.pending_domain_events.push(event);
    }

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
            self.summary_dirty = true;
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
            .find(|opt| opt.is_mode())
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
        self.interactions
            .prune_orphaned_async_questions(self.publisher.items())
    }

    fn prune_answered_async_questions(&mut self) -> bool {
        self.interactions
            .prune_answered_async_questions(&self.answered_async_questions)
    }

    fn settle_async_question(&mut self, source: AsyncQuestionSource<'_>) {
        self.answered_async_questions.insert(source.message_id);

        if let Some(request_id) = source.pending_request_id {
            self.interactions
                .questions
                .retain(|entry| entry.prompt.question_request_id != request_id);
            self.sync_pending_slots();
        }
    }

    fn sync_pending_slots(&mut self) {
        let (perms, questions, urls, has_waiting) = self.interactions.slot_snapshots();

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

        self.summary_dirty = true;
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
        self.interactions.cancel_blocking();
        self.sync_pending_slots();
    }

    fn cancel_all_pending_interactions(&mut self) {
        self.interactions.cancel_all();
        self.sync_pending_slots();
    }

    fn has_blocking_pending_interactions(&self) -> bool {
        self.interactions.has_blocking()
    }

    pub(super) fn can_try_native_steer(&self) -> bool {
        self.turn_in_flight
            && self.publisher.slots().phase == ChatPhase::Prompting
            && !self.has_blocking_pending_interactions()
            && self.pending_steer.is_none()
    }

    pub(super) fn abort_background_wait(&mut self) {
        self.waiting_for_background_work = false;
        self.reactive_activity_epoch = self.reactive_activity_epoch.saturating_add(1);
        self.cancel_blocking_pending_interactions();
    }

    pub(super) fn finish_interaction_update(&mut self, now: u64) -> Option<(u64, u64)> {
        self.sync_metrics_external_wait(now);
        self.sync_pending_slots();
        self.publisher.flush();
        self.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
    }

    fn restore_in_flight_handoff(&mut self) {
        if let Some(handoff) = self.handoff_in_flight.take()
            && self.pending_handoff_text.is_none()
        {
            self.pending_handoff_text = Some(handoff);
        }
    }

    pub(super) fn reset_active_turn_for_stop(
        &mut self,
        bg_status: BackgroundTaskStatus,
        subagent_status: SubagentStatus,
        outcome: TurnOutcome,
        now: u64,
    ) {
        self.turn_in_flight = false;
        self.waiting_for_background_work = false;
        self.reactive_activity_epoch = self.reactive_activity_epoch.saturating_add(1);
        self.cancel_all_pending_interactions();
        self.publisher.finish_streaming_blocks();
        self.settle_active_background_work(bg_status, subagent_status, false, now);

        if let MetricsUpdate::EmitNow(metrics) = self.metrics_tracker.settle_turn(outcome, now) {
            self.publisher
                .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
        }
    }

    fn settle_turn_state(
        &mut self,
        turn_outcome: TurnOutcome,
        next_phase: ChatPhase,
        pause_reason: Option<QueuePauseReason>,
        explicit_started_at_ms: Option<u64>,
        ended_at_ms: u64,
        emit_attention: bool,
    ) -> Option<QueuedPromptItem> {
        let started_at_ms = explicit_started_at_ms
            .unwrap_or_else(|| self.active_turn_started_at_ms.take().unwrap_or(ended_at_ms));
        self.active_turn_started_at_ms = None;
        let duration_ms = ended_at_ms.saturating_sub(started_at_ms);
        let turn = self.publisher.turn_counter();
        let assistant_text = extract_latest_turn_assistant_text(self.publisher.items());
        let error_message = (turn_outcome == TurnOutcome::Error)
            .then(|| self.publisher.slots().last_error.clone())
            .flatten();

        self.publisher
            .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));
        let turn_plan = self.take_turn_plan_snapshot(turn_outcome);

        self.publisher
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

        let next_model_activity = derive_last_model_activity_at_ms(self.publisher.items());

        if let MetricsUpdate::EmitNow(metrics) =
            self.metrics_tracker.settle_turn(turn_outcome, ended_at_ms)
        {
            self.publisher
                .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
        }

        self.publisher
            .replace_slot(ViewSlotPatch::LastModelActivityAtMs(next_model_activity));
        self.publisher
            .replace_slot(ViewSlotPatch::Phase(next_phase));
        self.summary_dirty = true;

        self.push_domain_event(SessionDomainEvent::TurnSettled {
            outcome: turn_outcome,
            assistant_text,
            error_message,
            emit_attention,
        });

        let popped = if let Some(steered) = self.pending_steer.take() {
            if turn_outcome == TurnOutcome::Error {
                self.queue.push_front(steered);
                self.queue.pause(QueuePauseReason::Error);
                None
            } else {
                Some(steered)
            }
        } else if let Some(reason) = pause_reason {
            self.queue.pause(reason);
            None
        } else {
            self.queue.pop_next()
        };

        self.sync_queue_slots();
        self.publisher.flush();

        popped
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
            || self.has_blocking_pending_interactions()
            || (self.waiting_for_background_work && self.has_awaited_background_work())
    }

    pub(super) fn should_poll_background_work(&self) -> bool {
        !self.closed
            && ((self.turn_in_flight && self.has_active_background_work())
                || (self.waiting_for_background_work
                    && !self.turn_in_flight
                    && self.has_awaited_background_work()))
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
            || self.has_blocking_pending_interactions()
        {
            return None;
        }

        Some((self.reactive_activity_epoch, delay_ms))
    }

    fn next_reactive_settle_action(&mut self, delay_ms: u64) -> ReactiveSettleAction {
        self.reactive_activity_epoch = self.reactive_activity_epoch.saturating_add(1);

        if self.has_awaited_background_work()
            || self.publisher.has_in_progress_tool_calls()
            || self.has_blocking_pending_interactions()
        {
            ReactiveSettleAction::Cancel
        } else {
            ReactiveSettleAction::Schedule {
                epoch: self.reactive_activity_epoch,
                delay_ms,
            }
        }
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
            self.summary_dirty = true;
            *flush_immediately = true;
        }

        self.next_reactive_settle_action(REACTIVE_STREAM_IDLE_SETTLE_MS)
    }

    fn note_background_work_updated(&mut self) -> ReactiveSettleAction {
        if self.turn_in_flight || !self.waiting_for_background_work {
            return ReactiveSettleAction::None;
        }

        self.next_reactive_settle_action(REACTIVE_AFTER_TASK_SETTLE_MS)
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

        if self.subagents.has_active() {
            let settled_ids: Vec<SubagentId> = self
                .subagents
                .ordered_summaries()
                .into_iter()
                .filter(|summary| {
                    summary.status.is_active()
                        && (!only_non_background_subagents || !summary.is_background)
                })
                .map(|summary| summary.subagent_id)
                .collect();

            self.subagents.settle_active(
                subagent_status,
                only_non_background_subagents,
                now,
                &mut self.publisher,
            );

            if !settled_ids.is_empty() {
                self.summary_dirty = true;

                for subagent_id in settled_ids {
                    self.push_domain_event(SessionDomainEvent::SubagentSettled {
                        subagent_id,
                        status: subagent_status,
                    });
                }
            }
        }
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
        if self.interactions.rebind_subagent(from, to, resolved_label) {
            self.sync_pending_slots();
        }
    }
}

#[derive(Default)]
enum ReactiveSettleAction {
    #[default]
    None,
    Cancel,
    Schedule {
        epoch: u64,
        delay_ms: u64,
    },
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
    pub initial_window: InitialTranscriptWindow,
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
    pub host_events: Option<HostEventBus>,
}

struct TurnActiveGuard {
    flags: Arc<SupervisorActivityFlags>,
}

impl Drop for TurnActiveGuard {
    fn drop(&mut self) {
        self.flags.turn_active.store(false, Ordering::Release);
    }
}

/// Live chat execution host managing one conversation's state machine, streaming patches,
/// pending interactive approvals, prompt queue, and WAL persistence checkpoints.
pub struct ActiveChat {
    chat_id: ChatId,
    workspace_id: WorkspaceId,
    cwd: String,
    bot_session: Option<BotSessionMeta>,
    core: Mutex<ChatCore>,
    status_tx: watch::Sender<SessionStatusSnapshot>,
    status_rx: watch::Receiver<SessionStatusSnapshot>,
    db: Database,
    blobs: Arc<BlobStore>,
    config_mutation_lock: AsyncMutex<()>,
    // Steers may run concurrently, but must commit before this turn's status and queue drain.
    steer_barrier: AsyncRwLock<()>,
    supervisor_tx: mpsc::UnboundedSender<SupervisorCmd>,
    supervisor_boot: Mutex<SupervisorBoot>,
    supervisor_flags: Arc<SupervisorActivityFlags>,
    external_sync: Arc<ExternalSyncState>,
    coalesce_ms: AtomicU64,
    host_events: Option<HostEventBus>,
}

impl ActiveChat {
    /// Synchronously constructs a dormant `ActiveChat` for a brand-new empty local conversation
    /// without issuing any SQLite reads.
    pub fn open_empty(init: ActiveChatInit) -> Arc<Self> {
        Self::build_active_chat(init, Vec::new())
    }

    pub async fn open(init: ActiveChatInit) -> Arc<Self> {
        let chat_id_for_open = init.record.chat_id.clone();

        let stored_subagents = init
            .db
            .read(move |db| {
                Ok(db
                    .list_chat_subagents(&chat_id_for_open)
                    .unwrap_or_default())
            })
            .await
            .unwrap_or_default();

        Self::build_active_chat(init, stored_subagents)
    }

    fn build_active_chat(
        init: ActiveChatInit,
        stored_subagents: Vec<StoredSubagentRecord>,
    ) -> Arc<Self> {
        let ActiveChatInit {
            record,
            mut initial_window,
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
            host_events,
        } = init;
        let first_seq = initial_window_first_seq(&initial_window);
        dismiss_superseded_artifact_reviews(initial_window_items_mut(&mut initial_window));

        let initial_items = initial_window_items_mut(&mut initial_window);
        let max_user_turn = max_user_message_turn(initial_items);
        let mut background_tasks: HashMap<BackgroundTaskId, BackgroundTaskSlot> = HashMap::new();
        let mut artifact_indices = HashMap::new();

        let seeded_plan_artifact = scan_transcript_indices(
            first_seq,
            initial_items,
            &mut background_tasks,
            &mut artifact_indices,
        );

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
                derive_last_model_activity_at_ms(initial_items);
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
        let answered_async_questions = collect_answered_async_questions(initial_items);

        let initial_coalesce_ms = publisher_config.coalesce_ms;

        let last_notified_review_artifact = initial_slots
            .latest_plan_artifact
            .as_ref()
            .filter(|art| art.request_feedback && art.status == ArtifactStatus::AwaitingReview)
            .map(|art| art.artifact_id.clone());

        let publisher = TranscriptReducer::from_initial(
            TranscriptStreamKey::Main(record.chat_id.clone()),
            initial_slots,
            initial_window,
            publisher_config,
        );

        let core_state = ChatCore {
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
            last_notified_review_artifact,
            summary_dirty: false,
            pending_domain_events: Vec::new(),
            interactions: PendingInteractionStore::default(),
            answered_async_questions,
            pending_handoff_text: record.pending_handoff_text.clone(),
            handoff_in_flight: None,
            turn_checkpoints,
            metrics_tracker: SessionMetricsTracker::new(initial_metrics),
            thought_level_tracker,
            session_allowed_mcp_servers: HashSet::new(),
            mcp_approvals,
            auto_allow_mcp_in_auto_mode,
            last_mode_id: record.last_mode_id.clone(),
            driver_has_native_full_access,
            full_access_active,
            auto_title,
            custom_title,
            prompt_injector,
            in_flight_subagent_loads: HashSet::new(),
            flush_scheduled: false,
            tearing_down: false,
            closed: false,
        };

        let initial_status = SessionStatusSnapshot::from_core(&core_state);
        let (status_tx, status_rx) = watch::channel(initial_status);
        let (supervisor_tx, supervisor_rx) = mpsc::unbounded_channel();
        let core = Mutex::new(core_state);

        let bot_session = record.backend_meta.bot_session.clone();

        let active = Arc::new(Self {
            chat_id: record.chat_id,
            workspace_id: record.workspace_id,
            cwd: record.cwd,
            bot_session,
            core,
            status_tx,
            status_rx,
            db,
            blobs,
            config_mutation_lock: AsyncMutex::new(()),
            steer_barrier: AsyncRwLock::new(()),
            supervisor_tx,
            supervisor_boot: Mutex::new(SupervisorBoot::new(TokioHandle::try_current().ok())),
            supervisor_flags: Arc::new(SupervisorActivityFlags::default()),
            external_sync: Arc::new(ExternalSyncState::new()),
            coalesce_ms: AtomicU64::new(initial_coalesce_ms),
            host_events,
        });

        SupervisorBoot::attach_or_spawn(
            &active.supervisor_boot,
            Arc::downgrade(&active),
            supervisor_rx,
        );

        if let Some(rx) = events_rx {
            active.run_on_supervisor(move |local| local.attach_client_stream(rx));
        }

        active
    }

    fn lock_core_mut(&self) -> CoreGuard<'_> {
        CoreGuard::new(
            self.core.lock(),
            &self.status_tx,
            &self.chat_id,
            &self.workspace_id,
            self.host_events.as_ref(),
        )
    }

    pub(super) fn emit_summary_changed(&self) {
        emit_domain_event(
            self.host_events.as_ref(),
            &self.chat_id,
            &self.workspace_id,
            "",
            SessionDomainEvent::SummaryChanged,
        );
    }

    fn send_supervisor(&self, cmd: SupervisorCmd) {
        let _ = SupervisorBoot::ensure_started(&self.supervisor_boot);
        let _ = self.supervisor_tx.send(cmd);
    }

    fn run_on_supervisor(&self, f: impl FnOnce(&mut SupervisorLocal) + Send + 'static) {
        self.send_supervisor(SupervisorCmd::Local(Box::new(f)));
    }

    async fn request_supervisor<R>(
        &self,
        build: impl FnOnce(oneshot::Sender<R>) -> SupervisorCmd,
    ) -> Option<R> {
        let _ = SupervisorBoot::ensure_started(&self.supervisor_boot);
        let (reply_tx, reply_rx) = oneshot::channel();

        if self.supervisor_tx.send(build(reply_tx)).is_err() {
            return None;
        }

        reply_rx.await.ok()
    }

    async fn acquire_persistence_lease(&self) -> Option<oneshot::Sender<()>> {
        self.request_supervisor(|reply| SupervisorCmd::AcquirePersistenceLease { reply })
            .await
    }

    pub fn chat_id(&self) -> ChatId {
        self.chat_id.clone()
    }

    pub fn pending_handoff_text(&self) -> Option<String> {
        self.status_rx.borrow().pending_handoff_text.clone()
    }

    pub fn clear_pending_handoff(&self) {
        self.set_pending_handoff(None);
    }

    pub fn set_pending_handoff(&self, text: Option<String>) {
        let mut core = self.lock_core_mut();
        core.pending_handoff_text = text;
        core.handoff_in_flight = None;
    }

    pub fn last_item_id(&self) -> Option<TranscriptItemId> {
        self.status_rx.borrow().last_item_id.clone()
    }

    pub fn workspace_id(&self) -> WorkspaceId {
        self.workspace_id.clone()
    }

    pub(crate) fn live_client_if_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Option<SharedAgentClient> {
        let snap = self.status_rx.borrow();
        if snap.closed || &snap.provider_id != provider_id {
            return None;
        }
        snap.client.clone()
    }

    /// Estimates backend in-memory heap usage held by this active chat runtime.
    pub fn estimate_memory_bytes(&self) -> usize {
        let opt_cap = |value: &Option<String>| value.as_ref().map_or(0, String::capacity);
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
                    + opt_cap(&task.command)
                    + opt_cap(&task.cwd)
                    + opt_cap(&task.progress)
                    + opt_cap(&task.summary)
                    + opt_cap(&task.error)
                    + opt_cap(&task.output_preview)
                    + opt_cap(&task.output_file)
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
            + opt_cap(&core.custom_title)
            + opt_cap(&core.pending_handoff_text)
            + opt_cap(&core.handoff_in_flight);

        size_of::<Self>()
            + size_of::<ChatCore>()
            + items_bytes
            + bg_tasks_bytes
            + slots_plan_bytes
            + strings
    }

    /// Returns external OS process trees currently attached to this active chat's agent client.
    pub fn process_trees(&self) -> Vec<OwnedProcessTree> {
        let client = self.status_rx.borrow().client.clone();
        client.map_or_else(Vec::new, |client| client.process_trees())
    }

    pub fn provider_id(&self) -> ProviderId {
        self.status_rx.borrow().provider_id.clone()
    }

    pub fn provider_kind(&self) -> ProviderType {
        self.status_rx.borrow().provider_kind
    }

    pub fn cwd(&self) -> String {
        self.cwd.clone()
    }

    pub fn external_chat_id(&self) -> ExternalChatId {
        self.status_rx.borrow().external_chat_id.clone()
    }

    pub fn phase(&self) -> ChatPhase {
        self.status_rx.borrow().phase
    }

    pub fn is_live(&self) -> bool {
        self.status_rx.borrow().is_live
    }

    pub fn is_queue_paused_by_error(&self) -> bool {
        self.status_rx.borrow().is_queue_paused_by_error
    }

    fn mark_phase_error(&self, phase: ChatPhase, message: String) {
        let mut core = self.lock_core_mut();
        let prev_phase = core.publisher.slots().phase;
        core.publisher
            .replace_slot(ViewSlotPatch::LastError(Some(message.clone())));
        core.publisher.replace_slot(ViewSlotPatch::Phase(phase));
        core.summary_dirty = true;

        if phase == ChatPhase::Error && prev_phase != ChatPhase::Error {
            core.push_domain_event(SessionDomainEvent::ErrorEntered {
                message: Some(message),
            });
        }

        core.publisher.flush();
    }

    pub fn mark_auth_required(&self, message: String) {
        self.mark_phase_error(ChatPhase::AuthRequired, message);
    }

    pub fn mark_error(&self, message: String) {
        self.mark_phase_error(ChatPhase::Error, message);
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

    pub fn page_before(&self, before_seq: usize, page_size: usize) -> Option<ChatSnapshot> {
        self.core
            .lock()
            .publisher
            .page_before(before_seq, page_size)
    }

    /// Returns a cloned copy of all transcript items only when the loaded window covers the full
    /// prefix starting at sequence 0. Returns `None` on partial windows so callers read SQLite.
    pub fn full_items_if_complete(&self) -> Option<Vec<TranscriptItem>> {
        let core = self.core.lock();

        core.publisher
            .is_complete_prefix()
            .then(|| core.publisher.items().to_vec())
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

    pub(crate) fn outline_with_window_boundary(
        &self,
    ) -> (usize, Option<String>, ConversationOutline) {
        let core = self.core.lock();
        let first_seq = core.publisher.first_seq();
        let outline = core.publisher.outline();

        let leading_assistant_preview = if first_seq > 0 {
            let items = core.publisher.items();
            let first_user_local = items
                .iter()
                .position(|item| matches!(item, TranscriptItem::UserMessage(_)))
                .unwrap_or(items.len());

            items[..first_user_local]
                .iter()
                .rev()
                .find_map(|item| match item {
                    TranscriptItem::AssistantMessage(msg) => {
                        format_assistant_reply_preview(&msg.text, OUTLINE_PREVIEW_MAX_CHARS)
                    }
                    _ => None,
                })
        } else {
            None
        };

        (first_seq, leading_assistant_preview, outline)
    }

    pub fn recent_user_prompts(&self, limit: usize) -> Vec<String> {
        self.core.lock().publisher.recent_user_prompts(limit)
    }

    pub fn flush_now(&self) -> Option<ChatPatch> {
        self.run_on_supervisor(SupervisorLocal::cancel_flush);
        self.flush_now_inner()
    }

    pub(super) fn flush_now_inner(&self) -> Option<ChatPatch> {
        let mut core = self.lock_core_mut();
        core.flush_scheduled = false;
        core.publisher.flush()
    }

    pub fn sync_provider(
        &self,
        provider_id: ProviderId,
        provider_kind: ProviderType,
        thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    ) {
        let mut core = self.lock_core_mut();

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
        {
            let mut core = self.lock_core_mut();
            core.external_chat_id = external_chat_id;
            core.capabilities = capabilities.clone();
            core.client = Some(client);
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
            core.summary_dirty = true;
            core.publisher.flush();
        }

        self.run_on_supervisor(move |local| local.attach_client_stream(events_rx));
    }

    pub fn apply_session_start_slots(
        &self,
        config_options: Vec<ChatConfigOption>,
        commands: Vec<SlashCommand>,
    ) {
        let mut core = self.lock_core_mut();

        if !config_options.is_empty() {
            core.set_config_options(config_options);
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
            let mut core = self.lock_core_mut();

            if core.closed {
                return false;
            }

            let mut changed = false;

            if let Some(&abs_seq) = core.artifact_indices.get(artifact_id)
                && let Some(TranscriptItem::Artifact(existing)) =
                    core.publisher.get_abs(abs_seq).cloned()
                && existing.status != status
            {
                let mut updated = *existing;
                updated.status = status;
                core.publisher
                    .replace_item(abs_seq, TranscriptItem::Artifact(Box::new(updated)));
                changed = true;
            }

            if let Some(latest) = core.publisher.slots().latest_plan_artifact.clone()
                && latest.artifact_id == artifact_id
                && latest.status != status
            {
                let mut updated = latest;
                updated.status = status;

                if status != ArtifactStatus::AwaitingReview
                    && core.last_notified_review_artifact.as_deref()
                        == Some(updated.artifact_id.as_str())
                {
                    core.last_notified_review_artifact = None;
                }

                core.publisher
                    .replace_slot(ViewSlotPatch::LatestPlanArtifact(Some(updated)));
                core.summary_dirty = true;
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
            let mut core = self.lock_core_mut();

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
        self.cancel_reactive_and_background_timers();

        let (client, external_chat_id, settled_background_wait) = {
            let mut core = self.lock_core_mut();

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
                core.waiting_for_background_work = false;
                core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);
                core.publisher.finish_streaming_blocks();

                core.settle_active_background_work(
                    BackgroundTaskStatus::Stopped,
                    SubagentStatus::Stopped,
                    false,
                    ended_at_ms,
                );

                core.settle_turn_state(
                    TurnOutcome::Cancelled,
                    ChatPhase::Ready,
                    Some(QueuePauseReason::Cancelled),
                    None,
                    ended_at_ms,
                    false,
                );

                (client, core.external_chat_id.clone(), true)
            } else {
                core.publisher
                    .replace_slot(ViewSlotPatch::Phase(ChatPhase::Cancelling));
                core.summary_dirty = true;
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
        self.core.lock().prompt_injector = injector;
    }

    fn prompt_injector(&self) -> Option<Arc<dyn PromptInjector>> {
        self.core.lock().prompt_injector.clone()
    }

    pub fn transcript_item_count(&self) -> usize {
        self.status_rx.borrow().transcript_item_count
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
        let _ = self
            .request_supervisor(|reply| SupervisorCmd::StopActivities { reply })
            .await;

        let client = {
            let mut core = self.lock_core_mut();
            core.tearing_down = true;
            core.closed = mark_closed;

            if let Some(steered) = core.pending_steer.take() {
                core.release_queued_item_reservation(&steered);
            }

            core.reset_active_turn_for_stop(
                BackgroundTaskStatus::Stopped,
                SubagentStatus::Stopped,
                TurnOutcome::Cancelled,
                now_ms(),
            );

            core.restore_in_flight_handoff();
            core.active_turn_started_at_ms = None;
            core.publisher
                .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));
            core.publisher
                .replace_slot(ViewSlotPatch::Phase(final_phase));
            core.summary_dirty = true;
            core.publisher.flush();

            core.client.clone()
        };

        if persist_checkpoint {
            self.checkpoint_to_storage_inner(false, false).await;
        }

        if let Some(client) = client {
            client.close().await;
            if persist_checkpoint {
                self.record_local_external_write_and_followup(false).await;
            }
        }

        let mut core = self.lock_core_mut();
        core.client = None;
        core.tearing_down = false;
    }

    async fn load_prompt_images_async(&self, attachments: Vec<BlobRef>) -> Vec<PromptImagePayload> {
        if attachments.is_empty() {
            return Vec::new();
        }

        // Decode and Base64-encode prompt image blobs off Tokio workers so disk I/O and
        // encoding never stall concurrent UI reads, event pumps, or other sessions.
        let blobs = Arc::clone(&self.blobs);
        spawn_blocking(move || load_prompt_images(&blobs, &attachments))
            .await
            .unwrap_or_default()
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
        self.cancel_reactive_and_background_timers();
        self.set_allow_local_external_watermark_sync(true);
        self.note_local_external_activity();
        let started_at_ms = now_ms();
        let prompt_attachments = attachments.clone();
        let raw_user_text = text.clone();

        let (client, external_chat_id, submission_text, title_prompt, has_active_bg_work) = {
            let mut core = self.lock_core_mut();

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
            core.summary_dirty = true;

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
            self.run_on_supervisor(SupervisorLocal::ensure_background_poller);
        }

        let active = Arc::clone(self);
        self.supervisor_flags
            .turn_active
            .store(true, Ordering::Release);

        let handle = runtime_handle.spawn(async move {
            let _turn_active_guard = TurnActiveGuard {
                flags: Arc::clone(&active.supervisor_flags),
            };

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

            let images = active.load_prompt_images_async(prompt_attachments).await;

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
        self.run_on_supervisor(move |local| local.register_turn_task(handle));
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
            if !core.can_try_native_steer() {
                return Ok(SteerOutcome::Unsupported);
            }

            (
                client,
                core.external_chat_id.clone(),
                core.publisher.turn_counter(),
            )
        };

        let created_at_ms = now_ms();
        let images = self.load_prompt_images_async(attachments.to_vec()).await;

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
                let mut core = self.lock_core_mut();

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

    pub(super) fn schedule_reactive_settle(&self, expected_epoch: u64, delay_ms: u64) {
        self.run_on_supervisor(move |local| {
            local.schedule_reactive_settle(expected_epoch, delay_ms)
        });
    }

    pub(super) fn maybe_schedule_reactive_settle(&self, plan: Option<(u64, u64)>) {
        if let Some((epoch, delay_ms)) = plan {
            self.schedule_reactive_settle(epoch, delay_ms);
        }
    }

    pub(super) fn cancel_reactive_and_background_timers(&self) {
        self.run_on_supervisor(|local| {
            local.cancel_reactive_settle();
            local.cancel_background_poller();
        });
    }

    pub(super) fn next_background_poll_target(
        &self,
    ) -> Option<(SharedAgentClient, ExternalChatId)> {
        let core = self.core.lock();

        if core.should_poll_background_work() {
            core.client
                .clone()
                .map(|client| (client, core.external_chat_id.clone()))
        } else {
            None
        }
    }

    async fn run_post_settle_effects(
        self: &Arc<Self>,
        clear_persisted_handoff: bool,
        settled_outcome: Option<TurnOutcome>,
        next_queued: Option<QueuedPromptItem>,
    ) {
        if clear_persisted_handoff {
            self.persist_chat_patch(ChatRecordPatch {
                pending_handoff_text: FieldPatch::Clear,
                ..ChatRecordPatch::default()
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

    async fn try_settle_reactive_turn(
        self: &Arc<Self>,
        expected_epoch: u64,
        local: &mut SupervisorLocal,
    ) {
        let ended_at_ms = now_ms();

        let (settled, next_queued, clear_persisted_handoff) = {
            let mut core = self.lock_core_mut();

            if core.reactive_activity_epoch != expected_epoch
                || core.reactive_settle_plan(0).is_none()
            {
                return;
            }

            core.waiting_for_background_work = false;
            core.publisher.finish_streaming_blocks();
            let clear_handoff = core.handoff_in_flight.take().is_some();

            let popped = core.settle_turn_state(
                TurnOutcome::Completed,
                ChatPhase::Ready,
                None,
                None,
                ended_at_ms,
                true,
            );

            (true, popped, clear_handoff)
        };

        if !settled {
            return;
        }

        local.cancel_background_poller();
        self.execute_checkpoint_inline(false, true, local).await;

        self.run_post_settle_effects(
            clear_persisted_handoff,
            Some(TurnOutcome::Completed),
            next_queued,
        )
        .await;
    }

    async fn finish_turn(
        self: &Arc<Self>,
        result: Result<PromptOutcome, ChatError>,
        started_at_ms: u64,
    ) {
        let ended_at_ms = now_ms();

        let (next_queued, clear_persisted_handoff, held_for_background, settled_outcome) = {
            let _steers_finished = self.steer_barrier.write().await;
            let mut core = self.lock_core_mut();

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
                core.summary_dirty = true;
                core.publisher.flush();

                (None, false, true, None)
            } else {
                core.waiting_for_background_work = false;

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

                        let duplicate_assistant_seq =
                            core.publisher.items().last().and_then(|last| {
                                if let TranscriptItem::AssistantMessage(msg) = last
                                    && msg.turn == turn
                                    && msg.images.as_ref().is_none_or(Vec::is_empty)
                                    && is_duplicate_error_text(&msg.text, &error_message)
                                {
                                    Some(core.publisher.end_seq().saturating_sub(1))
                                } else {
                                    None
                                }
                            });

                        if is_auth_required {
                            if let Some(abs_seq) = duplicate_assistant_seq {
                                core.publisher.truncate_from_abs(abs_seq);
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

                            if let Some(abs_seq) = duplicate_assistant_seq {
                                core.publisher.replace_item(abs_seq, notice);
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

                let clear_handoff = if turn_outcome == TurnOutcome::Completed {
                    core.handoff_in_flight.take().is_some()
                } else {
                    core.restore_in_flight_handoff();
                    false
                };

                let emit_attention =
                    turn_outcome != TurnOutcome::Cancelled && next_phase != ChatPhase::AuthRequired;

                let popped = core.settle_turn_state(
                    turn_outcome,
                    next_phase,
                    pause_reason,
                    Some(started_at_ms),
                    ended_at_ms,
                    emit_attention,
                );

                (popped, clear_handoff, false, Some(turn_outcome))
            }
        };

        self.checkpoint_to_storage().await;

        if held_for_background {
            self.run_on_supervisor(SupervisorLocal::start_background_poller);
            return;
        }

        self.run_post_settle_effects(clear_persisted_handoff, settled_outcome, next_queued)
            .await;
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
