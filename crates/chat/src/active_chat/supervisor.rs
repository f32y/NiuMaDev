//! Single-owner Tokio supervisor actor managing all live session state, agent event pumping,
//! timers, non-blocking RPC orchestration, and serialized SQLite checkpoints in one `select!` loop.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::{Future, pending};
use std::mem;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nmd_agent_core::harness::HarnessRegistry;
use nmd_base::FieldUpdate;
use nmd_base::id::{
    BackgroundTaskId, ChatId, ExternalChatId, ProviderId, SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_chat_core::{
    OUTLINE_PREVIEW_MAX_CHARS, PersistencePlan, format_assistant_reply_preview,
    is_async_question_message_answered, record_answered_async_question_id,
};
use nmd_protocol::chat::{
    ArtifactStatus, AssistantMessageItem, AsyncQuestionAnswer, BackgroundTask,
    BackgroundTaskStatus, BlobRef, ChatConfigOption, ChatDelta, ChatPhase, ChatSnapshot,
    ConversationOutline, FileReference, PlanStep, QueuePauseReason, QueuedPromptItem, RewindScope,
    SlashCommand, SubagentStatus, SubagentStopOutcome, SubagentViewSnapshot, TranscriptItem,
    TurnCheckpointRecord, TurnOutcome, TurnStatusItem, ViewSlotDelta,
    derive_last_model_activity_at_ms, settle_turn_plan_steps,
};
use nmd_protocol::provider::ProviderType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::records::ChatRecordUpdate;
use parking_lot::Mutex;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Sleep, sleep};
use uuid::Uuid;

use crate::active_chat::background_tasks::upsert_background_task;
use crate::active_chat::config::{
    ConfigStep1Outcome, ConfigThoughtSyncOutcome, extract_selected_model_and_thought,
};
use crate::active_chat::domain_events::{
    SessionDomainEvent, emit_domain_event, extract_latest_turn_assistant_text,
};
use crate::active_chat::external_sync::{WatermarkFollowup, WatermarkStage};
use crate::active_chat::interactions::{PendingInteractionStore, QuestionBeginOutcome};
use crate::active_chat::queue::SteerRpcContext;
use crate::active_chat::rewind::{
    RewindBoundaryOutcome, RewindLookupOutcome, RewindPersistOutcome, RewindRpcOutcome,
};
use crate::active_chat::status::SessionStatusSnapshot;
use crate::active_chat::subagents::{StopWorkItemKind, SubagentHistoryLoadContext};
use crate::active_chat::{
    AttachClientPayload, BACKGROUND_WORK_POLL_INTERVAL_MS, BackgroundTaskSlot, PromptInjector,
    ProviderSyncPayload, REACTIVE_AFTER_TASK_SETTLE_MS, REACTIVE_STREAM_IDLE_SETTLE_MS,
    ReactiveSettleAction, RewindChatOutcome, collect_answered_async_questions,
};
use crate::agent_client::{
    BoxFuture, ClientCapabilities, ClientEvent, ClientSessionPolicy, LoadedSubagentHistory,
    PermissionDecision, PromptOutcome, QuestionDecision, SharedAgentClient, SteerOutcome,
    UrlDecision,
};
use crate::error::ChatError;
use crate::host_events::HostEventBus;
use crate::mcp_approvals::McpApprovalStore;
use crate::metrics_tracker::{MetricsUpdate, SessionMetricsTracker};
use crate::prompt_queue::PromptQueue;
use crate::subagent_coordinator::{
    FailedSubagentPersist, SubagentCoordinator, SubagentStreamHandle, SubagentWindowReload,
};
use crate::thought_level_memory::{ModelThoughtLevelMemory, SessionThoughtLevelTracker};
use crate::time::now_ms;
use crate::transcript_reducer::TranscriptReducer;

pub(super) type AttachSinceResult = (Vec<ChatDelta>, u64, broadcast::Receiver<ChatDelta>);

pub(super) struct ConnectionState {
    pub(super) provider_id: ProviderId,
    pub(super) provider_kind: ProviderType,
    pub(super) external_chat_id: ExternalChatId,
    pub(super) client: Option<SharedAgentClient>,
    pub(super) capabilities: ClientCapabilities,
    pub(super) closed: bool,
    pub(super) tearing_down: bool,
}

pub(super) struct PendingTurnFinish {
    pub(super) turn_gen: u64,
    pub(super) result: Result<PromptOutcome, ChatError>,
    pub(super) started_at_ms: u64,
}

pub(super) struct PendingTurnDispatch {
    pub(super) turn_gen: u64,
    pub(super) client: SharedAgentClient,
    pub(super) external_chat_id: ExternalChatId,
    pub(super) raw_user_text: String,
    pub(super) submission_text: String,
    pub(super) attachments: Vec<BlobRef>,
    pub(super) references: Vec<FileReference>,
    pub(super) title_prompt: Option<String>,
    pub(super) async_question_replies: Option<Vec<AsyncQuestionAnswer>>,
    pub(super) started_at_ms: u64,
    pub(super) prompt_injector: Option<Arc<dyn PromptInjector>>,
}

pub(super) struct TurnState {
    pub(super) turn_gen: u64,
    pub(super) active_turn_started_at_ms: Option<u64>,
    pub(super) active_turn_correlation_id: Option<String>,
    pub(super) queued_correlation_ids: HashMap<String, String>,
    pub(super) turn_plan_updated: bool,
    pub(super) turn_in_flight: bool,
    pub(super) waiting_for_background_work: bool,
    pub(super) reactive_activity_epoch: u64,
    pub(super) pending_steer: Option<QueuedPromptItem>,
    pub(super) in_flight_steers: usize,
    pub(super) pending_turn_finish: Option<PendingTurnFinish>,
    pub(super) pending_handoff_text: Option<String>,
    pub(super) handoff_in_flight: Option<String>,
    pub(super) metrics_tracker: SessionMetricsTracker,
    pub(super) prompt_injector: Option<Arc<dyn PromptInjector>>,
}

pub(super) enum SettleInteractionPolicy {
    CancelBlocking,
    CancelAll,
}

pub(super) enum SettleBackgroundWorkPolicy {
    Keep,
    Settle {
        bg_status: BackgroundTaskStatus,
        subagent_status: SubagentStatus,
        only_non_background_subagents: bool,
    },
}

pub(super) enum SettleQueuePolicy {
    DrainOrPause(Option<QueuePauseReason>),
    PauseRequeueSteer(QueuePauseReason),
    DiscardPendingSteer,
}

pub(super) enum SettleDomainEventPolicy {
    None,
    TurnSettled { emit_attention: bool },
    ErrorEntered { message: Option<String> },
}

pub(super) enum SettleCheckpointPolicy {
    None,
    Explicit { schedule_followup: bool },
}

pub(super) struct SettleTurnPolicy {
    pub(super) target_phase: Option<ChatPhase>,
    pub(super) interactions: SettleInteractionPolicy,
    pub(super) background_work: SettleBackgroundWorkPolicy,
    pub(super) abort_in_flight_tasks: bool,
    pub(super) bump_turn_gen: bool,
    pub(super) clear_client: bool,
    pub(super) push_turn_status: bool,
    pub(super) explicit_started_at_ms: Option<u64>,
    pub(super) ended_at_ms: u64,
    pub(super) queue: SettleQueuePolicy,
    pub(super) domain_event: SettleDomainEventPolicy,
    pub(super) notify_prompt_injector: bool,
    pub(super) checkpoint: SettleCheckpointPolicy,
    pub(super) await_post_settle: bool,
}

pub(super) struct InteractionState {
    pub(super) interactions: PendingInteractionStore,
    pub(super) answered_async_questions: HashSet<String>,
    pub(super) session_allowed_mcp_servers: HashSet<String>,
    pub(super) mcp_approvals: Option<Arc<Mutex<McpApprovalStore>>>,
    pub(super) auto_allow_mcp_in_auto_mode: bool,
}

pub(super) struct SubagentState {
    pub(super) subagents: SubagentCoordinator,
    pub(super) in_flight_subagent_loads: HashSet<SubagentId>,
    pub(super) background_tasks: HashMap<BackgroundTaskId, BackgroundTaskSlot>,
    pub(super) artifact_indices: HashMap<String, usize>,
}

pub(super) enum PendingConfigCmd {
    SetMode {
        mode_id: String,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    SetConfigOption {
        config_id: String,
        value: String,
        record_manual: bool,
        sync_thought_on_model_switch: bool,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
}

pub(super) struct ConfigState {
    pub(super) thought_level_tracker: SessionThoughtLevelTracker,
    pub(super) last_mode_id: Option<String>,
    pub(super) driver_has_native_full_access: bool,
    pub(super) full_access_active: bool,
    pub(super) auto_title: String,
    pub(super) custom_title: Option<String>,
    pub(super) config_in_flight: bool,
    pub(super) pending_config_cmds: VecDeque<PendingConfigCmd>,
    pub(super) pending_turn_dispatch: Option<PendingTurnDispatch>,
}

#[derive(Clone, Copy)]
pub(super) struct BgCheckpointRequest {
    pub(super) skip_if_closed: bool,
    pub(super) schedule_followup: bool,
}

pub(super) struct ExplicitCheckpointRequest {
    pub(super) skip_if_closed: bool,
    pub(super) schedule_followup: bool,
    pub(super) waiters: Vec<oneshot::Sender<()>>,
}

pub(super) struct CheckpointWriteOutcome {
    pub(super) failed_transcript_plan: Option<PersistencePlan>,
    pub(super) failed_subagents: Vec<FailedSubagentPersist>,
    pub(super) has_external_file: bool,
    pub(super) schedule_followup: bool,
}

pub(super) struct PendingRewindCmd {
    pub(super) target_turn: u32,
    pub(super) scope: RewindScope,
    pub(super) additional_dirs: Vec<String>,
    pub(super) mcp_servers: Vec<McpServerConfig>,
    pub(super) reply: oneshot::Sender<Result<RewindChatOutcome, ChatError>>,
}

pub(super) struct InFlightCheckpoint {
    pub(super) future: BoxFuture<'static, CheckpointWriteOutcome>,
    pub(super) waiters: Vec<oneshot::Sender<()>>,
    pub(super) async_watermark: bool,
}

pub(super) struct CheckpointState {
    pub(super) turn_checkpoints: BTreeMap<u32, TurnCheckpointRecord>,
    pub(super) pending_bg_checkpoint: Option<BgCheckpointRequest>,
    pub(super) pending_explicit_checkpoint: Option<ExplicitCheckpointRequest>,
    pub(super) in_flight_checkpoints: VecDeque<InFlightCheckpoint>,
    pub(super) rewinding: bool,
    pub(super) pending_rewind: Option<PendingRewindCmd>,
    pub(super) last_notified_review_artifact: Option<String>,
    pub(super) external_sync_monitoring: bool,
    pub(super) allow_local_watermark_sync: bool,
}

pub(super) struct AsyncQuestionSourceOwned {
    pub(super) message_id: String,
    pub(super) pending_request_id: Option<String>,
    pub(super) replies: Vec<AsyncQuestionAnswer>,
}

pub(super) enum SessionCmd {
    Attach {
        page_size: Option<usize>,
        reply: oneshot::Sender<(ChatSnapshot, broadcast::Receiver<ChatDelta>)>,
    },
    TryAttach {
        page_size: Option<usize>,
        reply: oneshot::Sender<Option<(ChatSnapshot, broadcast::Receiver<ChatDelta>)>>,
    },
    TryCloseIfIdleDormant {
        min_idle_ms: u64,
        check_now_ms: u64,
        reply: oneshot::Sender<bool>,
    },
    AttachSince {
        from_revision: u64,
        reply: oneshot::Sender<Option<AttachSinceResult>>,
    },
    Snapshot {
        page_size: Option<usize>,
        reply: oneshot::Sender<ChatSnapshot>,
    },
    PatchesSince {
        from_revision: u64,
        reply: oneshot::Sender<Option<Vec<ChatDelta>>>,
    },
    Outline {
        reply: oneshot::Sender<ConversationOutline>,
    },
    OutlineWithWindowBoundary {
        reply: oneshot::Sender<(usize, Option<String>, ConversationOutline)>,
    },
    RecentUserPrompts {
        limit: usize,
        reply: oneshot::Sender<Vec<String>>,
    },
    PageBefore {
        before_seq: usize,
        page_size: usize,
        reply: oneshot::Sender<Option<ChatSnapshot>>,
    },
    FullItemsIfComplete {
        reply: oneshot::Sender<Option<Vec<TranscriptItem>>>,
    },
    FlushNow {
        reply: oneshot::Sender<Option<ChatDelta>>,
    },
    #[cfg(test)]
    DrainEvents {
        reply: oneshot::Sender<()>,
    },
    AttachClient {
        payload: Box<AttachClientPayload>,
        reply: oneshot::Sender<()>,
    },
    ApplySessionStartSlots {
        config_options: Vec<ChatConfigOption>,
        commands: Vec<SlashCommand>,
        reply: oneshot::Sender<()>,
    },
    SyncProvider {
        provider_id: ProviderId,
        provider_kind: ProviderType,
        thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    },
    MarkPhaseError {
        phase: ChatPhase,
        message: String,
    },
    AppendLocalAssistantMessage {
        text: String,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    SetPendingHandoff(Option<String>),
    SetPromptInjector(Option<Arc<dyn PromptInjector>>),
    SetCoalesceMs(u64),
    ReleaseIdleBroadcast,
    BeginTeardown {
        final_phase: ChatPhase,
        mark_closed: bool,
        persist_checkpoint: bool,
        reply: oneshot::Sender<Option<SharedAgentClient>>,
    },
    FinishTeardown {
        reply: oneshot::Sender<()>,
    },
    ApplyCustomTitle {
        custom_title: Option<String>,
        reply: Option<oneshot::Sender<String>>,
    },
    SetArtifactStatus {
        artifact_id: String,
        status: ArtifactStatus,
        reply: oneshot::Sender<bool>,
    },
    CheckpointNow {
        skip_if_closed: bool,
        schedule_followup: bool,
        reply: oneshot::Sender<()>,
    },
    SetAllowLocalExternalWatermarkSync(bool),
    SetExternalSyncMonitoringEnabled(bool),
    RecordLocalExternalWrite {
        force_enable_sync: bool,
        reply: oneshot::Sender<()>,
    },
    SubmitPrompt {
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        correlation_id: Option<String>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    CancelTurn {
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    RemoveQueuedPrompt {
        id: String,
        reply: oneshot::Sender<bool>,
    },
    PauseQueue,
    ClearQueue,
    SetQueuedPromptEditing {
        id: String,
        editing: bool,
        reply: oneshot::Sender<Result<bool, ChatError>>,
    },
    ClearQueuedPromptEditing {
        reply: oneshot::Sender<Result<bool, ChatError>>,
    },
    UpdateQueuedPrompt {
        id: String,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        reply: oneshot::Sender<Result<bool, ChatError>>,
    },
    MoveQueuedPrompt {
        id: String,
        delta: isize,
        reply: oneshot::Sender<bool>,
    },
    ResumeQueue {
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    SteerQueuedPrompt {
        id: String,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    SteerPrompt {
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    SetMode {
        mode_id: String,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    SetConfigOption {
        config_id: String,
        value: String,
        record_manual: bool,
        sync_thought_on_model_switch: bool,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    RecordMatchedThoughtLevel {
        value: String,
        record_manual: bool,
        reply: oneshot::Sender<()>,
    },
    ClearSessionStickyThoughtLevel(String),
    ClearAllSessionStickyThoughtLevels,
    RespondPermission {
        permission_request_id: String,
        decision: PermissionDecision,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    BeginQuestionResponse {
        question_request_id: String,
        decision: QuestionDecision,
        reply: oneshot::Sender<Result<QuestionBeginOutcome, ChatError>>,
    },
    CompleteAsyncQuestionSubmit {
        request_id: String,
        source_message_id: String,
        reply_message: String,
        replies: Vec<AsyncQuestionAnswer>,
        try_steer: bool,
        verify_still_submitting: bool,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    AbortAsyncQuestionSubmit {
        request_id: String,
    },
    ReopenAsyncQuestion {
        message_id: String,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    RespondUrl {
        elicitation_request_id: String,
        decision: UrlDecision,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    RevokeSessionMcpServer(String),
    ClearSessionMcpServers,
    SetAutoAllowMcpInAutoMode(bool),
    AutoApproveAllowedMcpPermissions,
    RewindToTurn {
        target_turn: u32,
        scope: RewindScope,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
        reply: oneshot::Sender<Result<RewindChatOutcome, ChatError>>,
    },
    OpenSubagent {
        subagent_id: SubagentId,
        page_size: Option<usize>,
        reply: oneshot::Sender<Option<(SubagentViewSnapshot, SubagentStreamHandle, bool)>>,
    },
    BeginSubagentHistoryLoad {
        subagent_id: SubagentId,
        reply: oneshot::Sender<Option<SubagentHistoryLoadContext>>,
    },
    ReleaseSubagentHistoryLoad {
        subagent_id: SubagentId,
    },
    CompleteSubagentHistoryLoad {
        subagent_id: SubagentId,
        history: Option<Box<LoadedSubagentHistory>>,
        persisted_event_images: Vec<Vec<BlobRef>>,
        reply: oneshot::Sender<Option<SubagentViewSnapshot>>,
    },
    LoadSubagentPage {
        subagent_id: SubagentId,
        before_index: usize,
        page_size: usize,
        reply: oneshot::Sender<Option<ChatSnapshot>>,
    },
    StopSubagent {
        subagent_id: SubagentId,
        reply: oneshot::Sender<Result<SubagentStopOutcome, ChatError>>,
    },
    StopBackgroundTask {
        task_id: BackgroundTaskId,
        reply: oneshot::Sender<Result<SubagentStopOutcome, ChatError>>,
    },
    #[cfg(test)]
    TestHook {
        op: Box<dyn FnOnce(&mut SessionSupervisor) + Send>,
        reply: oneshot::Sender<()>,
    },
}

pub(super) enum InternalEvent {
    TurnRpcFinished {
        turn_gen: u64,
        result: Result<PromptOutcome, ChatError>,
        started_at_ms: u64,
    },
    DispatchNextQueued {
        turn_gen: u64,
        item: QueuedPromptItem,
    },
    SteerRpcFinished {
        context: SteerRpcContext,
        turn_gen: u64,
        turn: u32,
        client: SharedAgentClient,
        created_at_ms: u64,
        result: Result<SteerOutcome, ChatError>,
    },
    CancelForSteerFinished {
        turn_gen: u64,
        result: Result<(), ChatError>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    SetModeRpcFinished {
        mode_id: String,
        client_side_full_access: bool,
        result: Result<(), ChatError>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    SetConfigOptionStep1Done(Box<ConfigStep1Outcome>),
    SetConfigOptionThoughtSyncDone(Box<ConfigThoughtSyncOutcome>),
    RewindLookupFinished(Box<RewindLookupOutcome>),
    RewindRpcFinished(Box<RewindRpcOutcome>),
    RewindBoundaryLoaded(Box<RewindBoundaryOutcome>),
    RewindPersistFinished(Box<RewindPersistOutcome>),
    SubagentOpenReloaded {
        subagent_id: SubagentId,
        page_size: Option<usize>,
        reloaded: SubagentWindowReload,
        reply: oneshot::Sender<Option<(SubagentViewSnapshot, SubagentStreamHandle, bool)>>,
    },
    SubagentHistoryReloaded {
        subagent_id: SubagentId,
        history: Box<LoadedSubagentHistory>,
        persisted_event_images: Vec<Vec<BlobRef>>,
        reloaded: SubagentWindowReload,
        reply: oneshot::Sender<Option<SubagentViewSnapshot>>,
    },
    SubagentPersistFailed(Vec<FailedSubagentPersist>),
    StopWorkItemFinished {
        kind: StopWorkItemKind,
        result: Result<SubagentStopOutcome, ChatError>,
        reply: oneshot::Sender<Result<SubagentStopOutcome, ChatError>>,
    },
    WatermarkFollowupChecked {
        stage: WatermarkStage,
        changed: bool,
    },
    ScheduleExternalWatermarkIfIdle,
    LocalExternalWriteRecorded {
        refreshed: bool,
        reply: oneshot::Sender<()>,
    },
}

struct SupervisorPending {
    supervisor: Box<SessionSupervisor>,
    cmd_rx: mpsc::UnboundedReceiver<SessionCmd>,
}

/// One-time startup handoff storing the preferred Tokio handle and unspawned actor when a
/// `ChatHandle` is constructed synchronously outside a Tokio runtime (such as `open_empty`).
pub(super) struct SupervisorBoot {
    handle: Option<TokioHandle>,
    pending: Option<SupervisorPending>,
}

impl SupervisorBoot {
    pub(super) fn new(handle: Option<TokioHandle>) -> Self {
        Self {
            handle,
            pending: None,
        }
    }

    pub(super) fn attach_or_spawn(
        boot: &Mutex<Self>,
        supervisor: SessionSupervisor,
        cmd_rx: mpsc::UnboundedReceiver<SessionCmd>,
    ) {
        boot.lock().pending = Some(SupervisorPending {
            supervisor: Box::new(supervisor),
            cmd_rx,
        });
        let _ = Self::ensure_started(boot);
    }

    pub(super) fn set_handle(boot: &Mutex<Self>, handle: TokioHandle) {
        let pending = {
            let mut guard = boot.lock();
            guard.handle = Some(handle.clone());
            guard.pending.take()
        };

        if let Some(SupervisorPending { supervisor, cmd_rx }) = pending {
            handle.spawn(supervisor.run(cmd_rx));
        }
    }

    pub(super) fn ensure_started(boot: &Mutex<Self>) -> Option<TokioHandle> {
        let (handle, pending) = {
            let mut guard = boot.lock();
            let runtime = TokioHandle::try_current()
                .ok()
                .or_else(|| guard.handle.clone());

            match runtime {
                Some(handle) => {
                    guard.handle = Some(handle.clone());
                    (Some(handle), guard.pending.take())
                }
                None => (None, None),
            }
        };

        if let (Some(rt), Some(SupervisorPending { supervisor, cmd_rx })) = (&handle, pending) {
            rt.spawn(supervisor.run(cmd_rx));
        }

        handle
    }
}

/// Single-owner Tokio actor holding all mutable session state without locks.
pub(super) struct SessionSupervisor {
    pub(super) chat_id: ChatId,
    pub(super) workspace_id: WorkspaceId,
    pub(super) cwd: String,
    pub(super) db: Database,
    pub(super) blobs: Arc<BlobStore>,
    pub(super) harnesses: Arc<HarnessRegistry>,
    pub(super) host_events: Option<HostEventBus>,
    pub(super) status_tx: watch::Sender<SessionStatusSnapshot>,
    pub(super) last_local_activity_ms: Arc<AtomicU64>,
    pub(super) last_attached_ms: Arc<AtomicU64>,
    pub(super) coalesce_ms: u64,
    pub(super) conn: ConnectionState,
    pub(super) publisher: TranscriptReducer,
    pub(super) turn: TurnState,
    pub(super) queue: PromptQueue,
    pub(super) interaction: InteractionState,
    pub(super) subagent: SubagentState,
    pub(super) config: ConfigState,
    pub(super) checkpoint: CheckpointState,
    pub(super) internal_tx: mpsc::UnboundedSender<InternalEvent>,
    pub(super) internal_rx: mpsc::UnboundedReceiver<InternalEvent>,
    pub(super) client_rx: Option<mpsc::UnboundedReceiver<ClientEvent>>,
    pub(super) flush_timer: Option<Pin<Box<Sleep>>>,
    pub(super) reactive_settle_timer: Option<(u64, Pin<Box<Sleep>>)>,
    pub(super) background_poll_timer: Option<Pin<Box<Sleep>>>,
    pub(super) active_bg_poll: Option<BoxFuture<'static, ()>>,
    pub(super) watermark_followup: Option<WatermarkFollowup>,
    pub(super) active_turn_handle: Option<JoinHandle<()>>,
    pub(super) summary_dirty: bool,
    pub(super) pending_domain_events: Vec<SessionDomainEvent>,
}

impl SessionSupervisor {
    pub(super) async fn run(mut self, mut cmd_rx: mpsc::UnboundedReceiver<SessionCmd>) {
        loop {
            tokio::select! {
                biased;

                outcome = poll_front_checkpoint(&mut self.checkpoint.in_flight_checkpoints), if !self.checkpoint.in_flight_checkpoints.is_empty() => {
                    self.handle_checkpoint_finished(outcome);
                }

                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        self.stop_all_activities();
                        break;
                    };

                    self.handle_cmd(cmd).await;
                }

                maybe_internal = self.internal_rx.recv() => {
                    if let Some(event) = maybe_internal {
                        self.handle_internal_event(event).await;
                    }
                }

                maybe_event = poll_client_rx(&mut self.client_rx), if self.client_rx.is_some() => {
                    match maybe_event {
                        Some(event) => self.handle_client_event(event).await,
                        None => {
                            self.client_rx = None;
                        }
                    }
                }

                _ = poll_pin_opt(&mut self.flush_timer), if self.flush_timer.is_some() => {
                    self.flush_timer = None;
                    let flushed = self.publisher.flush();
                    self.commit_state_change(flushed.is_some());
                }

                _ = poll_mapped_pin(&mut self.reactive_settle_timer, |(_, sleep_fut)| sleep_fut), if self.reactive_settle_timer.is_some() => {
                    let Some((expected_epoch, _)) = self.reactive_settle_timer.take() else {
                        continue;
                    };

                    self.sync_status(false);
                    self.try_settle_reactive_turn(expected_epoch);
                }

                _ = poll_pin_opt(&mut self.active_bg_poll), if self.active_bg_poll.is_some() => {
                    self.active_bg_poll = None;

                    if self.next_background_poll_target().is_some() {
                        self.background_poll_timer = Some(Box::pin(sleep(Duration::from_millis(
                            BACKGROUND_WORK_POLL_INTERVAL_MS,
                        ))));
                    }
                }

                _ = poll_pin_opt(&mut self.background_poll_timer), if self.background_poll_timer.is_some() => {
                    self.background_poll_timer = None;

                    if let Some((client, external_chat_id)) = self.next_background_poll_target() {
                        self.active_bg_poll = Some(Box::pin(async move {
                            client.poll_background_work(external_chat_id).await;
                        }));
                    }
                }

                _ = poll_mapped_pin(&mut self.watermark_followup, |state| &mut state.timer), if self.watermark_followup.is_some() => {
                    if let Some(followup) = self.watermark_followup.take() {
                        self.handle_watermark_timer_fired(followup);
                    }
                }
            }
        }
    }

    async fn handle_cmd(&mut self, cmd: SessionCmd) {
        match cmd {
            SessionCmd::Attach { page_size, reply } => {
                self.last_attached_ms.store(now_ms(), Ordering::Release);
                let _ = reply.send((
                    self.publisher.snapshot(page_size),
                    self.publisher.subscribe(),
                ));
            }
            SessionCmd::TryAttach { page_size, reply } => {
                if self.conn.closed || self.conn.tearing_down {
                    let _ = reply.send(None);
                } else {
                    self.last_attached_ms.store(now_ms(), Ordering::Release);
                    let _ = reply.send(Some((
                        self.publisher.snapshot(page_size),
                        self.publisher.subscribe(),
                    )));
                }
            }
            SessionCmd::TryCloseIfIdleDormant {
                min_idle_ms,
                check_now_ms,
                reply,
            } => {
                let last_attached = self.last_attached_ms.load(Ordering::Acquire);
                let last_local = self.last_local_activity_ms.load(Ordering::Acquire);

                let can_evict = self.conn.client.is_none()
                    && !self.conn.closed
                    && !self.conn.tearing_down
                    && !self.is_turn_active()
                    && self.queue.is_empty()
                    && self.interaction.interactions.is_empty()
                    && self.publisher.receiver_count() == 0
                    && !self.publisher.has_pending_persistence()
                    && self.checkpoint.in_flight_checkpoints.is_empty()
                    && self.checkpoint.pending_bg_checkpoint.is_none()
                    && self.watermark_followup.is_none()
                    && !self.subagent.subagents.has_live_or_dirty()
                    && check_now_ms.saturating_sub(last_attached) >= min_idle_ms
                    && (last_local == 0 || check_now_ms.saturating_sub(last_local) >= min_idle_ms);

                if can_evict {
                    self.conn.closed = true;
                    self.stop_all_activities();
                    self.publisher.release_idle_broadcast();
                    self.sync_status(false);
                }

                let _ = reply.send(can_evict);
            }
            SessionCmd::AttachSince {
                from_revision,
                reply,
            } => {
                let result = if self.conn.closed || self.conn.tearing_down {
                    None
                } else {
                    self.publisher.deltas_since(from_revision).map(|patches| {
                        self.last_attached_ms.store(now_ms(), Ordering::Release);
                        let current_revision = self.publisher.revision();
                        let rx = self.publisher.subscribe();
                        (patches, current_revision, rx)
                    })
                };

                let _ = reply.send(result);
            }
            SessionCmd::Snapshot { page_size, reply } => {
                let _ = reply.send(self.publisher.snapshot(page_size));
            }
            SessionCmd::PatchesSince {
                from_revision,
                reply,
            } => {
                let _ = reply.send(self.publisher.deltas_since(from_revision));
            }
            SessionCmd::Outline { reply } => {
                let _ = reply.send(self.publisher.outline());
            }
            SessionCmd::OutlineWithWindowBoundary { reply } => {
                let _ = reply.send(self.outline_with_window_boundary());
            }
            SessionCmd::RecentUserPrompts { limit, reply } => {
                let _ = reply.send(self.publisher.recent_user_prompts(limit));
            }
            SessionCmd::PageBefore {
                before_seq,
                page_size,
                reply,
            } => {
                let _ = reply.send(self.publisher.page_before(before_seq, page_size));
            }
            SessionCmd::FullItemsIfComplete { reply } => {
                let result = self
                    .publisher
                    .is_complete_prefix()
                    .then(|| self.publisher.items().to_vec());
                let _ = reply.send(result);
            }
            SessionCmd::FlushNow { reply } => {
                self.cancel_flush();
                let patch = self.publisher.flush();
                self.commit_state_change(patch.is_some());
                let _ = reply.send(patch);
            }
            #[cfg(test)]
            SessionCmd::DrainEvents { reply } => {
                self.drain_client_events_inline().await;
                let _ = reply.send(());
            }
            SessionCmd::AttachClient { payload, reply } => {
                self.handle_attach_client(*payload);
                let _ = reply.send(());
            }
            SessionCmd::ApplySessionStartSlots {
                config_options,
                commands,
                reply,
            } => {
                self.handle_apply_session_start_slots(config_options, commands);
                let _ = reply.send(());
            }
            SessionCmd::SyncProvider {
                provider_id,
                provider_kind,
                thought_level_memory,
            } => {
                self.handle_sync_provider(provider_id, provider_kind, thought_level_memory);
            }
            SessionCmd::MarkPhaseError { phase, message } => {
                self.handle_mark_phase_error(phase, message);
            }
            SessionCmd::AppendLocalAssistantMessage { text, reply } => {
                self.handle_append_local_assistant_message(text, reply);
            }
            SessionCmd::SetPendingHandoff(text) => {
                self.turn.pending_handoff_text = text;
                self.turn.handoff_in_flight = None;
                self.commit_state_change(true);
            }
            SessionCmd::SetPromptInjector(injector) => {
                self.turn.prompt_injector = injector;
            }
            SessionCmd::SetCoalesceMs(coalesce_ms) => {
                self.coalesce_ms = coalesce_ms;
                self.sync_status(false);
            }
            SessionCmd::ReleaseIdleBroadcast => {
                self.publisher.release_idle_broadcast();
            }
            SessionCmd::BeginTeardown {
                final_phase,
                mark_closed,
                persist_checkpoint,
                reply,
            } => {
                self.handle_begin_teardown(final_phase, mark_closed, persist_checkpoint, reply);
            }
            SessionCmd::FinishTeardown { reply } => {
                self.conn.client = None;
                self.conn.tearing_down = false;
                self.commit_state_change(true);
                let _ = reply.send(());
            }
            SessionCmd::ApplyCustomTitle {
                custom_title,
                reply,
            } => {
                let effective = self.handle_apply_custom_title(custom_title);
                if let Some(tx) = reply {
                    let _ = tx.send(effective);
                }
            }
            SessionCmd::SetArtifactStatus {
                artifact_id,
                status,
                reply,
            } => {
                let changed = self.handle_set_artifact_status(&artifact_id, status);
                let _ = reply.send(changed);
            }
            SessionCmd::CheckpointNow {
                skip_if_closed,
                schedule_followup,
                reply,
            } => {
                self.request_explicit_checkpoint(skip_if_closed, schedule_followup, reply);
            }
            SessionCmd::SetAllowLocalExternalWatermarkSync(allow) => {
                self.checkpoint.allow_local_watermark_sync = allow;
            }
            SessionCmd::SetExternalSyncMonitoringEnabled(enabled) => {
                self.checkpoint.external_sync_monitoring = enabled;
                if !enabled {
                    self.cancel_external_watermark();
                }
                self.sync_status(false);
            }
            SessionCmd::RecordLocalExternalWrite {
                force_enable_sync,
                reply,
            } => {
                self.handle_record_local_external_write(force_enable_sync, reply);
            }
            SessionCmd::SubmitPrompt {
                text,
                attachments,
                references,
                correlation_id,
                reply,
            } => {
                let res =
                    self.handle_submit_prompt(text, attachments, references, None, correlation_id);
                let _ = reply.send(res);
            }
            SessionCmd::CancelTurn { reply } => {
                self.handle_cancel_turn(reply);
            }
            SessionCmd::RemoveQueuedPrompt { id, reply } => {
                let removed = self.handle_remove_queued_prompt(&id);
                let _ = reply.send(removed);
            }
            SessionCmd::PauseQueue => {
                self.handle_pause_queue();
            }
            SessionCmd::ClearQueue => {
                self.handle_clear_queue();
            }
            SessionCmd::SetQueuedPromptEditing { id, editing, reply } => {
                let res = self.handle_set_queued_prompt_editing(&id, editing);
                let _ = reply.send(res);
            }
            SessionCmd::ClearQueuedPromptEditing { reply } => {
                let res = self.handle_clear_queued_prompt_editing();
                let _ = reply.send(res);
            }
            SessionCmd::UpdateQueuedPrompt {
                id,
                text,
                attachments,
                references,
                reply,
            } => {
                let res = self.handle_update_queued_prompt(&id, text, attachments, references);
                let _ = reply.send(res);
            }
            SessionCmd::MoveQueuedPrompt { id, delta, reply } => {
                let moved = self.handle_move_queued_prompt(&id, delta);
                let _ = reply.send(moved);
            }
            SessionCmd::ResumeQueue { reply } => {
                let res = self.handle_resume_queue();
                let _ = reply.send(res);
            }
            SessionCmd::SteerQueuedPrompt { id, reply } => {
                self.handle_steer_queued_prompt(&id, reply);
            }
            SessionCmd::SteerPrompt {
                text,
                attachments,
                references,
                reply,
            } => {
                self.handle_steer_prompt(text, attachments, references, reply);
            }
            SessionCmd::SetMode { mode_id, reply } => {
                self.enqueue_or_start_config_cmd(PendingConfigCmd::SetMode { mode_id, reply });
            }
            SessionCmd::SetConfigOption {
                config_id,
                value,
                record_manual,
                sync_thought_on_model_switch,
                reply,
            } => {
                self.enqueue_or_start_config_cmd(PendingConfigCmd::SetConfigOption {
                    config_id,
                    value,
                    record_manual,
                    sync_thought_on_model_switch,
                    reply,
                });
            }
            SessionCmd::RecordMatchedThoughtLevel {
                value,
                record_manual,
                reply,
            } => {
                self.handle_record_matched_thought_level(value, record_manual, reply);
            }
            SessionCmd::ClearSessionStickyThoughtLevel(model_slug) => {
                self.config
                    .thought_level_tracker
                    .clear_for_model(&model_slug);
            }
            SessionCmd::ClearAllSessionStickyThoughtLevels => {
                self.config.thought_level_tracker.clear_all_session_sticky();
            }
            SessionCmd::RespondPermission {
                permission_request_id,
                decision,
                reply,
            } => {
                let res = self.handle_respond_permission(&permission_request_id, decision);
                let _ = reply.send(res);
            }
            SessionCmd::BeginQuestionResponse {
                question_request_id,
                decision,
                reply,
            } => {
                let res = self.handle_begin_question_response(&question_request_id, decision);
                let _ = reply.send(res);
            }
            SessionCmd::CompleteAsyncQuestionSubmit {
                request_id,
                source_message_id,
                reply_message,
                replies,
                try_steer,
                verify_still_submitting,
                reply,
            } => {
                self.handle_complete_async_question_submit(
                    request_id,
                    source_message_id,
                    reply_message,
                    replies,
                    try_steer,
                    verify_still_submitting,
                    reply,
                );
            }
            SessionCmd::AbortAsyncQuestionSubmit { request_id } => {
                self.handle_abort_async_question_submit(&request_id);
            }
            SessionCmd::ReopenAsyncQuestion { message_id, reply } => {
                let res = self.handle_reopen_async_question(&message_id);
                let _ = reply.send(res);
            }
            SessionCmd::RespondUrl {
                elicitation_request_id,
                decision,
                reply,
            } => {
                let res = self.handle_respond_url(&elicitation_request_id, decision);
                let _ = reply.send(res);
            }
            SessionCmd::RevokeSessionMcpServer(key) => {
                self.interaction.session_allowed_mcp_servers.remove(&key);
            }
            SessionCmd::ClearSessionMcpServers => {
                self.interaction.session_allowed_mcp_servers.clear();
            }
            SessionCmd::SetAutoAllowMcpInAutoMode(enabled) => {
                self.handle_set_auto_allow_mcp_in_auto_mode(enabled);
            }
            SessionCmd::AutoApproveAllowedMcpPermissions => {
                self.handle_auto_approve_allowed_mcp_permissions();
            }
            SessionCmd::RewindToTurn {
                target_turn,
                scope,
                additional_dirs,
                mcp_servers,
                reply,
            } => {
                self.handle_rewind_to_turn(PendingRewindCmd {
                    target_turn,
                    scope,
                    additional_dirs,
                    mcp_servers,
                    reply,
                });
            }
            SessionCmd::OpenSubagent {
                subagent_id,
                page_size,
                reply,
            } => {
                self.handle_open_subagent(subagent_id, page_size, reply);
            }
            SessionCmd::BeginSubagentHistoryLoad { subagent_id, reply } => {
                self.handle_begin_subagent_history_load(subagent_id, reply);
            }
            SessionCmd::ReleaseSubagentHistoryLoad { subagent_id } => {
                self.subagent.in_flight_subagent_loads.remove(&subagent_id);
            }
            SessionCmd::CompleteSubagentHistoryLoad {
                subagent_id,
                history,
                persisted_event_images,
                reply,
            } => {
                self.handle_complete_subagent_history_load(
                    subagent_id,
                    history.map(|boxed| *boxed),
                    persisted_event_images,
                    reply,
                );
            }
            SessionCmd::LoadSubagentPage {
                subagent_id,
                before_index,
                page_size,
                reply,
            } => {
                self.handle_load_subagent_page(subagent_id, before_index, page_size, reply);
            }
            SessionCmd::StopSubagent { subagent_id, reply } => {
                self.handle_stop_subagent(subagent_id, reply);
            }
            SessionCmd::StopBackgroundTask { task_id, reply } => {
                self.handle_stop_background_task(task_id, reply);
            }
            #[cfg(test)]
            SessionCmd::TestHook { op, reply } => {
                op(self);
                self.commit_state_change(true);
                let _ = reply.send(());
            }
        }
    }

    async fn handle_internal_event(&mut self, event: InternalEvent) {
        match event {
            InternalEvent::TurnRpcFinished {
                turn_gen,
                result,
                started_at_ms,
            } => {
                self.handle_turn_rpc_finished(turn_gen, result, started_at_ms)
                    .await;
            }
            InternalEvent::DispatchNextQueued { turn_gen, item } => {
                self.handle_dispatch_next_queued(turn_gen, item);
            }
            InternalEvent::SteerRpcFinished {
                context,
                turn_gen,
                turn,
                client,
                created_at_ms,
                result,
            } => {
                self.handle_steer_rpc_finished(
                    context,
                    turn_gen,
                    turn,
                    client,
                    created_at_ms,
                    result,
                )
                .await;
            }
            InternalEvent::CancelForSteerFinished {
                turn_gen,
                result,
                reply,
            } => {
                self.handle_cancel_for_steer_finished(turn_gen, result, reply);
            }
            InternalEvent::SetModeRpcFinished {
                mode_id,
                client_side_full_access,
                result,
                reply,
            } => {
                self.handle_set_mode_rpc_finished(mode_id, client_side_full_access, result, reply)
                    .await;
            }
            InternalEvent::SetConfigOptionStep1Done(outcome) => {
                self.handle_set_config_option_step1_done(*outcome).await;
            }
            InternalEvent::SetConfigOptionThoughtSyncDone(outcome) => {
                self.handle_set_config_option_thought_sync_done(*outcome)
                    .await;
            }
            InternalEvent::RewindLookupFinished(outcome) => {
                self.handle_rewind_lookup_finished(*outcome);
            }
            InternalEvent::RewindRpcFinished(outcome) => {
                self.handle_rewind_rpc_finished(*outcome);
            }
            InternalEvent::RewindBoundaryLoaded(outcome) => {
                self.handle_rewind_boundary_loaded(*outcome);
            }
            InternalEvent::RewindPersistFinished(outcome) => {
                self.handle_rewind_persist_finished(*outcome);
            }
            InternalEvent::SubagentOpenReloaded {
                subagent_id,
                page_size,
                reloaded,
                reply,
            } => {
                self.handle_open_subagent_reloaded(subagent_id, page_size, reloaded, reply);
            }
            InternalEvent::SubagentHistoryReloaded {
                subagent_id,
                history,
                persisted_event_images,
                reloaded,
                reply,
            } => {
                self.handle_subagent_history_reloaded(
                    subagent_id,
                    *history,
                    persisted_event_images,
                    reloaded,
                    reply,
                );
            }
            InternalEvent::SubagentPersistFailed(failed) => {
                if !failed.is_empty() {
                    self.subagent
                        .subagents
                        .restore_dirty_after_persist_failure(failed);
                }
            }
            InternalEvent::StopWorkItemFinished {
                kind,
                result,
                reply,
            } => {
                self.drain_client_events_inline().await;
                self.handle_stop_work_item_finished(kind, result, reply);
            }
            InternalEvent::WatermarkFollowupChecked { stage, changed } => {
                self.handle_watermark_followup_checked(stage, changed);
            }
            InternalEvent::ScheduleExternalWatermarkIfIdle => {
                if self.should_sync_external_watermark()
                    && !self.conn.closed
                    && self.conn.client.is_some()
                    && !self.publisher.slots().phase.is_working()
                {
                    self.schedule_external_watermark();
                }
            }
            InternalEvent::LocalExternalWriteRecorded { refreshed, reply } => {
                if refreshed && self.should_sync_external_watermark() {
                    self.schedule_external_watermark();
                }
                let _ = reply.send(());
            }
        }
    }

    pub(super) fn is_turn_active(&self) -> bool {
        self.turn.turn_in_flight
            || self.active_turn_handle.is_some()
            || self.config.pending_turn_dispatch.is_some()
    }

    pub(super) fn has_active_turn(&self) -> bool {
        self.is_turn_active() || self.turn.waiting_for_background_work
    }

    pub(super) fn is_reactive_settle_armed(&self) -> bool {
        self.reactive_settle_timer.is_some()
    }

    pub(super) fn sync_status(&self, refresh_derived: bool) {
        self.status_tx
            .send_if_modified(|snap| snap.sync_from(self, refresh_derived));
    }

    /// Publishes lock-free status updates first, then emits queued domain events and
    /// `SummaryChanged` to `HostEventBus` so listeners always read the updated snapshot.
    pub(super) fn commit_state_change(&mut self, refresh_derived: bool) {
        self.sync_status(refresh_derived);

        // Permanent teardown precedes the tab commit. Broadcasting here would let the shell
        // read the still-open row and append the removed tab again.
        let summary_dirty = mem::take(&mut self.summary_dirty) && !self.conn.closed;

        let events = if self.pending_domain_events.is_empty() {
            Vec::new()
        } else {
            mem::take(&mut self.pending_domain_events)
        };

        let Some(bus) = self.host_events.as_ref() else {
            return;
        };

        if events.is_empty() && !summary_dirty {
            return;
        }

        let title = if !events.is_empty() {
            self.effective_title().to_string()
        } else {
            String::new()
        };

        for event in events {
            emit_domain_event(Some(bus), &self.chat_id, &self.workspace_id, &title, event);
        }

        if summary_dirty {
            emit_domain_event(
                Some(bus),
                &self.chat_id,
                &self.workspace_id,
                &title,
                SessionDomainEvent::SummaryChanged,
            );
        }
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

    pub(super) fn push_domain_event(&mut self, event: SessionDomainEvent) {
        self.pending_domain_events.push(event);
    }

    pub(super) fn session_policy(&self) -> ClientSessionPolicy {
        self.conn.capabilities.session_policy.unwrap_or_else(|| {
            self.harnesses
                .get(self.conn.provider_kind)
                .map(|harness| harness.capabilities().default_session_policy)
                .unwrap_or_default()
        })
    }

    pub(super) fn effective_title(&self) -> &str {
        self.config
            .custom_title
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(self.config.auto_title.as_str())
    }

    pub(super) fn schedule_flush(&mut self, delay_ms: u64) {
        if self.flush_timer.is_none() {
            self.flush_timer = Some(Box::pin(sleep(Duration::from_millis(delay_ms))));
        }
    }

    pub(super) fn cancel_flush(&mut self) {
        self.flush_timer = None;
    }

    pub(super) fn schedule_reactive_settle(&mut self, epoch: u64, delay_ms: u64) {
        let was_armed = self.reactive_settle_timer.is_some();
        self.reactive_settle_timer =
            Some((epoch, Box::pin(sleep(Duration::from_millis(delay_ms)))));

        if !was_armed {
            self.sync_status(false);
        }
    }

    pub(super) fn cancel_reactive_settle(&mut self) {
        let was_armed = self.reactive_settle_timer.take().is_some();

        if was_armed {
            self.sync_status(false);
        }
    }

    pub(super) fn ensure_background_poller(&mut self) {
        if self.background_poll_timer.is_none() && self.active_bg_poll.is_none() {
            self.start_background_poller();
        }
    }

    pub(super) fn start_background_poller(&mut self) {
        self.active_bg_poll = None;
        self.background_poll_timer = Some(Box::pin(sleep(Duration::from_millis(
            BACKGROUND_WORK_POLL_INTERVAL_MS,
        ))));
    }

    pub(super) fn cancel_background_poller(&mut self) {
        self.background_poll_timer = None;
        self.active_bg_poll = None;
    }

    pub(super) fn cancel_reactive_and_background_timers(&mut self) {
        self.cancel_reactive_settle();
        self.cancel_background_poller();
    }

    pub(super) fn apply_reactive_settle_action(&mut self, action: ReactiveSettleAction) {
        match action {
            ReactiveSettleAction::None => {}
            ReactiveSettleAction::Cancel => self.cancel_reactive_settle(),
            ReactiveSettleAction::Schedule { epoch, delay_ms } => {
                self.schedule_reactive_settle(epoch, delay_ms);
            }
        }
    }

    pub(super) fn maybe_schedule_reactive_settle(&mut self, plan: Option<(u64, u64)>) {
        if let Some((epoch, delay_ms)) = plan {
            self.schedule_reactive_settle(epoch, delay_ms);
        }
    }

    pub(super) fn next_background_poll_target(
        &self,
    ) -> Option<(SharedAgentClient, ExternalChatId)> {
        if self.should_poll_background_work() {
            self.conn
                .client
                .clone()
                .map(|client| (client, self.conn.external_chat_id.clone()))
        } else {
            None
        }
    }

    pub(super) fn stop_all_activities(&mut self) {
        self.client_rx = None;
        self.flush_timer = None;
        self.reactive_settle_timer = None;
        self.cancel_background_poller();
        self.watermark_followup = None;
        self.checkpoint.pending_bg_checkpoint = None;
        self.config.pending_turn_dispatch = None;

        if let Some(handle) = self.active_turn_handle.take() {
            handle.abort();
        }
    }

    pub(super) fn outline_with_window_boundary(
        &self,
    ) -> (usize, Option<String>, ConversationOutline) {
        let first_seq = self.publisher.first_seq();
        let outline = self.publisher.outline();

        let leading_assistant_preview = if first_seq > 0 {
            let items = self.publisher.items();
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

    fn handle_mark_phase_error(&mut self, phase: ChatPhase, message: String) {
        let prev_phase = self.publisher.slots().phase;
        self.publisher
            .replace_slot(ViewSlotDelta::LastError(Some(message.clone())));
        self.publisher.replace_slot(ViewSlotDelta::Phase(phase));
        self.summary_dirty = true;

        if phase == ChatPhase::Error && prev_phase != ChatPhase::Error {
            self.push_domain_event(SessionDomainEvent::ErrorEntered {
                message: Some(message),
            });
        }

        self.publisher.flush();
        self.commit_state_change(true);
    }

    fn handle_append_local_assistant_message(
        &mut self,
        text: String,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        if self.conn.closed {
            let _ = reply.send(Err(ChatError::not_ready("Chat is closed")));
            return;
        }

        let trimmed = text.trim();

        if trimmed.is_empty() {
            let _ = reply.send(Ok(()));
            return;
        }

        let turn = self.publisher.next_turn();
        let now = now_ms();

        self.publisher
            .push_item(TranscriptItem::AssistantMessage(Box::new(
                AssistantMessageItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn,
                    text: trimmed.to_string(),
                    text_bytes: None,
                    text_omitted: false,
                    images: None,
                    async_questions: None,
                    streaming: false,
                    created_at_ms: now,
                },
            )));

        self.publisher
            .replace_slot(ViewSlotDelta::LastModelActivityAtMs(Some(now)));
        self.summary_dirty = true;
        self.publisher.flush();
        self.commit_state_change(true);

        let (ckpt_tx, ckpt_rx) = oneshot::channel();
        self.request_explicit_checkpoint(false, false, ckpt_tx);

        tokio::spawn(async move {
            let _ = ckpt_rx.await;
            let _ = reply.send(Ok(()));
        });
    }

    fn handle_sync_provider(
        &mut self,
        provider_id: ProviderId,
        provider_kind: ProviderType,
        thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    ) {
        if self.apply_provider_sync(provider_id, provider_kind, thought_level_memory) {
            self.publisher.flush();
            self.commit_state_change(true);
        }
    }

    fn apply_provider_sync(
        &mut self,
        provider_id: ProviderId,
        provider_kind: ProviderType,
        thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    ) -> bool {
        if self.conn.provider_id == provider_id && self.conn.provider_kind == provider_kind {
            return false;
        }

        self.conn.provider_id = provider_id.clone();
        self.conn.provider_kind = provider_kind;
        self.config.last_mode_id = None;
        self.config.driver_has_native_full_access = false;
        self.config.full_access_active = false;

        let mut tracker = SessionThoughtLevelTracker::new(provider_id, thought_level_memory);
        let (active_model, active_thought) =
            extract_selected_model_and_thought(&self.publisher.slots().config_options);
        tracker.seed_if_absent(active_model.as_deref(), active_thought.as_deref());
        self.config.thought_level_tracker = tracker;

        self.publisher
            .replace_slot(ViewSlotDelta::RewindCapabilities(
                self.harnesses
                    .get(provider_kind)
                    .map(|harness| harness.capabilities().rewind)
                    .unwrap_or_default(),
            ));

        true
    }

    fn handle_attach_client(&mut self, payload: AttachClientPayload) {
        let AttachClientPayload {
            external_chat_id,
            capabilities,
            client,
            events_rx,
            provider_sync,
            pending_handoff,
            external_sync_monitoring,
            allow_local_watermark_sync,
            auto_allow_mcp_in_auto_mode,
            config_options,
            commands,
        } = payload;

        if let Some(ProviderSyncPayload {
            provider_id,
            provider_kind,
            thought_level_memory,
        }) = provider_sync
        {
            self.apply_provider_sync(provider_id, provider_kind, thought_level_memory);
        }

        match pending_handoff {
            FieldUpdate::Set(text) => {
                self.turn.pending_handoff_text = Some(text);
                self.turn.handoff_in_flight = None;
            }
            FieldUpdate::Clear => {
                self.turn.pending_handoff_text = None;
                self.turn.handoff_in_flight = None;
            }
            FieldUpdate::Unchanged => {}
        }

        if let Some(enabled) = external_sync_monitoring {
            self.checkpoint.external_sync_monitoring = enabled;
            if !enabled {
                self.cancel_external_watermark();
            }
        }

        if let Some(allow) = allow_local_watermark_sync {
            self.checkpoint.allow_local_watermark_sync = allow;
        }

        self.conn.external_chat_id = external_chat_id;
        self.conn.capabilities = capabilities.clone();
        self.conn.client = Some(client);
        self.conn.closed = false;

        self.publisher
            .replace_slot(ViewSlotDelta::SupportsImages(capabilities.supports_images));
        self.publisher
            .replace_slot(ViewSlotDelta::RewindCapabilities(
                capabilities.rewind_capabilities(),
            ));

        if let Some(steering) = capabilities.steering_mode {
            self.publisher
                .replace_slot(ViewSlotDelta::SteeringMode(steering));
        }

        if !config_options.is_empty() {
            self.set_config_options(config_options);
        }

        if !commands.is_empty() {
            self.publisher
                .replace_slot(ViewSlotDelta::Commands(commands));
        }

        if let Some(enabled) = auto_allow_mcp_in_auto_mode {
            self.interaction.auto_allow_mcp_in_auto_mode = enabled;

            if self.should_auto_allow_all_mcp()
                && self
                    .interaction
                    .interactions
                    .drain_matching_mcp_permissions(|_| true)
            {
                let now = now_ms();
                self.sync_metrics_external_wait(now);
                self.sync_pending_slots();
            }
        }

        self.publisher
            .replace_slot(ViewSlotDelta::Phase(ChatPhase::Ready));
        self.publisher.replace_slot(ViewSlotDelta::LastError(None));
        self.summary_dirty = true;
        self.client_rx = Some(events_rx);
        self.publisher.flush();
        self.commit_state_change(true);
    }

    fn handle_apply_session_start_slots(
        &mut self,
        config_options: Vec<ChatConfigOption>,
        commands: Vec<SlashCommand>,
    ) {
        if !config_options.is_empty() {
            self.set_config_options(config_options);
        }

        if !commands.is_empty() {
            self.publisher
                .replace_slot(ViewSlotDelta::Commands(commands));
        }

        self.publisher.flush();
        self.commit_state_change(true);
    }

    fn handle_set_artifact_status(&mut self, artifact_id: &str, status: ArtifactStatus) -> bool {
        if self.conn.closed {
            return false;
        }

        let mut changed = false;

        if let Some(&abs_seq) = self.subagent.artifact_indices.get(artifact_id)
            && let Some(TranscriptItem::Artifact(existing)) =
                self.publisher.get_abs(abs_seq).cloned()
            && existing.status != status
        {
            let mut updated = *existing;
            updated.status = status;
            self.publisher
                .replace_item(abs_seq, TranscriptItem::Artifact(Box::new(updated)));
            changed = true;
        }

        if let Some(latest) = self.publisher.slots().latest_plan_artifact.clone()
            && latest.artifact_id == artifact_id
            && latest.status != status
        {
            let mut updated = latest;
            updated.status = status;

            if status != ArtifactStatus::AwaitingReview
                && self.checkpoint.last_notified_review_artifact.as_deref()
                    == Some(updated.artifact_id.as_str())
            {
                self.checkpoint.last_notified_review_artifact = None;
            }

            self.publisher
                .replace_slot(ViewSlotDelta::LatestPlanArtifact(Some(updated)));
            self.summary_dirty = true;
            changed = true;
        }

        if changed {
            self.publisher.flush();
            self.commit_state_change(true);
            self.queue_background_checkpoint(true, true);
        }

        changed
    }

    fn handle_begin_teardown(
        &mut self,
        final_phase: ChatPhase,
        mark_closed: bool,
        persist_checkpoint: bool,
        reply: oneshot::Sender<Option<SharedAgentClient>>,
    ) {
        let was_in_turn = self.has_active_turn();
        self.stop_all_activities();
        self.conn.tearing_down = true;
        self.conn.closed = mark_closed;

        let err_msg = if mark_closed {
            "Chat is closed"
        } else {
            "Chat client is not running"
        };

        for pending_cfg in self.config.pending_config_cmds.drain(..) {
            match pending_cfg {
                PendingConfigCmd::SetMode { reply, .. }
                | PendingConfigCmd::SetConfigOption { reply, .. } => {
                    let _ = reply.send(Err(ChatError::not_ready(err_msg)));
                }
            }
        }

        if let Some(pending_rewind) = self.checkpoint.pending_rewind.take() {
            let _ = pending_rewind
                .reply
                .send(Err(ChatError::not_ready(err_msg)));
        }

        let client = self.conn.client.clone();

        let post_settle = self.settle_turn(
            TurnOutcome::Cancelled,
            SettleTurnPolicy {
                target_phase: Some(final_phase),
                interactions: SettleInteractionPolicy::CancelAll,
                background_work: SettleBackgroundWorkPolicy::Settle {
                    bg_status: BackgroundTaskStatus::Stopped,
                    subagent_status: SubagentStatus::Stopped,
                    only_non_background_subagents: false,
                },
                abort_in_flight_tasks: true,
                bump_turn_gen: true,
                clear_client: false,
                push_turn_status: false,
                explicit_started_at_ms: None,
                ended_at_ms: now_ms(),
                queue: SettleQueuePolicy::DiscardPendingSteer,
                domain_event: SettleDomainEventPolicy::None,
                notify_prompt_injector: was_in_turn,
                checkpoint: if persist_checkpoint {
                    SettleCheckpointPolicy::Explicit {
                        schedule_followup: false,
                    }
                } else {
                    SettleCheckpointPolicy::None
                },
                await_post_settle: persist_checkpoint
                    || (was_in_turn && self.turn.prompt_injector.is_some()),
            },
        );

        if let Some(done_rx) = post_settle {
            tokio::spawn(async move {
                let _ = done_rx.await;
                let _ = reply.send(client);
            });
        } else {
            let _ = reply.send(client);
        }
    }

    pub(super) fn take_turn_plan_snapshot(
        &mut self,
        outcome: TurnOutcome,
    ) -> Option<Vec<PlanStep>> {
        let should_attach = self.turn.turn_plan_updated && !self.publisher.slots().plan.is_empty();
        self.turn.turn_plan_updated = false;

        if !should_attach {
            return None;
        }

        let settled = settle_turn_plan_steps(&self.publisher.slots().plan, outcome);

        if let Cow::Owned(steps) = settled {
            self.publisher
                .replace_slot(ViewSlotDelta::Plan(steps.clone()));
            self.summary_dirty = true;
            Some(steps)
        } else {
            Some(self.publisher.slots().plan.clone())
        }
    }

    pub(super) fn is_in_auto_mode(&self) -> bool {
        if let Some(mode_opt) = self
            .publisher
            .slots()
            .config_options
            .iter()
            .find(|opt| opt.is_mode())
        {
            return mode_opt.current_value.trim().eq_ignore_ascii_case("auto");
        }

        self.config
            .last_mode_id
            .as_deref()
            .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("auto"))
    }

    pub(super) fn should_auto_allow_all_mcp(&self) -> bool {
        self.session_policy().auto_allows_mcp_in_auto_mode
            && self.interaction.auto_allow_mcp_in_auto_mode
            && self.is_in_auto_mode()
    }

    pub(super) fn record_answered_async_question_ids(&mut self, ids: &[String]) {
        for id in ids {
            record_answered_async_question_id(&mut self.interaction.answered_async_questions, id);
        }
    }

    pub(super) fn is_async_question_message_answered(
        &self,
        message_id: &str,
        question_count: usize,
    ) -> bool {
        is_async_question_message_answered(
            &self.interaction.answered_async_questions,
            message_id,
            question_count,
        )
    }

    pub(super) fn rebuild_answered_async_questions(&mut self) {
        let mut answered = collect_answered_async_questions(self.publisher.items());
        answered.extend(self.queue.async_question_message_ids().map(str::to_owned));

        if let Some(id) = self
            .turn
            .pending_steer
            .as_ref()
            .and_then(|item| item.async_question_message_id.as_deref())
        {
            answered.insert(id.to_owned());
        }

        self.interaction.answered_async_questions = answered;
    }

    pub(super) fn release_async_question_reservation(&mut self, message_id: &str) {
        let still_queued = self.queue.contains_reply(message_id)
            || self
                .turn
                .pending_steer
                .as_ref()
                .and_then(|item| item.async_question_message_id.as_deref())
                == Some(message_id);

        if !still_queued {
            self.interaction.answered_async_questions.remove(message_id);
        }
    }

    pub(super) fn release_queued_item_reservation(&mut self, item: &QueuedPromptItem) {
        if let Some(id) = item.async_question_message_id.as_deref() {
            self.release_async_question_reservation(id);
        }
    }

    pub(super) fn prune_orphaned_async_questions(&mut self) -> bool {
        self.interaction
            .interactions
            .prune_orphaned_async_questions(self.publisher.items())
    }

    pub(super) fn prune_answered_async_questions(&mut self) -> bool {
        self.interaction
            .interactions
            .prune_answered_async_questions(&self.interaction.answered_async_questions)
    }

    pub(super) fn settle_async_question(&mut self, source: AsyncQuestionSourceOwned) {
        self.interaction
            .answered_async_questions
            .insert(source.message_id);

        if let Some(request_id) = source.pending_request_id {
            self.interaction
                .interactions
                .questions
                .retain(|entry| entry.prompt.question_request_id != request_id);
            self.sync_pending_slots();
        }
    }

    pub(super) fn sync_pending_slots(&mut self) {
        let (perms, questions, urls, has_waiting) = self.interaction.interactions.slot_snapshots();

        self.publisher
            .replace_slot(ViewSlotDelta::PendingPermissions(perms));
        self.publisher
            .replace_slot(ViewSlotDelta::PendingQuestions(questions));
        self.publisher
            .replace_slot(ViewSlotDelta::PendingUrlElicitations(urls));

        if has_waiting && self.publisher.slots().phase == ChatPhase::Prompting {
            self.publisher
                .replace_slot(ViewSlotDelta::Phase(ChatPhase::AwaitingPermission));
        } else if !has_waiting && self.publisher.slots().phase == ChatPhase::AwaitingPermission {
            self.publisher
                .replace_slot(ViewSlotDelta::Phase(ChatPhase::Prompting));
        }

        self.summary_dirty = true;
    }

    pub(super) fn sync_queue_slots(&mut self) {
        self.publisher
            .replace_slot(ViewSlotDelta::QueuedPrompts(self.queue.snapshot()));
        self.publisher
            .replace_slot(ViewSlotDelta::QueuePausedReason(self.queue.paused_reason()));
    }

    pub(super) fn is_ready_for_turn(&self) -> bool {
        !self.conn.closed
            && !self.conn.tearing_down
            && !self.checkpoint.rewinding
            && self.conn.client.is_some()
            && matches!(
                self.publisher.slots().phase,
                ChatPhase::Ready | ChatPhase::Idle | ChatPhase::Error
            )
    }

    pub(super) fn cancel_blocking_pending_interactions(&mut self) {
        self.interaction.interactions.cancel_blocking();
        self.sync_pending_slots();
    }

    pub(super) fn cancel_all_pending_interactions(&mut self) {
        self.interaction.interactions.cancel_all();
        self.sync_pending_slots();
    }

    pub(super) fn has_blocking_pending_interactions(&self) -> bool {
        self.interaction.interactions.has_blocking()
    }

    pub(super) fn can_try_native_steer(&self) -> bool {
        self.turn.turn_in_flight
            && self.turn.pending_turn_finish.is_none()
            && self.publisher.slots().phase == ChatPhase::Prompting
            && !self.has_blocking_pending_interactions()
            && self.turn.pending_steer.is_none()
    }

    pub(super) fn abort_background_wait(&mut self) {
        self.turn.waiting_for_background_work = false;
        self.turn.reactive_activity_epoch = self.turn.reactive_activity_epoch.saturating_add(1);
        self.cancel_blocking_pending_interactions();
    }

    pub(super) fn finish_interaction_update(&mut self, now: u64) -> Option<(u64, u64)> {
        self.sync_metrics_external_wait(now);
        self.sync_pending_slots();
        self.publisher.flush();
        self.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
    }

    pub(super) fn restore_in_flight_handoff(&mut self) {
        if let Some(handoff) = self.turn.handoff_in_flight.take()
            && self.turn.pending_handoff_text.is_none()
        {
            self.turn.pending_handoff_text = Some(handoff);
        }
    }

    /// Unified turn-settlement and teardown transition shared across turn RPC completion,
    /// reactive background settle, background-wait cancel, disconnect, and session teardown.
    pub(super) fn settle_turn(
        &mut self,
        outcome: TurnOutcome,
        policy: SettleTurnPolicy,
    ) -> Option<oneshot::Receiver<()>> {
        self.turn.turn_in_flight = false;
        self.turn.waiting_for_background_work = false;
        self.turn.reactive_activity_epoch = self.turn.reactive_activity_epoch.saturating_add(1);
        self.cancel_reactive_and_background_timers();

        if policy.abort_in_flight_tasks {
            self.config.pending_turn_dispatch = None;
            self.turn.pending_turn_finish = None;

            if let Some(handle) = self.active_turn_handle.take() {
                handle.abort();
            }
        }

        if policy.bump_turn_gen {
            self.turn.turn_gen = self.turn.turn_gen.saturating_add(1);
        }

        if policy.clear_client {
            self.conn.client = None;
        }

        match policy.interactions {
            SettleInteractionPolicy::CancelBlocking => self.cancel_blocking_pending_interactions(),
            SettleInteractionPolicy::CancelAll => self.cancel_all_pending_interactions(),
        }

        self.publisher.finish_streaming_blocks();

        if let SettleBackgroundWorkPolicy::Settle {
            bg_status,
            subagent_status,
            only_non_background_subagents,
        } = policy.background_work
        {
            self.settle_active_background_work(
                bg_status,
                subagent_status,
                only_non_background_subagents,
                policy.ended_at_ms,
            );
        }

        let clear_handoff = if outcome == TurnOutcome::Completed {
            self.turn.handoff_in_flight.take().is_some()
        } else {
            self.restore_in_flight_handoff();
            false
        };

        let correlation_id = self.turn.active_turn_correlation_id.take();

        let started_at_ms = policy.explicit_started_at_ms.unwrap_or_else(|| {
            self.turn
                .active_turn_started_at_ms
                .take()
                .unwrap_or(policy.ended_at_ms)
        });

        self.turn.active_turn_started_at_ms = None;
        self.publisher
            .replace_slot(ViewSlotDelta::ActiveTurnStartedAtMs(None));
        self.publisher.replace_slot(ViewSlotDelta::TurnFocus(None));

        if policy.push_turn_status {
            let duration_ms = policy.ended_at_ms.saturating_sub(started_at_ms);
            let turn = self.publisher.turn_counter();
            let turn_plan = self.take_turn_plan_snapshot(outcome);

            self.publisher
                .push_item(TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn,
                    status: outcome,
                    started_at_ms,
                    ended_at_ms: policy.ended_at_ms,
                    duration_ms,
                    plan: turn_plan,
                    created_at_ms: policy.ended_at_ms,
                })));

            let next_model_activity = derive_last_model_activity_at_ms(self.publisher.items());
            self.publisher
                .replace_slot(ViewSlotDelta::LastModelActivityAtMs(next_model_activity));
        } else {
            self.turn.turn_plan_updated = false;
        }

        if let MetricsUpdate::EmitNow(metrics) = self
            .turn
            .metrics_tracker
            .settle_turn(outcome, policy.ended_at_ms)
        {
            self.publisher
                .replace_slot(ViewSlotDelta::TurnMetrics(metrics));
        }

        if let Some(target_phase) = policy.target_phase {
            self.publisher
                .replace_slot(ViewSlotDelta::Phase(target_phase));
            self.summary_dirty = true;
        }

        match policy.domain_event {
            SettleDomainEventPolicy::None => {}
            SettleDomainEventPolicy::TurnSettled { emit_attention } => {
                let assistant_text = extract_latest_turn_assistant_text(self.publisher.items());
                let error_message = (outcome == TurnOutcome::Error)
                    .then(|| self.publisher.slots().last_error.clone())
                    .flatten();

                self.push_domain_event(SessionDomainEvent::TurnSettled {
                    outcome,
                    assistant_text,
                    error_message,
                    emit_attention,
                    correlation_id,
                });
            }
            SettleDomainEventPolicy::ErrorEntered { message } => {
                self.push_domain_event(SessionDomainEvent::ErrorEntered { message });
            }
        }

        let next_queued = match policy.queue {
            SettleQueuePolicy::DrainOrPause(pause_reason) => {
                if let Some(steered) = self.turn.pending_steer.take() {
                    if outcome == TurnOutcome::Error {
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
                }
            }
            SettleQueuePolicy::PauseRequeueSteer(reason) => {
                if let Some(steered) = self.turn.pending_steer.take() {
                    self.queue.push_front(steered);
                }
                self.queue.pause(reason);
                None
            }
            SettleQueuePolicy::DiscardPendingSteer => {
                if let Some(steered) = self.turn.pending_steer.take() {
                    self.turn.queued_correlation_ids.remove(&steered.id);
                    self.release_queued_item_reservation(&steered);
                }
                None
            }
        };

        self.sync_queue_slots();

        let ckpt_rx = match policy.checkpoint {
            SettleCheckpointPolicy::Explicit { schedule_followup } => {
                let (ckpt_tx, ckpt_rx) = oneshot::channel();
                self.request_explicit_checkpoint(false, schedule_followup, ckpt_tx);
                Some(ckpt_rx)
            }
            SettleCheckpointPolicy::None => None,
        };

        let injector = policy
            .notify_prompt_injector
            .then(|| self.turn.prompt_injector.clone())
            .flatten();

        let needs_async_post_settle = clear_handoff
            || injector.is_some()
            || next_queued.is_some()
            || policy.await_post_settle;

        let done_rx = if needs_async_post_settle {
            let (done_tx, done_rx) = if policy.await_post_settle {
                let (tx, rx) = oneshot::channel();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };

            let turn_gen = self.turn.turn_gen;
            let db = self.db.clone();
            let chat_id = self.chat_id.clone();
            let workspace_id = self.workspace_id.clone();
            let internal_tx = self.internal_tx.clone();

            tokio::spawn(async move {
                if let Some(ckpt_rx) = ckpt_rx {
                    let _ = ckpt_rx.await;
                }

                if clear_handoff {
                    let chat_id_patch = chat_id.clone();
                    let patch = ChatRecordUpdate {
                        pending_handoff_text: FieldUpdate::Clear,
                        ..ChatRecordUpdate::default()
                    };
                    let _ = db
                        .write(move |db| db.update_chat(&chat_id_patch, &patch))
                        .await;
                }

                if let Some(injector) = injector {
                    injector
                        .on_turn_finished(&chat_id, &workspace_id, outcome)
                        .await;
                }

                if let Some(item) = next_queued {
                    let _ = internal_tx.send(InternalEvent::DispatchNextQueued { turn_gen, item });
                }

                if let Some(done_tx) = done_tx {
                    let _ = done_tx.send(());
                }
            });

            done_rx
        } else {
            None
        };

        self.cancel_flush();
        self.publisher.flush();
        self.commit_state_change(true);

        done_rx
    }

    pub(super) fn has_active_background_work(&self) -> bool {
        let has_active_bg = self
            .subagent
            .background_tasks
            .values()
            .filter_map(|slot| slot.task.as_ref())
            .any(|task| task.status.is_active());

        has_active_bg || self.subagent.subagents.has_active()
    }

    pub(super) fn has_awaited_background_work(&self) -> bool {
        let has_active_bg = self
            .subagent
            .background_tasks
            .values()
            .filter_map(|slot| slot.task.as_ref())
            .any(BackgroundTask::is_active_awaited);

        has_active_bg || self.subagent.subagents.has_active()
    }

    pub(super) fn is_metrics_external_wait_active(&self) -> bool {
        self.publisher.has_in_progress_tool_calls()
            || self.has_blocking_pending_interactions()
            || (self.turn.waiting_for_background_work && self.has_awaited_background_work())
    }

    pub(super) fn should_poll_background_work(&self) -> bool {
        !self.conn.closed
            && ((self.turn.turn_in_flight && self.has_active_background_work())
                || (self.turn.waiting_for_background_work
                    && !self.turn.turn_in_flight
                    && self.has_awaited_background_work()))
    }

    pub(super) fn sync_metrics_external_wait(&mut self, now: u64) {
        let waiting = self.is_metrics_external_wait_active();
        self.turn.metrics_tracker.set_external_wait(waiting, now);
    }

    pub(super) fn reactive_settle_plan(&self, delay_ms: u64) -> Option<(u64, u64)> {
        if self.conn.closed
            || self.turn.turn_in_flight
            || !self.turn.waiting_for_background_work
            || self.has_awaited_background_work()
            || self.publisher.has_in_progress_tool_calls()
            || self.has_blocking_pending_interactions()
        {
            return None;
        }

        Some((self.turn.reactive_activity_epoch, delay_ms))
    }

    pub(super) fn next_reactive_settle_action(&mut self, delay_ms: u64) -> ReactiveSettleAction {
        self.turn.reactive_activity_epoch = self.turn.reactive_activity_epoch.saturating_add(1);

        if self.has_awaited_background_work()
            || self.publisher.has_in_progress_tool_calls()
            || self.has_blocking_pending_interactions()
        {
            ReactiveSettleAction::Cancel
        } else {
            ReactiveSettleAction::Schedule {
                epoch: self.turn.reactive_activity_epoch,
                delay_ms,
            }
        }
    }

    pub(super) fn note_reactive_model_activity(
        &mut self,
        now: u64,
        flush_immediately: &mut bool,
    ) -> ReactiveSettleAction {
        if self.turn.turn_in_flight {
            return ReactiveSettleAction::None;
        }

        if !self.turn.waiting_for_background_work {
            if !self.session_policy().supports_reactive_background_activity
                || self.publisher.slots().phase != ChatPhase::Ready
            {
                return ReactiveSettleAction::None;
            }

            self.turn.waiting_for_background_work = true;
            self.turn.active_turn_started_at_ms = Some(now);
            self.publisher
                .replace_slot(ViewSlotDelta::ActiveTurnStartedAtMs(Some(now)));
            self.publisher
                .replace_slot(ViewSlotDelta::Phase(ChatPhase::Prompting));
            self.summary_dirty = true;
            *flush_immediately = true;
        }

        self.next_reactive_settle_action(REACTIVE_STREAM_IDLE_SETTLE_MS)
    }

    pub(super) fn note_background_work_updated(&mut self) -> ReactiveSettleAction {
        if self.turn.turn_in_flight || !self.turn.waiting_for_background_work {
            return ReactiveSettleAction::None;
        }

        self.next_reactive_settle_action(REACTIVE_AFTER_TASK_SETTLE_MS)
    }

    pub(super) fn settle_active_background_work(
        &mut self,
        bg_status: BackgroundTaskStatus,
        subagent_status: SubagentStatus,
        only_non_background_subagents: bool,
        now: u64,
    ) {
        let active_bg_ids: Vec<BackgroundTaskId> = self
            .subagent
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
                .subagent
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

        if self.subagent.subagents.has_active() {
            let settled_ids: Vec<SubagentId> = self
                .subagent
                .subagents
                .ordered_summaries()
                .into_iter()
                .filter(|summary| {
                    summary.status.is_active()
                        && (!only_non_background_subagents || !summary.is_background)
                })
                .map(|summary| summary.subagent_id)
                .collect();

            self.subagent.subagents.settle_active(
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

    pub(super) fn stamp_subagent_attribution(
        &self,
        subagent_id: Option<&SubagentId>,
        subagent_label: &mut Option<String>,
    ) {
        if subagent_label.is_none()
            && let Some(id) = subagent_id
            && let Some(label) = self.subagent.subagents.resolve_label(id)
        {
            *subagent_label = Some(label);
        }
    }

    pub(super) fn rebind_pending_interaction_subagent(
        &mut self,
        from: &SubagentId,
        to: &SubagentId,
        resolved_label: Option<&str>,
    ) {
        if self
            .interaction
            .interactions
            .rebind_subagent(from, to, resolved_label)
        {
            self.sync_pending_slots();
        }
    }

    pub(super) fn note_local_external_activity(&self) {
        self.last_local_activity_ms
            .store(now_ms(), Ordering::Relaxed);
    }
}

async fn poll_front_checkpoint(queue: &mut VecDeque<InFlightCheckpoint>) -> CheckpointWriteOutcome {
    match queue.front_mut() {
        Some(ckpt) => ckpt.future.as_mut().await,
        None => pending().await,
    }
}

async fn poll_client_rx(
    rx: &mut Option<mpsc::UnboundedReceiver<ClientEvent>>,
) -> Option<ClientEvent> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => pending().await,
    }
}

async fn poll_pin_opt<F: Future + ?Sized>(fut: &mut Option<Pin<Box<F>>>) -> F::Output {
    match fut.as_mut() {
        Some(active) => active.as_mut().await,
        None => pending().await,
    }
}

async fn poll_mapped_pin<T, F: Future + ?Sized>(
    slot: &mut Option<T>,
    project: impl FnOnce(&mut T) -> &mut Pin<Box<F>>,
) -> F::Output {
    match slot.as_mut() {
        Some(value) => project(value).as_mut().await,
        None => pending().await,
    }
}
