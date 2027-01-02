//! Thin, lock-free `ChatHandle` (aliased as `ActiveChat`) backed by a single-owner
//! `SessionSupervisor` Tokio actor managing turn lifecycle, view publishing, subagents,
//! interactive prompts, and SQLite checkpointing.

pub use nmd_protocol::chat::{RewindChatOutcome, RewoundPromptDraft};

pub use self::background_tasks::dismiss_superseded_artifact_reviews;
pub use self::status::SessionStatusSnapshot;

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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use nmd_agent_core::harness::HarnessRegistry;
use nmd_agent_core::provider_env::config_options_have_native_full_access;
use nmd_base::FieldUpdate;
use nmd_base::id::{
    BackgroundTaskId, ChatId, ExternalChatId, ProviderId, SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_chat_core::{
    InitialTranscriptWindow, TranscriptStreamKey, parse_user_message_async_question_replies,
    record_answered_async_question_replies,
};
use nmd_protocol::bot::BotSessionMeta;
use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTask, BlobRef, ChatConfigOption, ChatDelta, ChatPhase, ChatSnapshot,
    ConversationOutline, FileReference, RewindScope, SlashCommand, SubagentStopOutcome,
    SubagentStreamEvent, SubagentViewSnapshot, TranscriptItem, TurnOutcome, ViewCursor, ViewSlots,
    derive_last_model_activity_at_ms,
};
use nmd_protocol::provider::ProviderType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::mcp::{McpServerConfig, normalize_mcp_server_key};
use nmd_storage::records::{ChatRecord, StoredSubagentRecord, TranscriptPage};
use parking_lot::Mutex;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use self::background_tasks::{max_user_message_turn, scan_transcript_indices};
use self::config::{
    apply_client_full_access_overlay, extract_selected_model_and_thought,
    harness_full_access_mode_choice,
};
use self::interactions::PendingInteractionStore;
use self::supervisor::{
    CheckpointState, ConfigState, ConnectionState, InteractionState, SessionCmd, SessionSupervisor,
    SubagentState, SupervisorBoot, TurnState,
};
use crate::agent_client::{
    BoxFuture, ClientCapabilities, ClientEvent, OwnedProcessTree, PermissionDecision,
    SharedAgentClient, UrlDecision, normalize_chat_title,
};
use crate::error::ChatError;
use crate::external_sessions::LOCAL_WRITE_SUPPRESSION_MS;
use crate::host_events::HostEventBus;
use crate::mcp_approvals::McpApprovalStore;
use crate::metrics_tracker::{SessionMetricsTracker, parse_cached_turn_metrics};
use crate::prompt_queue::PromptQueue;
use crate::subagent_coordinator::{SubagentCoordinator, SubagentStreamHandle};
use crate::thought_level_memory::{ModelThoughtLevelMemory, SessionThoughtLevelTracker};
use crate::time::now_ms;
use crate::transcript_reducer::TranscriptReducer;
use crate::view_publisher::ViewPublisherConfig;

const REACTIVE_AFTER_TASK_SETTLE_MS: u64 = 3_500;
const REACTIVE_STREAM_IDLE_SETTLE_MS: u64 = 1_500;
const BACKGROUND_WORK_POLL_INTERVAL_MS: u64 = 1_500;
pub(crate) const INITIAL_ACTIVE_WINDOW_ITEMS: usize = 512;
pub(crate) const MAX_LOADED_TRANSCRIPT_ITEMS: usize = 50_000;

/// Alias preserving existing call sites while exposing the lock-free `ChatHandle` name.
pub type ActiveChat = ChatHandle;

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
pub(super) struct BackgroundTaskSlot {
    pub(super) task: Option<BackgroundTask>,
    pub(super) start_index: Option<usize>,
    pub(super) settled_index: Option<usize>,
}

#[derive(Default)]
pub(super) enum ReactiveSettleAction {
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

    /// Invoked when a turn settles so stateful injectors can commit or roll back speculative
    /// delivery state before the next turn runs.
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
    pub harnesses: Arc<HarnessRegistry>,
    pub thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    pub mcp_approvals: Option<Arc<Mutex<McpApprovalStore>>>,
    pub auto_allow_mcp_in_auto_mode: bool,
    pub prompt_injector: Option<Arc<dyn PromptInjector>>,
    pub host_events: Option<HostEventBus>,
}

/// Provider identity and sticky thought-level memory attached atomically with a live client.
pub struct ProviderSyncPayload {
    pub provider_id: ProviderId,
    pub provider_kind: ProviderType,
    pub thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
}

/// Atomic payload attaching a live agent client and updating session metadata in one actor step.
pub struct AttachClientPayload {
    pub external_chat_id: ExternalChatId,
    pub capabilities: ClientCapabilities,
    pub client: SharedAgentClient,
    pub events_rx: mpsc::UnboundedReceiver<ClientEvent>,
    pub provider_sync: Option<ProviderSyncPayload>,
    pub pending_handoff: FieldUpdate<String>,
    pub external_sync_monitoring: Option<bool>,
    pub allow_local_watermark_sync: Option<bool>,
    pub auto_allow_mcp_in_auto_mode: Option<bool>,
    pub config_options: Vec<ChatConfigOption>,
    pub commands: Vec<SlashCommand>,
}

/// Thin lock-free handle to a single-owner `SessionSupervisor` actor managing one conversation.
pub struct ChatHandle {
    chat_id: ChatId,
    workspace_id: WorkspaceId,
    cwd: String,
    bot_session: Option<BotSessionMeta>,
    cmd_tx: mpsc::UnboundedSender<SessionCmd>,
    boot: Mutex<SupervisorBoot>,
    status_rx: watch::Receiver<SessionStatusSnapshot>,
    subagent_events_tx: broadcast::Sender<SubagentStreamEvent>,
    last_local_activity_ms: Arc<AtomicU64>,
    last_attached_ms: Arc<AtomicU64>,
}

impl ChatHandle {
    /// Synchronously constructs a dormant `ChatHandle` for a brand-new empty local conversation
    /// without issuing any SQLite reads.
    pub fn open_empty(init: ActiveChatInit) -> Arc<Self> {
        Self::build_chat_handle(init, Vec::new())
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

        Self::build_chat_handle(init, stored_subagents)
    }

    fn build_chat_handle(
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
            harnesses,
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

        let subagent_events_tx = subagents.events_sender();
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

        let driver_policy = capabilities.session_policy.unwrap_or_else(|| {
            harnesses
                .get(record.provider_type)
                .map(|harness| harness.capabilities().default_session_policy)
                .unwrap_or_default()
        });

        let full_access_value =
            harness_full_access_mode_choice(&harnesses, record.provider_type).value;
        let mut full_access_active = !driver_has_native_full_access
            && driver_policy.supports_client_side_full_access_overlay
            && record.last_mode_id.as_deref() == Some(full_access_value.as_str());

        apply_client_full_access_overlay(
            &mut initial_slots.config_options,
            &mut full_access_active,
            &harnesses,
            record.provider_type,
        );

        if initial_slots.rewind_capabilities.is_none() {
            initial_slots.rewind_capabilities = Some(if client.is_some() {
                capabilities.rewind_capabilities()
            } else {
                harnesses
                    .get(record.provider_type)
                    .map(|harness| harness.capabilities().rewind)
                    .unwrap_or_default()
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

        let last_local_activity_ms = Arc::new(AtomicU64::new(0));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();

        let conn = ConnectionState {
            provider_id: resolved_provider_id,
            provider_kind: record.provider_type,
            external_chat_id: record.external_chat_id.clone(),
            client,
            capabilities,
            closed: false,
            tearing_down: false,
        };

        let turn = TurnState {
            turn_gen: 0,
            active_turn_started_at_ms: None,
            active_turn_correlation_id: None,
            queued_correlation_ids: HashMap::new(),
            turn_plan_updated: false,
            turn_in_flight: false,
            waiting_for_background_work: false,
            reactive_activity_epoch: 0,
            pending_steer: None,
            in_flight_steers: 0,
            pending_turn_finish: None,
            pending_handoff_text: record.pending_handoff_text.clone(),
            handoff_in_flight: None,
            metrics_tracker: SessionMetricsTracker::new(initial_metrics),
            prompt_injector,
        };

        let interaction = InteractionState {
            interactions: PendingInteractionStore::default(),
            answered_async_questions,
            session_allowed_mcp_servers: HashSet::new(),
            mcp_approvals,
            auto_allow_mcp_in_auto_mode,
        };

        let subagent = SubagentState {
            subagents,
            in_flight_subagent_loads: HashSet::new(),
            background_tasks,
            artifact_indices,
        };

        let config = ConfigState {
            thought_level_tracker,
            last_mode_id: record.last_mode_id.clone(),
            driver_has_native_full_access,
            full_access_active,
            auto_title,
            custom_title,
            config_in_flight: false,
            pending_config_cmds: VecDeque::new(),
            pending_turn_dispatch: None,
        };

        let checkpoint = CheckpointState {
            turn_checkpoints,
            pending_bg_checkpoint: None,
            pending_explicit_checkpoint: None,
            in_flight_checkpoints: VecDeque::new(),
            rewinding: false,
            pending_rewind: None,
            last_notified_review_artifact,
            external_sync_monitoring: false,
            allow_local_watermark_sync: true,
        };

        let bot_session = record.backend_meta.bot_session.clone();

        let placeholder_snapshot = SessionStatusSnapshot {
            phase: publisher.slots().phase,
            is_live: conn.client.is_some(),
            closed: false,
            provider_id: conn.provider_id.clone(),
            provider_kind: conn.provider_kind,
            external_chat_id: conn.external_chat_id.clone(),
            capabilities: conn.capabilities.clone(),
            slots: Arc::new(publisher.slots().clone()),
            auto_title: Arc::from(config.auto_title.as_str()),
            custom_title: config.custom_title.as_deref().map(Arc::from),
            latest_assistant_preview: None,
            is_queue_paused_by_error: false,
            transcript_item_count: publisher.total_items(),
            last_item_id: publisher.items().last().map(|item| item.id().clone()),
            pending_handoff_text: turn.pending_handoff_text.clone(),
            client: conn.client.clone(),
            busy_for_external_sync: false,
            turn_active: false,
            reactive_settle_armed: false,
            external_sync_monitoring: false,
            estimated_memory_bytes: 0,
            coalesce_ms: initial_coalesce_ms,
        };
        let (status_tx, status_rx) = watch::channel(placeholder_snapshot);
        let last_attached_ms = Arc::new(AtomicU64::new(now_ms()));

        let supervisor = SessionSupervisor {
            chat_id: record.chat_id.clone(),
            workspace_id: record.workspace_id.clone(),
            cwd: record.cwd.clone(),
            db,
            blobs,
            harnesses,
            host_events,
            status_tx,
            last_local_activity_ms: Arc::clone(&last_local_activity_ms),
            last_attached_ms: Arc::clone(&last_attached_ms),
            coalesce_ms: initial_coalesce_ms,
            conn,
            publisher,
            turn,
            queue: PromptQueue::new(),
            interaction,
            subagent,
            config,
            checkpoint,
            internal_tx,
            internal_rx,
            client_rx: events_rx,
            flush_timer: None,
            reactive_settle_timer: None,
            background_poll_timer: None,
            active_bg_poll: None,
            watermark_followup: None,
            active_turn_handle: None,
            summary_dirty: false,
            pending_domain_events: Vec::new(),
        };

        let initial_status = SessionStatusSnapshot::from_supervisor(&supervisor);
        let _ = supervisor.status_tx.send(initial_status);

        let handle = Arc::new(Self {
            chat_id: record.chat_id,
            workspace_id: record.workspace_id,
            cwd: record.cwd,
            bot_session,
            cmd_tx,
            boot: Mutex::new(SupervisorBoot::new(TokioHandle::try_current().ok())),
            status_rx,
            subagent_events_tx,
            last_local_activity_ms,
            last_attached_ms,
        });

        SupervisorBoot::attach_or_spawn(&handle.boot, supervisor, cmd_rx);

        handle
    }

    fn send_cmd(&self, cmd: SessionCmd) {
        let _ = SupervisorBoot::ensure_started(&self.boot);
        let _ = self.cmd_tx.send(cmd);
    }

    async fn request_cmd<R>(
        &self,
        build: impl FnOnce(oneshot::Sender<R>) -> SessionCmd,
    ) -> Option<R> {
        let _ = SupervisorBoot::ensure_started(&self.boot);
        let (reply_tx, reply_rx) = oneshot::channel();

        if self.cmd_tx.send(build(reply_tx)).is_err() {
            return None;
        }

        reply_rx.await.ok()
    }

    async fn request_result<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, ChatError>>) -> SessionCmd,
    ) -> Result<T, ChatError> {
        self.request_cmd(build)
            .await
            .unwrap_or_else(|| Err(ChatError::not_ready("Chat session is closed")))
    }

    pub(crate) fn set_tokio_handle(&self, handle: Option<TokioHandle>) {
        if let Some(handle) = handle {
            SupervisorBoot::set_handle(&self.boot, handle);
        }
    }

    // -------------------------------------------------------------------------
    // Lock-free O(1) reads
    // -------------------------------------------------------------------------

    pub fn chat_id(&self) -> ChatId {
        self.chat_id.clone()
    }

    pub fn workspace_id(&self) -> WorkspaceId {
        self.workspace_id.clone()
    }

    pub fn cwd(&self) -> String {
        self.cwd.clone()
    }

    pub fn bot_session(&self) -> Option<&BotSessionMeta> {
        self.bot_session.as_ref()
    }

    pub fn status_snapshot(&self) -> SessionStatusSnapshot {
        self.status_rx.borrow().clone()
    }

    pub fn subscribe_status(&self) -> watch::Receiver<SessionStatusSnapshot> {
        self.status_rx.clone()
    }

    pub fn subscribe_subagent_events(&self) -> broadcast::Receiver<SubagentStreamEvent> {
        self.subagent_events_tx.subscribe()
    }

    pub fn provider_id(&self) -> ProviderId {
        self.status_rx.borrow().provider_id.clone()
    }

    pub fn provider_kind(&self) -> ProviderType {
        self.status_rx.borrow().provider_kind
    }

    pub fn external_chat_id(&self) -> ExternalChatId {
        self.status_rx.borrow().external_chat_id.clone()
    }

    pub fn capabilities(&self) -> ClientCapabilities {
        self.status_rx.borrow().capabilities.clone()
    }

    pub fn phase(&self) -> ChatPhase {
        self.status_rx.borrow().phase
    }

    pub fn is_live(&self) -> bool {
        self.status_rx.borrow().is_live
    }

    pub fn is_closed(&self) -> bool {
        self.status_rx.borrow().closed
    }

    pub(crate) fn last_attached_ms(&self) -> u64 {
        self.last_attached_ms.load(Ordering::Acquire)
    }

    pub fn is_queue_paused_by_error(&self) -> bool {
        self.status_rx.borrow().is_queue_paused_by_error
    }

    pub fn transcript_item_count(&self) -> usize {
        self.status_rx.borrow().transcript_item_count
    }

    pub fn last_item_id(&self) -> Option<TranscriptItemId> {
        self.status_rx.borrow().last_item_id.clone()
    }

    pub fn pending_handoff_text(&self) -> Option<String> {
        self.status_rx.borrow().pending_handoff_text.clone()
    }

    pub fn slots(&self) -> ViewSlots {
        (*self.status_rx.borrow().slots).clone()
    }

    pub fn slots_arc(&self) -> Arc<ViewSlots> {
        Arc::clone(&self.status_rx.borrow().slots)
    }

    pub fn config_options(&self) -> Vec<ChatConfigOption> {
        self.status_rx.borrow().slots.config_options.clone()
    }

    pub fn latest_assistant_preview(&self) -> Option<Arc<str>> {
        self.status_rx.borrow().latest_assistant_preview.clone()
    }

    pub fn estimate_memory_bytes(&self) -> usize {
        self.status_rx.borrow().estimated_memory_bytes
    }

    pub fn process_trees(&self) -> Vec<OwnedProcessTree> {
        let client = self.status_rx.borrow().client.clone();
        client.map_or_else(Vec::new, |client| client.process_trees())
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

    pub fn note_local_external_activity(&self) {
        self.last_local_activity_ms
            .store(now_ms(), Ordering::Relaxed);
    }

    /// Returns `true` while this live chat is actively running, settling background work, or
    /// within the short post-write suppression window so local harness disk writes do not look
    /// like external edits.
    pub fn is_likely_local_external_write(&self, check_now_ms: u64) -> bool {
        let last_activity = self.last_local_activity_ms.load(Ordering::Relaxed);

        if last_activity > 0
            && check_now_ms.saturating_sub(last_activity) <= LOCAL_WRITE_SUPPRESSION_MS
        {
            return true;
        }

        let snap = self.status_rx.borrow();
        snap.busy_for_external_sync || snap.turn_active || snap.reactive_settle_armed
    }

    // -------------------------------------------------------------------------
    // Fire-and-forget commands
    // -------------------------------------------------------------------------

    pub fn set_coalesce_ms(&self, coalesce_ms: u64) {
        self.send_cmd(SessionCmd::SetCoalesceMs(coalesce_ms));
    }

    /// Asks the running supervisor to drop its patch broadcast ring buffer when no subscriber is
    /// attached, without waking an unstarted supervisor.
    pub fn release_idle_broadcast(&self) {
        let _ = self.cmd_tx.send(SessionCmd::ReleaseIdleBroadcast);
    }

    pub fn set_prompt_injector(&self, injector: Option<Arc<dyn PromptInjector>>) {
        self.send_cmd(SessionCmd::SetPromptInjector(injector));
    }

    pub fn set_pending_handoff(&self, text: Option<String>) {
        self.send_cmd(SessionCmd::SetPendingHandoff(text));
    }

    pub fn clear_pending_handoff(&self) {
        self.set_pending_handoff(None);
    }

    pub fn mark_auth_required(&self, message: String) {
        self.send_cmd(SessionCmd::MarkPhaseError {
            phase: ChatPhase::AuthRequired,
            message,
        });
    }

    pub fn mark_error(&self, message: String) {
        self.send_cmd(SessionCmd::MarkPhaseError {
            phase: ChatPhase::Error,
            message,
        });
    }

    pub fn sync_provider(
        &self,
        provider_id: ProviderId,
        provider_kind: ProviderType,
        thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    ) {
        self.send_cmd(SessionCmd::SyncProvider {
            provider_id,
            provider_kind,
            thought_level_memory,
        });
    }

    pub fn set_allow_local_external_watermark_sync(&self, allow: bool) {
        self.send_cmd(SessionCmd::SetAllowLocalExternalWatermarkSync(allow));
    }

    pub fn set_external_sync_monitoring_enabled(&self, enabled: bool) {
        self.send_cmd(SessionCmd::SetExternalSyncMonitoringEnabled(enabled));
    }

    pub fn pause_queue(&self) {
        self.send_cmd(SessionCmd::PauseQueue);
    }

    pub fn clear_queue(&self) {
        self.send_cmd(SessionCmd::ClearQueue);
    }

    pub fn revoke_session_mcp_server(&self, server_name: &str) {
        let Some(key) = normalize_mcp_server_key(server_name) else {
            return;
        };

        self.send_cmd(SessionCmd::RevokeSessionMcpServer(key));
    }

    pub fn clear_session_mcp_servers(&self) {
        self.send_cmd(SessionCmd::ClearSessionMcpServers);
    }

    pub fn set_auto_allow_mcp_in_auto_mode(&self, enabled: bool) {
        self.send_cmd(SessionCmd::SetAutoAllowMcpInAutoMode(enabled));
    }

    pub fn auto_approve_allowed_mcp_permissions(&self) {
        self.send_cmd(SessionCmd::AutoApproveAllowedMcpPermissions);
    }

    pub(crate) fn clear_session_sticky_thought_level(&self, model_slug: &str) {
        self.send_cmd(SessionCmd::ClearSessionStickyThoughtLevel(
            model_slug.to_owned(),
        ));
    }

    pub(crate) fn clear_all_session_sticky_thought_levels(&self) {
        self.send_cmd(SessionCmd::ClearAllSessionStickyThoughtLevels);
    }

    /// Computes the resulting effective display title synchronously from the lock-free status
    /// snapshot while queuing the title update and live harness rename onto `SessionSupervisor`.
    pub fn apply_custom_title(&self, custom_title: Option<&str>) -> String {
        let normalized = custom_title
            .map(normalize_chat_title)
            .filter(|value| !value.is_empty());
        let effective = normalized
            .clone()
            .unwrap_or_else(|| self.status_rx.borrow().auto_title.to_string());

        self.send_cmd(SessionCmd::ApplyCustomTitle {
            custom_title: normalized,
            reply: None,
        });

        effective
    }

    pub async fn apply_custom_title_and_sync(&self, custom_title: Option<&str>) -> String {
        let normalized = custom_title
            .map(normalize_chat_title)
            .filter(|value| !value.is_empty());
        let fallback = normalized
            .clone()
            .unwrap_or_else(|| self.status_rx.borrow().auto_title.to_string());

        self.request_cmd(|reply| SessionCmd::ApplyCustomTitle {
            custom_title: normalized,
            reply: Some(reply),
        })
        .await
        .unwrap_or(fallback)
    }

    // -------------------------------------------------------------------------
    // Async queries
    // -------------------------------------------------------------------------

    pub async fn attach(
        &self,
        page_size: Option<usize>,
    ) -> (ChatSnapshot, broadcast::Receiver<ChatDelta>) {
        self.request_cmd(|reply| SessionCmd::Attach { page_size, reply })
            .await
            .unwrap_or_else(|| {
                let (_, rx) = broadcast::channel(1);
                (self.fallback_closed_snapshot(), rx)
            })
    }

    /// Attaches to the active chat only while it remains open, returning `None` if it was closed
    /// or evicted concurrently so callers can reload cleanly from SQLite.
    pub(crate) async fn try_attach(
        &self,
        page_size: Option<usize>,
    ) -> Option<(ChatSnapshot, broadcast::Receiver<ChatDelta>)> {
        self.request_cmd(|reply| SessionCmd::TryAttach { page_size, reply })
            .await
            .flatten()
    }

    /// Atomically closes this session if it is an idle dormant handle with zero subscribers,
    /// zero pending persistence, and no recent activity.
    pub(crate) async fn try_close_if_idle_dormant(
        &self,
        min_idle_ms: u64,
        check_now_ms: u64,
    ) -> bool {
        self.request_cmd(|reply| SessionCmd::TryCloseIfIdleDormant {
            min_idle_ms,
            check_now_ms,
            reply,
        })
        .await
        .unwrap_or(false)
    }

    /// Atomically returns catchup patches since `from_revision`, the current revision, and a
    /// live patch receiver inside one actor step so no intermediate patch can be missed.
    pub async fn attach_since(
        &self,
        from_revision: u64,
    ) -> Option<(Vec<ChatDelta>, u64, broadcast::Receiver<ChatDelta>)> {
        self.request_cmd(|reply| SessionCmd::AttachSince {
            from_revision,
            reply,
        })
        .await
        .flatten()
    }

    pub async fn snapshot(&self, page_size: Option<usize>) -> ChatSnapshot {
        self.request_cmd(|reply| SessionCmd::Snapshot { page_size, reply })
            .await
            .unwrap_or_else(|| self.fallback_closed_snapshot())
    }

    pub async fn page_before(&self, before_seq: usize, page_size: usize) -> Option<ChatSnapshot> {
        self.request_cmd(|reply| SessionCmd::PageBefore {
            before_seq,
            page_size,
            reply,
        })
        .await
        .flatten()
    }

    /// Returns a cloned copy of all transcript items only when the loaded window covers the full
    /// prefix starting at sequence 0. Returns `None` on partial windows so callers read SQLite.
    pub async fn full_items_if_complete(&self) -> Option<Vec<TranscriptItem>> {
        self.request_cmd(|reply| SessionCmd::FullItemsIfComplete { reply })
            .await
            .flatten()
    }

    pub async fn deltas_since(&self, from_revision: u64) -> Option<Vec<ChatDelta>> {
        self.request_cmd(|reply| SessionCmd::PatchesSince {
            from_revision,
            reply,
        })
        .await
        .flatten()
    }

    pub async fn outline(&self) -> ConversationOutline {
        self.request_cmd(|reply| SessionCmd::Outline { reply })
            .await
            .unwrap_or_else(|| ConversationOutline {
                chat_id: self.chat_id.clone(),
                total_items: 0,
                entries: Vec::new(),
                has_more: false,
            })
    }

    pub(crate) async fn outline_with_window_boundary(
        &self,
    ) -> (usize, Option<String>, ConversationOutline) {
        self.request_cmd(|reply| SessionCmd::OutlineWithWindowBoundary { reply })
            .await
            .unwrap_or_else(|| {
                (
                    0,
                    None,
                    ConversationOutline {
                        chat_id: self.chat_id.clone(),
                        total_items: 0,
                        entries: Vec::new(),
                        has_more: false,
                    },
                )
            })
    }

    pub async fn recent_user_prompts(&self, limit: usize) -> Vec<String> {
        self.request_cmd(|reply| SessionCmd::RecentUserPrompts { limit, reply })
            .await
            .unwrap_or_default()
    }

    pub async fn flush_now(&self) -> Option<ChatDelta> {
        self.request_cmd(|reply| SessionCmd::FlushNow { reply })
            .await
            .flatten()
    }

    #[cfg(test)]
    async fn drain_pending_events(&self) {
        let _ = self
            .request_cmd(|reply| SessionCmd::DrainEvents { reply })
            .await;
    }

    fn fallback_closed_snapshot(&self) -> ChatSnapshot {
        let slots = (*self.status_rx.borrow().slots).clone();

        ChatSnapshot {
            chat_id: self.chat_id.clone(),
            cursor: ViewCursor {
                revision: 0,
                start_index: 0,
                end_index: 0,
                total_items: 0,
            },
            items: Vec::new(),
            slots,
        }
    }

    // -------------------------------------------------------------------------
    // Async mutations & RPCs
    // -------------------------------------------------------------------------

    pub async fn attach_client(
        &self,
        external_chat_id: ExternalChatId,
        capabilities: ClientCapabilities,
        client: SharedAgentClient,
        events_rx: mpsc::UnboundedReceiver<ClientEvent>,
    ) {
        self.attach_client_with_payload(AttachClientPayload {
            external_chat_id,
            capabilities,
            client,
            events_rx,
            provider_sync: None,
            pending_handoff: FieldUpdate::Unchanged,
            external_sync_monitoring: None,
            allow_local_watermark_sync: None,
            auto_allow_mcp_in_auto_mode: None,
            config_options: Vec::new(),
            commands: Vec::new(),
        })
        .await;
    }

    pub async fn attach_client_with_payload(&self, payload: AttachClientPayload) {
        let _ = self
            .request_cmd(|reply| SessionCmd::AttachClient {
                payload: Box::new(payload),
                reply,
            })
            .await;
    }

    pub async fn apply_session_start_slots(
        &self,
        config_options: Vec<ChatConfigOption>,
        commands: Vec<SlashCommand>,
    ) {
        let _ = self
            .request_cmd(|reply| SessionCmd::ApplySessionStartSlots {
                config_options,
                commands,
                reply,
            })
            .await;
    }

    pub async fn set_artifact_status(&self, artifact_id: &str, status: ArtifactStatus) -> bool {
        self.request_cmd(|reply| SessionCmd::SetArtifactStatus {
            artifact_id: artifact_id.to_owned(),
            status,
            reply,
        })
        .await
        .unwrap_or(false)
    }

    /// Submits a prompt immediately if idle/ready, or queues it when a turn is already active.
    pub async fn submit_prompt(
        &self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), ChatError> {
        self.submit_prompt_with_correlation(text, attachments, references, None)
            .await
    }

    /// Submits a prompt with an optional correlation token echoed on `HostEvent::TurnSettled`
    /// when this specific turn settles, even if queued behind an already-running turn.
    pub async fn submit_prompt_with_correlation(
        &self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        correlation_id: Option<String>,
    ) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::SubmitPrompt {
            text,
            attachments,
            references,
            correlation_id,
            reply,
        })
        .await
    }

    /// Appends a completed local assistant message (such as a direct pipeline summary or alert)
    /// to this chat's live transcript and persists a checkpoint to SQLite without invoking an LLM.
    pub async fn append_local_assistant_message(&self, text: String) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::AppendLocalAssistantMessage { text, reply })
            .await
    }

    pub async fn cancel_turn(&self) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::CancelTurn { reply })
            .await
    }

    pub async fn remove_queued_prompt(&self, id: &str) -> bool {
        self.request_cmd(|reply| SessionCmd::RemoveQueuedPrompt {
            id: id.to_owned(),
            reply,
        })
        .await
        .unwrap_or(false)
    }

    pub async fn set_queued_prompt_editing(
        &self,
        id: &str,
        editing: bool,
    ) -> Result<bool, ChatError> {
        self.request_result(|reply| SessionCmd::SetQueuedPromptEditing {
            id: id.to_owned(),
            editing,
            reply,
        })
        .await
    }

    pub async fn clear_queued_prompt_editing(&self) -> Result<bool, ChatError> {
        self.request_result(|reply| SessionCmd::ClearQueuedPromptEditing { reply })
            .await
    }

    pub async fn update_queued_prompt(
        &self,
        id: &str,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<bool, ChatError> {
        self.request_result(|reply| SessionCmd::UpdateQueuedPrompt {
            id: id.to_owned(),
            text,
            attachments,
            references,
            reply,
        })
        .await
    }

    pub async fn move_queued_prompt(&self, id: &str, delta: isize) -> bool {
        self.request_cmd(|reply| SessionCmd::MoveQueuedPrompt {
            id: id.to_owned(),
            delta,
            reply,
        })
        .await
        .unwrap_or(false)
    }

    pub async fn resume_queue(&self) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::ResumeQueue { reply })
            .await
    }

    pub async fn steer_queued_prompt(&self, id: &str) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::SteerQueuedPrompt {
            id: id.to_owned(),
            reply,
        })
        .await
    }

    pub async fn steer_prompt(
        &self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::SteerPrompt {
            text,
            attachments,
            references,
            reply,
        })
        .await
    }

    pub async fn set_mode(&self, mode_id: String) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::SetMode { mode_id, reply })
            .await
    }

    pub async fn set_config_option(
        &self,
        config_id: String,
        value: String,
    ) -> Result<(), ChatError> {
        self.set_config_option_with_options(config_id, value, true, true)
            .await
    }

    pub async fn set_config_option_with_options(
        &self,
        config_id: String,
        value: String,
        record_manual: bool,
        sync_thought_on_model_switch: bool,
    ) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::SetConfigOption {
            config_id,
            value,
            record_manual,
            sync_thought_on_model_switch,
            reply,
        })
        .await
    }

    pub async fn record_matched_thought_level(&self, value: String, record_manual: bool) {
        let _ = self
            .request_cmd(|reply| SessionCmd::RecordMatchedThoughtLevel {
                value,
                record_manual,
                reply,
            })
            .await;
    }

    pub async fn respond_permission(
        &self,
        permission_request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::RespondPermission {
            permission_request_id: permission_request_id.to_owned(),
            decision,
            reply,
        })
        .await
    }

    pub async fn reopen_async_question(&self, message_id: &str) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::ReopenAsyncQuestion {
            message_id: message_id.to_owned(),
            reply,
        })
        .await
    }

    pub async fn respond_url(
        &self,
        elicitation_request_id: &str,
        decision: UrlDecision,
    ) -> Result<(), ChatError> {
        self.request_result(|reply| SessionCmd::RespondUrl {
            elicitation_request_id: elicitation_request_id.to_owned(),
            decision,
            reply,
        })
        .await
    }

    pub async fn rewind_to_turn(
        &self,
        target_turn: u32,
        scope: RewindScope,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<RewindChatOutcome, ChatError> {
        self.request_result(|reply| SessionCmd::RewindToTurn {
            target_turn,
            scope,
            additional_dirs,
            mcp_servers,
            reply,
        })
        .await
    }

    pub async fn open_subagent(
        &self,
        subagent_id: &SubagentId,
        page_size: Option<usize>,
    ) -> Option<(SubagentViewSnapshot, SubagentStreamHandle, bool)> {
        self.request_cmd(|reply| SessionCmd::OpenSubagent {
            subagent_id: subagent_id.clone(),
            page_size,
            reply,
        })
        .await
        .flatten()
    }

    pub async fn load_subagent_page(
        &self,
        subagent_id: &SubagentId,
        before_index: usize,
        page_size: usize,
    ) -> Option<ChatSnapshot> {
        self.request_cmd(|reply| SessionCmd::LoadSubagentPage {
            subagent_id: subagent_id.clone(),
            before_index,
            page_size,
            reply,
        })
        .await
        .flatten()
    }

    pub async fn stop_subagent(
        &self,
        subagent_id: SubagentId,
    ) -> Result<SubagentStopOutcome, ChatError> {
        self.request_result(|reply| SessionCmd::StopSubagent { subagent_id, reply })
            .await
    }

    pub async fn stop_background_task(
        &self,
        task_id: BackgroundTaskId,
    ) -> Result<SubagentStopOutcome, ChatError> {
        self.request_result(|reply| SessionCmd::StopBackgroundTask { task_id, reply })
            .await
    }

    pub async fn checkpoint_to_storage(&self) {
        let _ = self
            .request_cmd(|reply| SessionCmd::CheckpointNow {
                skip_if_closed: false,
                schedule_followup: true,
                reply,
            })
            .await;
    }

    pub async fn record_local_external_write_and_followup(&self, force_enable_sync: bool) {
        let _ = self
            .request_cmd(|reply| SessionCmd::RecordLocalExternalWrite {
                force_enable_sync,
                reply,
            })
            .await;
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
        let client = self
            .request_cmd(|reply| SessionCmd::BeginTeardown {
                final_phase,
                mark_closed,
                persist_checkpoint,
                reply,
            })
            .await
            .flatten();

        if let Some(client) = client {
            client.close().await;

            if persist_checkpoint {
                self.record_local_external_write_and_followup(false).await;
            }
        }

        let _ = self
            .request_cmd(|reply| SessionCmd::FinishTeardown { reply })
            .await;
    }

    #[cfg(test)]
    async fn with_supervisor_for_test<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut SessionSupervisor) -> R + Send + 'static,
    ) -> R {
        let (res_tx, res_rx) = oneshot::channel();

        let _ = self
            .request_cmd(|reply| SessionCmd::TestHook {
                op: Box::new(move |sup| {
                    let _ = res_tx.send(f(sup));
                }),
                reply,
            })
            .await;

        res_rx.await.expect("test hook result")
    }
}

pub(super) fn collect_answered_async_questions(items: &[TranscriptItem]) -> HashSet<String> {
    let mut answered = HashSet::new();

    for item in items {
        if let TranscriptItem::UserMessage(user) = item
            && let Some(replies) = parse_user_message_async_question_replies(user)
        {
            record_answered_async_question_replies(&mut answered, &replies);
        }
    }

    answered
}
