pub use nmd_protocol::chat::{RewindRuntimeOutcome, RewoundPromptDraft};

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use std::{fs, mem};

use base64::Engine;
use base64::engine::general_purpose::{
    STANDARD as BASE64_STANDARD, STANDARD_NO_PAD as BASE64_STANDARD_NO_PAD,
};
use nmd_protocol::chat::{
    ArtifactItem, ArtifactKind, ArtifactStatus, BACKGROUND_TASK_SETTLED_ID_PREFIX, BackgroundTask,
    BackgroundTaskItem, BackgroundTaskStatus, BlobRef, ChatConfigOption, ChatPatch, ChatPhase,
    ChatSnapshot, ConfigSelectOption, ConversationOutline, FileReference,
    MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID, NoticeItem, NoticeKind, NoticeLevel,
    PermissionOptionKind, PermissionPrompt, PlanStep, QuestionAnswerItem, QuestionAnswerOutcome,
    QuestionAnswerReceiptEntry, QuestionAnswerRequestKind, QuestionField, QuestionPrompt,
    QueuePauseReason, QueuedPromptItem, RewindCapabilities, RewindScope, SlashCommand,
    SubagentStatus, SubagentStopOutcome, SubagentStreamEvent, SubagentViewSnapshot, TranscriptItem,
    TurnCheckpointRecord, TurnOutcome, TurnStatusItem, UrlPrompt, UserMessageItem, ViewSlotPatch,
    ViewSlots, derive_last_model_activity_at_ms, normalize_question_receipt_entries,
    settle_turn_plan_steps,
};
use nmd_protocol::error::DomainErrorCode;
use nmd_protocol::id::{
    BackgroundTaskId, ChatId, ExternalChatId, ProviderId, SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_protocol::mcp::{McpServerConfig, PersistedMcpApprovals, normalize_mcp_server_key};
use nmd_protocol::provider::{ModelThoughtLevelsPolicy, ProviderKind};
use nmd_storage::blob_store::{BlobStore, MAX_IMAGE_BLOB_BYTES, sniff_image_media_type};
use nmd_storage::database::SqliteDatabase;
use nmd_storage::records::{ChatRecord, ChatRecordPatch};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use uuid::Uuid;

use crate::agent_client::{
    ArtifactUpsertData, ClientCapabilities, ClientEvent, InlineImageSource, PermissionDecision,
    PromptImagePayload, PromptOutcome, PromptStopReason, PromptSubmission, QuestionDecision,
    RewindChatRequest, SharedAgentClient, SubagentDelta, TranscriptEvent, TurnCheckpointKind,
    UrlDecision, is_nameable_prompt_text, normalize_chat_title,
};
use crate::error::RuntimeError;
use crate::external_sessions::jsonl::read_file_watermark;
use crate::external_sessions::{
    EXTERNAL_WATERMARK_FOLLOWUP_MS, EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
    LOCAL_WRITE_SUPPRESSION_MS, refresh_chat_sync_watermark,
    refresh_chat_sync_watermark_if_changed,
};
use crate::mcp_approvals::{
    McpApprovalStore, find_native_mcp_allow_option_id, inject_client_mcp_permission_options,
};
use crate::metrics_tracker::{
    MetricsUpdate, SessionMetricsTracker, parse_cached_turn_metrics, write_cached_turn_metrics,
};
use crate::prompt_queue::PromptQueue;
use crate::provider_ops::is_chat_phase_working;
use crate::subagent_coordinator::{
    DirtySubagentPersist, SubagentCoordinator, SubagentPageLookup, SubagentStreamHandle,
    load_dormant_subagent_page, load_subagent_tail_items, persist_dirty_subagents,
};
use crate::thought_level_memory::{
    ModelThoughtLevelMemory, SessionThoughtLevelTracker, is_thought_level_option,
    is_thought_level_option_id, resolve_model_switch_thought_level,
};
use crate::time::now_ms;
use crate::transcript_reducer::{MAX_INLINE_IMAGES_PER_ITEM, TranscriptReducer};
use crate::view_publisher::{TranscriptPersistencePlan, ViewPublisherConfig};

const REACTIVE_AFTER_TASK_SETTLE_MS: u64 = 3_500;
const REACTIVE_STREAM_IDLE_SETTLE_MS: u64 = 1_500;
const BACKGROUND_WORK_POLL_INTERVAL_MS: u64 = 1_500;

struct PendingPermission {
    prompt: PermissionPrompt,
    mcp_native_allow_option_id: Option<String>,
    responder: oneshot::Sender<PermissionDecision>,
}

struct PendingQuestion {
    prompt: QuestionPrompt,
    responder: oneshot::Sender<QuestionDecision>,
}

struct PendingUrl {
    prompt: UrlPrompt,
    responder: oneshot::Sender<UrlDecision>,
}

struct ChatCore {
    provider_id: ProviderId,
    provider_kind: ProviderKind,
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
    background_task_indices: HashMap<BackgroundTaskId, usize>,
    background_task_settled_indices: HashMap<BackgroundTaskId, usize>,
    background_tasks: HashMap<BackgroundTaskId, BackgroundTask>,
    artifact_indices: HashMap<String, usize>,
    pending_permissions: Vec<PendingPermission>,
    pending_questions: Vec<PendingQuestion>,
    pending_urls: Vec<PendingUrl>,
    pending_handoff_text: Option<String>,
    handoff_in_flight: Option<String>,
    turn_checkpoints: BTreeMap<u32, TurnCheckpointRecord>,
    metrics_tracker: SessionMetricsTracker,
    metrics_emit_scheduled: bool,
    thought_level_tracker: SessionThoughtLevelTracker,
    session_allowed_mcp_servers: HashSet<String>,
    mcp_approvals: Option<Arc<Mutex<McpApprovalStore>>>,
    auto_allow_mcp_in_auto_mode: bool,
    last_mode_id: Option<String>,
    driver_has_native_full_access: bool,
    full_access_active: bool,
    auto_title: String,
    custom_title: Option<String>,
    flush_scheduled: bool,
    closed: bool,
}

#[derive(Clone, Copy, Debug)]
struct ProviderChatPolicy {
    auto_allows_mcp_in_auto_mode: bool,
    supports_reactive_background_activity: bool,
    supports_client_side_full_access_overlay: bool,
    force_refresh_unsettled_subagents_on_open: bool,
    awaits_background_work_after_turn: bool,
    cancel_turn_stops_only_non_background_work: bool,
}

impl ProviderChatPolicy {
    const fn for_kind(kind: ProviderKind) -> Self {
        let is_antigravity = matches!(kind, ProviderKind::Antigravity);

        let supports_client_side_full_access_overlay = !matches!(
            kind,
            ProviderKind::Claude | ProviderKind::Codex | ProviderKind::Dsh
        );

        Self {
            auto_allows_mcp_in_auto_mode: is_antigravity,
            supports_reactive_background_activity: is_antigravity,
            supports_client_side_full_access_overlay,
            force_refresh_unsettled_subagents_on_open: is_antigravity,
            awaits_background_work_after_turn: is_antigravity,
            cancel_turn_stops_only_non_background_work: !is_antigravity,
        }
    }
}

impl ChatCore {
    fn policy(&self) -> ProviderChatPolicy {
        ProviderChatPolicy::for_kind(self.provider_kind)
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
        self.policy().auto_allows_mcp_in_auto_mode
            && self.auto_allow_mcp_in_auto_mode
            && self.is_in_auto_mode()
    }
}

fn drain_matching_mcp_pending_permissions(
    core: &mut ChatCore,
    mut matches_server_key: impl FnMut(&str) -> bool,
) -> bool {
    let mut remaining = Vec::with_capacity(core.pending_permissions.len());
    let mut approved_any = false;

    for pending in core.pending_permissions.drain(..) {
        let matched_allow = if !pending.prompt.is_question
            && let Some(target) = pending.prompt.mcp_target.as_ref()
            && let Some(server_key) = normalize_mcp_server_key(&target.server_name)
            && matches_server_key(&server_key)
        {
            pending
                .mcp_native_allow_option_id
                .clone()
                .or_else(|| find_native_mcp_allow_option_id(&pending.prompt.options))
        } else {
            None
        };

        if let Some(option_id) = matched_allow {
            let _ = pending
                .responder
                .send(PermissionDecision::Selected { option_id });

            approved_any = true;
        } else {
            remaining.push(pending);
        }
    }

    core.pending_permissions = remaining;

    approved_any
}

fn extract_selected_model_and_thought(
    options: &[ChatConfigOption],
) -> (Option<String>, Option<String>) {
    let model = options
        .iter()
        .find(|opt| {
            opt.id.eq_ignore_ascii_case("model")
                || opt
                    .category
                    .as_deref()
                    .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
        })
        .map(|opt| opt.current_value.trim().to_string())
        .filter(|val| !val.is_empty());

    let thought = options
        .iter()
        .find(|opt| is_thought_level_option(opt))
        .map(|opt| opt.current_value.trim().to_string())
        .filter(|val| !val.is_empty());

    (model, thought)
}

fn config_options_have_native_full_access(options: &[ChatConfigOption]) -> bool {
    options
        .iter()
        .find(|opt| opt.id == "mode" || opt.category.as_deref() == Some("mode"))
        .is_some_and(|opt| {
            opt.options
                .iter()
                .any(|choice| choice.value == "full-access" || choice.value == "danger-full-access")
        })
}

fn apply_client_full_access_overlay(
    options: &mut [ChatConfigOption],
    full_access_active: &mut bool,
) {
    if !*full_access_active {
        return;
    }

    for opt in options {
        if opt.id == "mode" || opt.category.as_deref() == Some("mode") {
            if opt.current_value == "plan" {
                *full_access_active = false;
            } else {
                if !opt
                    .options
                    .iter()
                    .any(|choice| choice.value == "full-access")
                {
                    opt.options.push(ConfigSelectOption {
                        value: "full-access".to_string(),
                        name: "Full access".to_string(),
                        description: Some(
                            "Auto-approve all tool permission requests without asking.".to_string(),
                        ),
                        is_custom: None,
                        is_favorite: None,
                    });
                }

                opt.current_value = "full-access".to_string();
            }
        }
    }
}

impl ChatCore {
    fn sync_pending_slots(&mut self) {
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

        let has_waiting = !perms.is_empty() || !questions.is_empty() || !urls.is_empty();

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
            && self.client.is_some()
            && matches!(
                self.publisher.slots().phase,
                ChatPhase::Ready | ChatPhase::Idle | ChatPhase::Error
            )
    }

    fn finish_streaming_blocks(&mut self) {
        self.publisher.finish_streaming_blocks();
    }

    fn cancel_all_pending_interactions(&mut self) {
        for pending in self.pending_permissions.drain(..) {
            let _ = pending.responder.send(PermissionDecision::Cancelled);
        }

        for pending in self.pending_questions.drain(..) {
            let _ = pending.responder.send(QuestionDecision::Cancelled);
        }

        for pending in self.pending_urls.drain(..) {
            let _ = pending.responder.send(UrlDecision::Cancelled);
        }

        self.sync_pending_slots();
    }

    fn has_pending_interactions(&self) -> bool {
        !self.pending_permissions.is_empty()
            || !self.pending_questions.is_empty()
            || !self.pending_urls.is_empty()
    }

    fn has_awaited_background_work(&self) -> bool {
        let has_active_bg = self
            .background_tasks
            .values()
            .any(BackgroundTask::is_active_awaited);

        has_active_bg || self.subagents.has_active()
    }

    fn has_in_progress_tool_calls(&self) -> bool {
        self.publisher.has_in_progress_tool_calls()
    }

    fn is_metrics_external_wait_active(&self) -> bool {
        self.has_in_progress_tool_calls()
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
            || self.has_in_progress_tool_calls()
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
            if !self.policy().supports_reactive_background_activity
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
            || self.has_in_progress_tool_calls()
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
            || self.has_in_progress_tool_calls()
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
            .filter(|(_, task)| task.is_active_awaited())
            .map(|(id, _)| id.clone())
            .collect();

        for task_id in active_bg_ids {
            if let Some(mut task) = self.background_tasks.get(&task_id).cloned() {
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

pub struct ActiveChatInit {
    pub record: ChatRecord,
    pub initial_items: Vec<TranscriptItem>,
    pub initial_slots: ViewSlots,
    pub capabilities: ClientCapabilities,
    pub client: Option<SharedAgentClient>,
    pub events_rx: Option<mpsc::UnboundedReceiver<ClientEvent>>,
    pub publisher_config: ViewPublisherConfig,
    pub db: Arc<Mutex<SqliteDatabase>>,
    pub blobs: Arc<BlobStore>,
    pub thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    pub mcp_approvals: Option<Arc<Mutex<McpApprovalStore>>>,
    pub auto_allow_mcp_in_auto_mode: bool,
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

struct ExternalSyncState {
    last_local_activity_ms: AtomicU64,
    allow_local_watermark_sync: AtomicBool,
    monitoring_enabled: AtomicBool,
}

impl ExternalSyncState {
    fn new() -> Self {
        Self {
            last_local_activity_ms: AtomicU64::new(0),
            allow_local_watermark_sync: AtomicBool::new(true),
            monitoring_enabled: AtomicBool::new(false),
        }
    }
}

/// Live chat execution host managing one conversation's state machine, streaming patches,
/// pending interactive approvals, prompt queue, and WAL persistence checkpoints.
pub struct ActiveChat {
    chat_id: ChatId,
    workspace_id: WorkspaceId,
    cwd: String,
    core: Mutex<ChatCore>,
    db: Arc<Mutex<SqliteDatabase>>,
    blobs: Arc<BlobStore>,
    tokio_handle: Mutex<Option<TokioHandle>>,
    config_mutation_lock: AsyncMutex<()>,
    checkpoint_lock: Mutex<()>,
    tasks: Mutex<ActiveChatTasks>,
    external_sync: Arc<ExternalSyncState>,
    host_observer_attached: AtomicBool,
    in_flight_subagent_loads: Mutex<HashSet<SubagentId>>,
}

impl ActiveChat {
    pub fn open(init: ActiveChatInit) -> Arc<Self> {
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
        } = init;

        let mut initial_items = initial_items;

        dismiss_superseded_artifact_reviews(&mut initial_items);

        let max_user_turn = max_user_message_turn(&initial_items);

        let mut background_task_indices = HashMap::new();
        let mut background_task_settled_indices = HashMap::new();
        let mut artifact_indices = HashMap::new();
        let mut seeded_plan_artifact: Option<ArtifactItem> = None;

        for (index, item) in initial_items.iter().enumerate() {
            match item {
                TranscriptItem::BackgroundTask(task) => {
                    if task.is_settlement_entry() {
                        background_task_settled_indices.insert(task.task_id.clone(), index);
                    } else {
                        background_task_indices.insert(task.task_id.clone(), index);
                    }
                }
                TranscriptItem::Artifact(artifact) => {
                    artifact_indices.insert(artifact.artifact_id.clone(), index);

                    if artifact.artifact_kind == ArtifactKind::Plan {
                        seeded_plan_artifact = Some((**artifact).clone());
                    }
                }
                _ => {}
            }
        }

        let mut subagents = SubagentCoordinator::new(record.chat_id.clone());

        if let Ok(stored_subagents) = db.lock().list_chat_subagents(&record.chat_id)
            && !stored_subagents.is_empty()
        {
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

        let mut full_access_active = !driver_has_native_full_access
            && ProviderChatPolicy::for_kind(record.provider_kind)
                .supports_client_side_full_access_overlay
            && record.last_mode_id.as_deref() == Some("full-access");

        apply_client_full_access_overlay(
            &mut initial_slots.config_options,
            &mut full_access_active,
        );

        if initial_slots.rewind_capabilities.is_none() {
            initial_slots.rewind_capabilities = Some(if client.is_some() {
                capabilities.rewind_capabilities()
            } else {
                RewindCapabilities::for_provider_kind(record.provider_kind)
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
            .unwrap_or_else(|| ProviderId::from(record.provider_kind.as_str()));

        let mut thought_level_tracker =
            SessionThoughtLevelTracker::new(resolved_provider_id.clone(), thought_level_memory);

        let (initial_model, initial_thought) =
            extract_selected_model_and_thought(&initial_slots.config_options);

        thought_level_tracker.seed_if_absent(initial_model.as_deref(), initial_thought.as_deref());

        let mut publisher = TranscriptReducer::new(
            record.chat_id.clone(),
            initial_items,
            initial_slots,
            publisher_config,
        );

        if !publisher.items().is_empty()
            && db
                .lock()
                .transcript_matches_contiguous_len(&record.chat_id, publisher.items().len())
                .unwrap_or(false)
        {
            publisher.mark_all_persisted();
        }

        let core = Mutex::new(ChatCore {
            provider_id: resolved_provider_id,
            provider_kind: record.provider_kind,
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
            background_task_indices,
            background_task_settled_indices,
            background_tasks: HashMap::new(),
            artifact_indices,
            pending_permissions: Vec::new(),
            pending_questions: Vec::new(),
            pending_urls: Vec::new(),
            pending_handoff_text: record.pending_handoff_text.clone(),
            handoff_in_flight: None,
            turn_checkpoints,
            metrics_tracker: SessionMetricsTracker::new(initial_metrics),
            metrics_emit_scheduled: false,
            thought_level_tracker,
            session_allowed_mcp_servers: HashSet::new(),
            mcp_approvals,
            auto_allow_mcp_in_auto_mode,
            last_mode_id: record.last_mode_id.clone(),
            driver_has_native_full_access,
            full_access_active,
            auto_title,
            custom_title,
            flush_scheduled: false,
            closed: false,
        });

        let active = Arc::new(Self {
            chat_id: record.chat_id,
            workspace_id: record.workspace_id,
            cwd: record.cwd,
            core,
            db,
            blobs,
            tokio_handle: Mutex::new(TokioHandle::try_current().ok()),
            config_mutation_lock: AsyncMutex::new(()),
            checkpoint_lock: Mutex::new(()),
            tasks: Mutex::new(ActiveChatTasks::default()),
            external_sync: Arc::new(ExternalSyncState::new()),
            host_observer_attached: AtomicBool::new(false),
            in_flight_subagent_loads: Mutex::new(HashSet::new()),
        });

        if let Some(rx) = events_rx {
            active.attach_event_stream(rx);
        }

        active
    }

    fn flush_subagent_persists(&self, dirty: &[DirtySubagentPersist]) {
        if dirty.is_empty() {
            return;
        }

        let failed = {
            let db = self.db.lock();

            persist_dirty_subagents(&db, &self.chat_id, dirty)
        };

        if !failed.is_empty() {
            self.core
                .lock()
                .subagents
                .restore_dirty_after_persist_failure(&failed);
        }
    }

    fn rehydrate_subagent_items_if_needed(
        &self,
        subagent_id: &SubagentId,
        only_for_initial_prompt: bool,
    ) -> Option<Vec<TranscriptItem>> {
        let needs_load = {
            let core = self.core.lock();

            if only_for_initial_prompt {
                core.subagents.needs_initial_prompt_rehydration(subagent_id)
            } else {
                core.subagents.needs_rehydration(subagent_id)
            }
        };

        if !needs_load {
            return None;
        }

        let db = self.db.lock();

        Some(load_subagent_tail_items(&db, &self.chat_id, subagent_id))
    }

    fn prepare_db_for_subagent_rebind(&self, from: &SubagentId, to: &SubagentId) {
        if from == to {
            return;
        }

        let dirty = self.core.lock().subagents.take_dirty_for_persist();

        let failed = {
            let db = self.db.lock();

            let failed = if dirty.is_empty() {
                Vec::new()
            } else {
                persist_dirty_subagents(&db, &self.chat_id, &dirty)
            };

            let _ = db.rebind_subagent_id(&self.chat_id, from, to);

            failed
        };

        if !failed.is_empty() {
            self.core
                .lock()
                .subagents
                .restore_dirty_after_persist_failure(&failed);
        }
    }

    pub fn open_subagent(
        &self,
        subagent_id: &SubagentId,
        page_size: Option<usize>,
    ) -> Option<(SubagentViewSnapshot, SubagentStreamHandle, bool)> {
        let rehydrated = self.rehydrate_subagent_items_if_needed(subagent_id, false);

        let (result, evicted) = {
            let mut core = self.core.lock();

            let force_refresh_unsettled = core.policy().force_refresh_unsettled_subagents_on_open;

            let res = core.subagents.open_stream(
                subagent_id,
                page_size,
                force_refresh_unsettled,
                rehydrated,
            );

            let evicted = core.subagents.take_pending_evicted_persists();

            (res, evicted)
        };

        self.flush_subagent_persists(&evicted);

        result
    }

    pub async fn load_subagent_history_if_needed(
        self: &Arc<Self>,
        subagent_id: SubagentId,
    ) -> Option<SubagentViewSnapshot> {
        struct InFlightSubagentLoadGuard<'a> {
            in_flight: &'a Mutex<HashSet<SubagentId>>,
            subagent_id: SubagentId,
        }

        impl Drop for InFlightSubagentLoadGuard<'_> {
            fn drop(&mut self) {
                self.in_flight.lock().remove(&self.subagent_id);
            }
        }

        {
            let mut in_flight = self.in_flight_subagent_loads.lock();

            if !in_flight.insert(subagent_id.clone()) {
                return None;
            }
        }

        let in_flight_guard = InFlightSubagentLoadGuard {
            in_flight: &self.in_flight_subagent_loads,
            subagent_id: subagent_id.clone(),
        };

        let (client, external_chat_id) = {
            let core = self.core.lock();

            (core.client.clone(), core.external_chat_id.clone())
        };

        let result = if let Some(client) = client {
            client
                .load_subagent_history(external_chat_id, subagent_id.clone())
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        drop(in_flight_guard);

        let mut history = result?;

        let persisted_event_images: Vec<Vec<BlobRef>> = history
            .events
            .iter_mut()
            .map(|ev| persist_transcript_event_images(&self.blobs, ev, Some(&self.cwd)))
            .collect();

        let rehydrated = if history.events.is_empty() {
            self.rehydrate_subagent_items_if_needed(&subagent_id, false)
        } else {
            None
        };

        let (snap, dirty) = {
            let mut core = self.core.lock();

            if core.closed {
                return None;
            }

            let now = now_ms();
            let main_turn = core.publisher.turn_counter();

            let ChatCore {
                publisher,
                subagents,
                ..
            } = &mut *core;

            let snap = subagents.apply_loaded_history(
                &subagent_id,
                history,
                persisted_event_images,
                main_turn,
                now,
                publisher,
                rehydrated,
            );

            publisher.flush();

            let dirty = subagents.take_dirty_for_persist();

            (snap, dirty)
        };

        self.flush_subagent_persists(&dirty);

        snap
    }

    pub fn load_subagent_page(
        &self,
        subagent_id: &SubagentId,
        before_index: usize,
        page_size: usize,
    ) -> Option<ChatSnapshot> {
        let summary = {
            let core = self.core.lock();

            match core
                .subagents
                .lookup_page_before(subagent_id, before_index, page_size)
            {
                SubagentPageLookup::Hot(snapshot) => return Some(*snapshot),
                SubagentPageLookup::Dormant(summary) => *summary,
                SubagentPageLookup::Missing => return None,
            }
        };

        load_dormant_subagent_page(
            &self.chat_id,
            subagent_id,
            &summary,
            before_index,
            page_size,
            &self.db.lock(),
        )
    }

    pub async fn stop_subagent(
        self: &Arc<Self>,
        subagent_id: SubagentId,
    ) -> Result<SubagentStopOutcome, RuntimeError> {
        let (client, external_chat_id, is_active) = {
            let core = self.core.lock();

            let active = core
                .subagents
                .get_summary(&subagent_id)
                .is_some_and(|summary| summary.status.is_active());

            (core.client.clone(), core.external_chat_id.clone(), active)
        };

        if !is_active {
            return Ok(SubagentStopOutcome::NotRunning);
        }

        let Some(client) = client else {
            return Ok(SubagentStopOutcome::NotRunning);
        };

        let outcome = client
            .stop_subagent(external_chat_id, subagent_id.clone())
            .await?;

        if outcome == SubagentStopOutcome::Stopped {
            let reschedule = {
                let mut core = self.core.lock();

                let now = now_ms();
                let main_turn = core.publisher.turn_counter();

                let mut delta = SubagentDelta::new(subagent_id);

                delta.status = Some(SubagentStatus::Stopped);
                delta.settled_at_ms = Some(now);
                delta.can_stop = Some(false);
                delta.current_operation = Some(None);

                let ChatCore {
                    publisher,
                    subagents,
                    ..
                } = &mut *core;

                subagents.upsert(delta, main_turn, now, publisher, None);
                publisher.flush();

                core.note_background_work_updated()
            };

            self.checkpoint_to_storage();

            if let ReactiveSettleAction::Schedule { epoch, delay_ms } = reschedule {
                self.schedule_reactive_settle(epoch, delay_ms);
            }
        }

        Ok(outcome)
    }

    pub async fn stop_background_task(
        self: &Arc<Self>,
        task_id: BackgroundTaskId,
    ) -> Result<SubagentStopOutcome, RuntimeError> {
        let (client, external_chat_id, is_active) = {
            let core = self.core.lock();

            let active = core.background_tasks.get(&task_id).is_some_and(|task| {
                matches!(
                    task.status,
                    BackgroundTaskStatus::Pending
                        | BackgroundTaskStatus::Running
                        | BackgroundTaskStatus::Stopping
                )
            });

            (core.client.clone(), core.external_chat_id.clone(), active)
        };

        if !is_active {
            return Ok(SubagentStopOutcome::NotRunning);
        }

        let Some(client) = client else {
            return Ok(SubagentStopOutcome::NotRunning);
        };

        let outcome = client
            .stop_background_task(external_chat_id, task_id.clone())
            .await?;

        if outcome == SubagentStopOutcome::Stopped {
            let reschedule = {
                let mut core = self.core.lock();

                let now = now_ms();

                if let Some(mut task) = core.background_tasks.get(&task_id).cloned() {
                    task.status = BackgroundTaskStatus::Stopped;
                    task.settled_at_ms = Some(now);
                    task.can_stop = Some(false);

                    upsert_background_task(&mut core, task, now);

                    core.publisher.flush();
                }

                core.note_background_work_updated()
            };

            self.checkpoint_to_storage();

            if let ReactiveSettleAction::Schedule { epoch, delay_ms } = reschedule {
                self.schedule_reactive_settle(epoch, delay_ms);
            }
        }

        Ok(outcome)
    }

    pub fn subscribe_subagent_events(&self) -> broadcast::Receiver<SubagentStreamEvent> {
        self.core.lock().subagents.subscribe_events()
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

    pub fn provider_id(&self) -> ProviderId {
        self.core.lock().provider_id.clone()
    }

    pub fn provider_kind(&self) -> ProviderKind {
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
        self.core.lock().client.is_some()
    }

    pub fn set_allow_local_external_watermark_sync(&self, allow: bool) {
        self.external_sync
            .allow_local_watermark_sync
            .store(allow, Ordering::Relaxed);
    }

    pub fn set_external_sync_monitoring_enabled(&self, enabled: bool) {
        self.external_sync
            .monitoring_enabled
            .store(enabled, Ordering::Relaxed);

        if !enabled {
            self.cancel_external_watermark_followup();
        }
    }

    fn is_external_sync_monitoring_enabled(&self) -> bool {
        self.external_sync
            .monitoring_enabled
            .load(Ordering::Relaxed)
    }

    pub fn note_local_external_activity(&self) {
        self.external_sync
            .last_local_activity_ms
            .store(now_ms(), Ordering::Relaxed);
    }

    /// Returns `true` while this live chat is actively running, settling background work, or
    /// within the short post-write suppression window so local harness disk writes do not look
    /// like external edits.
    pub fn is_likely_local_external_write(&self, check_now_ms: u64) -> bool {
        let last_activity = self
            .external_sync
            .last_local_activity_ms
            .load(Ordering::Relaxed);

        if last_activity > 0
            && check_now_ms.saturating_sub(last_activity) <= LOCAL_WRITE_SUPPRESSION_MS
        {
            return true;
        }

        let live_busy = {
            let core = self.core.lock();

            core.client.is_some()
                && (is_chat_phase_working(core.publisher.slots().phase)
                    || core.turn_in_flight
                    || core.waiting_for_background_work
                    || core.has_awaited_background_work()
                    || core.has_in_progress_tool_calls()
                    || core.has_pending_interactions()
                    || core.subagents.has_active())
        };

        if live_busy {
            return true;
        }

        let tasks = self.tasks.lock();

        tasks
            .turn
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
            || tasks
                .reactive_settle
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
    }

    pub fn record_local_external_write_and_followup(&self, force_enable_sync: bool) {
        if force_enable_sync {
            self.external_sync
                .allow_local_watermark_sync
                .store(true, Ordering::Relaxed);
        }

        if !self.is_external_sync_monitoring_enabled()
            || !self
                .external_sync
                .allow_local_watermark_sync
                .load(Ordering::Relaxed)
        {
            return;
        }

        self.note_local_external_activity();

        if refresh_chat_sync_watermark(&self.db.lock(), &self.chat_id, true).unwrap_or(false) {
            self.schedule_external_watermark_followup(self.chat_id.clone());
        }
    }

    fn cancel_external_watermark_followup(&self) {
        if let Some(handle) = self.tasks.lock().external_watermark.take() {
            handle.abort();
        }
    }

    pub(crate) fn set_tokio_handle(&self, handle: Option<TokioHandle>) {
        if let Some(handle) = handle {
            *self.tokio_handle.lock() = Some(handle);
        }
    }

    pub(crate) fn claim_host_observer_slot(&self) -> bool {
        !self.host_observer_attached.swap(true, Ordering::AcqRel)
    }

    fn resolve_tokio_handle(&self) -> Option<TokioHandle> {
        TokioHandle::try_current()
            .ok()
            .or_else(|| self.tokio_handle.lock().clone())
    }

    fn schedule_external_watermark_followup(&self, chat_id: ChatId) {
        self.cancel_external_watermark_followup();

        if !self.is_external_sync_monitoring_enabled()
            || !self
                .external_sync
                .allow_local_watermark_sync
                .load(Ordering::Relaxed)
        {
            return;
        }

        let Some(handle) = self.resolve_tokio_handle() else {
            return;
        };

        let followup_db = Arc::clone(&self.db);
        let sync_state = Arc::clone(&self.external_sync);

        let task = handle.spawn(async move {
            sleep(Duration::from_millis(EXTERNAL_WATERMARK_FOLLOWUP_MS)).await;

            if !sync_state.monitoring_enabled.load(Ordering::Relaxed)
                || !sync_state
                    .allow_local_watermark_sync
                    .load(Ordering::Relaxed)
            {
                return;
            }

            if refresh_chat_sync_watermark_if_changed(&followup_db.lock(), &chat_id, false)
                .unwrap_or(false)
            {
                sync_state
                    .last_local_activity_ms
                    .store(now_ms(), Ordering::Relaxed);
            }

            sleep(Duration::from_millis(
                EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
            ))
            .await;

            if !sync_state.monitoring_enabled.load(Ordering::Relaxed)
                || !sync_state
                    .allow_local_watermark_sync
                    .load(Ordering::Relaxed)
            {
                return;
            }

            let second_changed =
                refresh_chat_sync_watermark_if_changed(&followup_db.lock(), &chat_id, false)
                    .unwrap_or(false);

            if second_changed {
                sync_state
                    .last_local_activity_ms
                    .store(now_ms(), Ordering::Relaxed);

                sleep(Duration::from_millis(
                    EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
                ))
                .await;

                if sync_state.monitoring_enabled.load(Ordering::Relaxed)
                    && sync_state
                        .allow_local_watermark_sync
                        .load(Ordering::Relaxed)
                    && refresh_chat_sync_watermark_if_changed(&followup_db.lock(), &chat_id, false)
                        .unwrap_or(false)
                {
                    sync_state
                        .last_local_activity_ms
                        .store(now_ms(), Ordering::Relaxed);
                }
            }
        });

        self.tasks.lock().external_watermark = Some(task);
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
        self.core.lock().publisher.set_coalesce_ms(coalesce_ms);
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

    pub fn flush_now(&self) -> Option<ChatPatch> {
        let mut core = self.core.lock();

        core.flush_scheduled = false;

        core.publisher.flush()
    }

    pub fn sync_provider(
        &self,
        provider_id: ProviderId,
        provider_kind: ProviderKind,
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
                RewindCapabilities::for_provider_kind(provider_kind),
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
    ) -> Result<(), RuntimeError> {
        if text.trim().is_empty() && attachments.is_empty() && references.is_empty() {
            return Err(RuntimeError::invalid_request("Prompt cannot be empty"));
        }

        let start_immediately = {
            let mut core = self.core.lock();

            if core.closed {
                return Err(RuntimeError::not_ready("Chat is closed"));
            }

            if core.client.is_none() {
                return Err(RuntimeError::not_ready("Chat client is hibernated"));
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

                core.queue.enqueue(
                    Uuid::new_v4().to_string(),
                    text,
                    attachments,
                    refs_opt,
                    now_ms(),
                )?;

                core.sync_queue_slots();
                core.publisher.flush();

                None
            } else {
                Some((text, attachments, references))
            }
        };

        if let Some((prompt_text, prompt_attachments, prompt_refs)) = start_immediately {
            self.start_turn(prompt_text, prompt_attachments, prompt_refs)?;
        }

        Ok(())
    }

    pub async fn cancel_turn(&self) -> Result<(), RuntimeError> {
        self.cancel_reactive_settle();
        self.cancel_background_work_poller();

        let (client, external_chat_id, settled_background_wait) = {
            let mut core = self.core.lock();

            let Some(client) = core.client.clone() else {
                return Err(RuntimeError::not_ready("Chat client is not running"));
            };

            let phase = core.publisher.slots().phase;

            if !matches!(phase, ChatPhase::Prompting | ChatPhase::AwaitingPermission) {
                return Ok(());
            }

            core.cancel_all_pending_interactions();

            if core.waiting_for_background_work && !core.turn_in_flight {
                let ended_at_ms = now_ms();
                let started_at_ms = core.active_turn_started_at_ms.take().unwrap_or(ended_at_ms);
                let duration_ms = ended_at_ms.saturating_sub(started_at_ms);
                let turn = core.publisher.turn_counter();

                core.waiting_for_background_work = false;
                core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

                core.finish_streaming_blocks();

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
                    core.metrics_emit_scheduled = false;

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
            self.checkpoint_to_storage();
        }

        client.cancel_turn(external_chat_id).await
    }

    pub fn respond_permission(
        self: &Arc<Self>,
        permission_request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), RuntimeError> {
        let now = now_ms();

        let (reschedule, persisted_mcp_approvals): (
            Option<(u64, u64)>,
            Option<PersistedMcpApprovals>,
        ) = {
            let mut core = self.core.lock();

            let Some(pos) = core
                .pending_permissions
                .iter()
                .position(|entry| entry.prompt.permission_request_id == permission_request_id)
            else {
                return Err(RuntimeError::already_resolved(
                    "Permission request already resolved",
                ));
            };

            let pending = core.pending_permissions.remove(pos);

            let (forwarded_decision, newly_allowed_server_key, persisted_snapshot) = match decision
            {
                PermissionDecision::Selected { ref option_id }
                    if option_id == MCP_ALLOW_SESSION_OPTION_ID =>
                {
                    let native_allow = pending
                        .mcp_native_allow_option_id
                        .clone()
                        .or_else(|| find_native_mcp_allow_option_id(&pending.prompt.options));

                    let server_key = pending
                        .prompt
                        .mcp_target
                        .as_ref()
                        .and_then(|target| normalize_mcp_server_key(&target.server_name));

                    if let Some(ref key) = server_key {
                        core.session_allowed_mcp_servers.insert(key.clone());
                    }

                    let forwarded = match native_allow {
                        Some(id) => PermissionDecision::Selected { option_id: id },
                        None => PermissionDecision::Cancelled,
                    };

                    (forwarded, server_key, None)
                }
                PermissionDecision::Selected { ref option_id }
                    if option_id == MCP_ALLOW_ALWAYS_OPTION_ID =>
                {
                    let native_allow = pending
                        .mcp_native_allow_option_id
                        .clone()
                        .or_else(|| find_native_mcp_allow_option_id(&pending.prompt.options));

                    let server_name = pending
                        .prompt
                        .mcp_target
                        .as_ref()
                        .map(|target| target.server_name.clone());

                    let server_key = server_name.as_deref().and_then(normalize_mcp_server_key);

                    let persisted = if let Some(ref server) = server_name {
                        if let Some(ref store) = core.mcp_approvals {
                            let mut guard = store.lock();

                            guard.grant_always_allow(server, now);

                            Some(guard.to_persisted())
                        } else {
                            if let Some(ref key) = server_key {
                                core.session_allowed_mcp_servers.insert(key.clone());
                            }

                            None
                        }
                    } else {
                        None
                    };

                    let forwarded = match native_allow {
                        Some(id) => PermissionDecision::Selected { option_id: id },
                        None => PermissionDecision::Cancelled,
                    };

                    (forwarded, server_key, persisted)
                }
                other => (other, None, None),
            };

            let _ = pending.responder.send(forwarded_decision);

            if let Some(ref allowed_key) = newly_allowed_server_key {
                drain_matching_mcp_pending_permissions(&mut core, |key| key == allowed_key);
            }

            core.sync_metrics_external_wait(now);
            core.sync_pending_slots();
            core.publisher.flush();

            (
                core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS),
                persisted_snapshot,
            )
        };

        if let Some(persisted) = persisted_mcp_approvals
            && let Err(error) = self.db.lock().set_mcp_approvals(&persisted, now)
        {
            tracing::warn!(%error, "failed to persist mcp_approvals update");
        }

        if let Some((epoch, delay_ms)) = reschedule {
            self.schedule_reactive_settle(epoch, delay_ms);
        }

        Ok(())
    }

    pub fn revoke_session_mcp_server(&self, server_name: &str) {
        let Some(key) = normalize_mcp_server_key(server_name) else {
            return;
        };

        self.core.lock().session_allowed_mcp_servers.remove(&key);
    }

    pub fn clear_session_mcp_servers(&self) {
        self.core.lock().session_allowed_mcp_servers.clear();
    }

    /// Updates whether Antigravity Auto mode automatically approves all MCP tool calls.
    /// When enabled while already in Antigravity Auto mode, any queued MCP permission prompts
    /// are immediately auto-approved.
    pub fn set_auto_allow_mcp_in_auto_mode(self: &Arc<Self>, enabled: bool) {
        let reschedule = {
            let mut core = self.core.lock();

            core.auto_allow_mcp_in_auto_mode = enabled;

            if !core.should_auto_allow_all_mcp() {
                return;
            }

            let approved_any = drain_matching_mcp_pending_permissions(&mut core, |_| true);

            if !approved_any {
                return;
            }

            core.sync_metrics_external_wait(now_ms());
            core.sync_pending_slots();
            core.publisher.flush();

            core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
        };

        if let Some((epoch, delay_ms)) = reschedule {
            self.schedule_reactive_settle(epoch, delay_ms);
        }
    }

    /// Auto-approves any queued MCP permission prompts whose server has just been granted
    /// persistent approval (e.g., from another open chat).
    pub fn auto_approve_allowed_mcp_permissions(self: &Arc<Self>) {
        let reschedule = {
            let mut core = self.core.lock();

            let Some(store) = core.mcp_approvals.as_ref().map(Arc::clone) else {
                return;
            };

            let approved_any = {
                let guard = store.lock();

                drain_matching_mcp_pending_permissions(&mut core, |key| {
                    guard.is_always_allowed(key)
                })
            };

            if !approved_any {
                return;
            }

            core.sync_metrics_external_wait(now_ms());
            core.sync_pending_slots();
            core.publisher.flush();

            core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
        };

        if let Some((epoch, delay_ms)) = reschedule {
            self.schedule_reactive_settle(epoch, delay_ms);
        }
    }

    pub fn respond_question(
        self: &Arc<Self>,
        question_request_id: &str,
        decision: QuestionDecision,
    ) -> Result<(), RuntimeError> {
        let reschedule = {
            let mut core = self.core.lock();

            let Some(pos) = core
                .pending_questions
                .iter()
                .position(|entry| entry.prompt.question_request_id == question_request_id)
            else {
                return Err(RuntimeError::already_resolved(
                    "Question request already resolved",
                ));
            };

            let pending = core.pending_questions.remove(pos);

            let receipt =
                build_question_receipt(&pending.prompt, &decision, core.publisher.turn_counter());

            let _ = pending.responder.send(decision);

            core.publisher
                .push_item(TranscriptItem::QuestionAnswer(Box::new(receipt)));

            core.sync_metrics_external_wait(now_ms());
            core.sync_pending_slots();
            core.publisher.flush();

            core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
        };

        if let Some((epoch, delay_ms)) = reschedule {
            self.schedule_reactive_settle(epoch, delay_ms);
        }

        Ok(())
    }

    pub fn respond_url(
        self: &Arc<Self>,
        elicitation_request_id: &str,
        decision: UrlDecision,
    ) -> Result<(), RuntimeError> {
        let reschedule =
            {
                let mut core = self.core.lock();

                let Some(pos) = core.pending_urls.iter().position(|entry| {
                    entry.prompt.elicitation_request_id == elicitation_request_id
                }) else {
                    return Err(RuntimeError::already_resolved(
                        "URL request already resolved",
                    ));
                };

                let pending = core.pending_urls.remove(pos);

                let outcome = match decision {
                    UrlDecision::Accepted => QuestionAnswerOutcome::Accepted,
                    UrlDecision::Declined => QuestionAnswerOutcome::Declined,
                    UrlDecision::Cancelled => QuestionAnswerOutcome::Cancelled,
                };

                let receipt = QuestionAnswerItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn: core.publisher.turn_counter(),
                    request_kind: QuestionAnswerRequestKind::Url,
                    title: Some(pending.prompt.message.clone()),
                    entries: Vec::new(),
                    outcome,
                    url: Some(pending.prompt.url.clone()),
                    display_host: Some(pending.prompt.display_host.clone()),
                    elicitation_id: Some(pending.prompt.elicitation_id.clone()),
                    completed_at_ms: Some(now_ms()),
                    created_at_ms: now_ms(),
                };

                let _ = pending.responder.send(decision);

                core.publisher
                    .push_item(TranscriptItem::QuestionAnswer(Box::new(receipt)));

                core.sync_metrics_external_wait(now_ms());
                core.sync_pending_slots();
                core.publisher.flush();

                core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
            };

        if let Some((epoch, delay_ms)) = reschedule {
            self.schedule_reactive_settle(epoch, delay_ms);
        }

        Ok(())
    }

    pub async fn rewind_to_turn(
        &self,
        target_turn: u32,
        scope: RewindScope,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<RewindRuntimeOutcome, RuntimeError> {
        let (client, request, restored_prompt) = {
            let core = self.core.lock();

            if core.closed {
                return Err(RuntimeError::not_ready("Chat is closed"));
            }

            if is_chat_phase_working(core.publisher.slots().phase) {
                return Err(RuntimeError::busy("Cannot rewind while a turn is running"));
            }

            let Some(client) = core.client.clone() else {
                return Err(RuntimeError::not_ready("Chat client is not running"));
            };

            let rewind_caps = core.capabilities.rewind_capabilities();

            if !rewind_caps.supports_scope(scope) {
                return Err(RuntimeError::invalid_request(
                    "Selected rewind mode is not supported by this provider",
                ));
            }

            let user_msg = core
                .publisher
                .items()
                .iter()
                .find_map(|item| match item {
                    TranscriptItem::UserMessage(msg) if msg.turn == target_turn => Some(msg),
                    _ => None,
                })
                .ok_or_else(|| {
                    RuntimeError::not_found(format!("Turn {target_turn} not found in chat"))
                })?;

            let restored_prompt = RewoundPromptDraft {
                text: user_msg.text.clone(),
                attachments: user_msg.attachments.clone(),
                references: user_msg.references.clone().unwrap_or_default(),
            };

            let turns_to_rollback = core
                .publisher
                .items()
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::UserMessage(msg) if msg.turn >= target_turn => Some(msg.turn),
                    _ => None,
                })
                .collect::<HashSet<_>>()
                .len();

            let target_cp = core.turn_checkpoints.get(&target_turn);

            let previous_assistant_message_id = core
                .turn_checkpoints
                .range(..target_turn)
                .rev()
                .find_map(|(_, cp)| cp.assistant_message_id.clone());

            let req = RewindChatRequest {
                external_chat_id: core.external_chat_id.clone(),
                cwd: self.cwd.clone(),
                additional_dirs,
                mcp_servers,
                scope,
                target_turn,
                turns_to_rollback,
                target_user_message_id: target_cp.and_then(|cp| cp.user_message_id.clone()),
                previous_assistant_message_id,
                target_remote_turn_id: target_cp.and_then(|cp| cp.remote_turn_id.clone()),
            };

            (client, req, restored_prompt)
        };

        let client_outcome = client.rewind_chat(request).await?;

        if scope.includes_conversation() {
            let (chat_id, has_external_file, monitoring_enabled) = {
                let _checkpoint_guard = self.checkpoint_lock.lock();

                let (chat_id, new_ext_id, transcript_plan, checkpoints) = {
                    let mut core = self.core.lock();

                    core.publisher.truncate_from_turn(target_turn);
                    core.rebuild_background_task_indices();

                    core.active_turn_started_at_ms = None;

                    let ChatCore {
                        publisher,
                        subagents,
                        ..
                    } = &mut *core;

                    subagents.truncate_from_turn(target_turn, publisher);

                    core.background_tasks
                        .retain(|_, task| task.turn < target_turn);

                    core.turn_checkpoints.retain(|&turn, _| turn < target_turn);

                    let bg_tasks: Vec<BackgroundTask> =
                        core.background_tasks.values().cloned().collect();

                    core.publisher
                        .replace_slot(ViewSlotPatch::BackgroundTasks(bg_tasks));

                    core.turn_plan_updated = false;

                    core.publisher.replace_slot(ViewSlotPatch::Plan(Vec::new()));

                    let remaining_plan_artifact =
                        latest_plan_artifact_from_items(core.publisher.items());

                    core.publisher
                        .replace_slot(ViewSlotPatch::LatestPlanArtifact(remaining_plan_artifact));

                    core.publisher.replace_slot(ViewSlotPatch::Usage(None));
                    core.publisher.replace_slot(ViewSlotPatch::LastError(None));

                    core.publisher
                        .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));

                    let derived_activity = derive_last_model_activity_at_ms(core.publisher.items());

                    core.publisher
                        .replace_slot(ViewSlotPatch::LastModelActivityAtMs(derived_activity));

                    if core.publisher.items().is_empty()
                        && let MetricsUpdate::EmitNow(metrics) =
                            core.metrics_tracker.clear_settled_metrics()
                    {
                        core.metrics_emit_scheduled = false;

                        core.publisher
                            .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
                    }

                    core.publisher
                        .replace_slot(ViewSlotPatch::Phase(ChatPhase::Ready));

                    if let Some(new_ext) = client_outcome.new_external_chat_id.clone() {
                        core.external_chat_id = new_ext;
                    }

                    if let Some(mut options) = client_outcome.config_options.clone()
                        && !options.is_empty()
                    {
                        core.driver_has_native_full_access =
                            config_options_have_native_full_access(&options);

                        apply_client_full_access_overlay(
                            &mut options,
                            &mut core.full_access_active,
                        );

                        core.publisher
                            .replace_slot(ViewSlotPatch::ConfigOptions(options));
                    }

                    if let Some(commands) = client_outcome.commands.clone()
                        && !commands.is_empty()
                    {
                        core.publisher
                            .replace_slot(ViewSlotPatch::Commands(commands));
                    }

                    core.flush_scheduled = false;

                    core.publisher.flush();

                    let transcript_plan = core.publisher.take_persistence_plan();

                    (
                        self.chat_id.clone(),
                        client_outcome.new_external_chat_id.clone(),
                        transcript_plan,
                        core.turn_checkpoints.clone(),
                    )
                };

                let db = self.db.lock();

                let transcript_failed =
                    apply_transcript_persistence_plan(&db, &chat_id, &transcript_plan);

                let monitoring_enabled = self.is_external_sync_monitoring_enabled();

                let mut has_external_file = false;

                if let Ok(Some(mut record)) = db.get_chat(&chat_id) {
                    if let Some(new_ext) = new_ext_id {
                        record.external_chat_id = new_ext;
                    }

                    let rewind_now = now_ms();

                    record.backend_meta.turn_checkpoints = checkpoints;

                    if monitoring_enabled
                        && let Some(import_meta) = record.backend_meta.external_import.as_mut()
                    {
                        import_meta.last_local_write_at_ms = Some(rewind_now);

                        if let Some(file_path) = import_meta.file_path.as_deref() {
                            if let Some(disk) = read_file_watermark(Path::new(file_path)) {
                                import_meta.synced_mtime_ms = Some(disk.mtime_ms);
                                import_meta.synced_size_bytes = Some(disk.size_bytes);
                                import_meta.dismissed_mtime_ms = None;
                                import_meta.dismissed_size_bytes = None;
                            }

                            has_external_file = true;
                        }
                    }

                    record.usage = None;
                    record.plan = Vec::new();
                    record.updated_at_ms = rewind_now;

                    let _ = db.upsert_chat(&record);
                }

                drop(db);

                if transcript_failed {
                    self.core.lock().publisher.mark_full_replace_needed();
                }

                (chat_id, has_external_file, monitoring_enabled)
            };

            self.external_sync
                .allow_local_watermark_sync
                .store(true, Ordering::Relaxed);

            if monitoring_enabled {
                self.note_local_external_activity();

                if has_external_file {
                    self.schedule_external_watermark_followup(chat_id);
                }
            }
        }

        Ok(RewindRuntimeOutcome {
            scope,
            target_turn,
            restored_prompt: scope.includes_conversation().then_some(restored_prompt),
            files_changed: client_outcome.files_changed,
            insertions: client_outcome.insertions,
            deletions: client_outcome.deletions,
        })
    }

    pub async fn set_mode(&self, mode_id: String) -> Result<(), RuntimeError> {
        let _config_guard = self.config_mutation_lock.lock().await;

        let (client, external_chat_id, chat_id, client_side_full_access, leave_plan_mode) = {
            let core = self.core.lock();

            if is_chat_phase_working(core.publisher.slots().phase) {
                return Err(RuntimeError::invalid_request(
                    "Permissions cannot be changed while the agent is working",
                ));
            }

            let Some(client) = core.client.clone() else {
                return Err(RuntimeError::not_ready("Chat client is not running"));
            };

            let mode_opt = core
                .publisher
                .slots()
                .config_options
                .iter()
                .find(|opt| opt.id == "mode" || opt.category.as_deref() == Some("mode"));

            let use_client_side_full_access = mode_id == "full-access"
                && !core.driver_has_native_full_access
                && core.policy().supports_client_side_full_access_overlay;

            let leave_plan = if use_client_side_full_access
                && mode_opt.is_some_and(|opt| opt.current_value == "plan")
            {
                mode_opt.and_then(|opt| {
                    ["auto", "default", "ask"]
                        .iter()
                        .find_map(|preferred| {
                            opt.options
                                .iter()
                                .find(|choice| choice.value == *preferred)
                                .map(|choice| choice.value.clone())
                        })
                        .or_else(|| {
                            opt.options
                                .iter()
                                .find(|choice| {
                                    choice.value != "plan" && choice.value != "full-access"
                                })
                                .map(|choice| choice.value.clone())
                        })
                })
            } else {
                None
            };

            (
                client,
                core.external_chat_id.clone(),
                self.chat_id.clone(),
                use_client_side_full_access,
                leave_plan,
            )
        };

        if client_side_full_access {
            if let Some(non_plan_mode) = leave_plan_mode {
                client.set_mode(external_chat_id, non_plan_mode).await?;
            }
        } else {
            client.set_mode(external_chat_id, mode_id.clone()).await?;
        }

        {
            let mut core = self.core.lock();

            core.full_access_active = client_side_full_access;
            core.last_mode_id = Some(mode_id.clone());

            let mut options = core.publisher.slots().config_options.clone();
            let mut updated = false;

            for opt in &mut options {
                if opt.id == "mode" || opt.category.as_deref() == Some("mode") {
                    if client_side_full_access
                        && !opt
                            .options
                            .iter()
                            .any(|choice| choice.value == "full-access")
                    {
                        opt.options.push(ConfigSelectOption {
                            value: "full-access".to_string(),
                            name: "Full access".to_string(),
                            description: Some(
                                "Auto-approve all tool permission requests without asking."
                                    .to_string(),
                            ),
                            is_custom: None,
                            is_favorite: None,
                        });

                        updated = true;
                    }

                    if opt.current_value != mode_id {
                        opt.current_value = mode_id.clone();
                        updated = true;
                    }
                }
            }

            if updated {
                core.publisher
                    .replace_slot(ViewSlotPatch::ConfigOptions(options));

                core.publisher.flush();
            }
        }

        let patch = ChatRecordPatch {
            last_mode_id: Some(Some(mode_id)),
            updated_at_ms: Some(now_ms()),
            ..ChatRecordPatch::default()
        };

        let _ = self.db.lock().update_chat(&chat_id, &patch);

        self.record_local_external_write_and_followup(false);

        Ok(())
    }

    pub fn clear_session_sticky_thought_level(&self, model_slug: &str) {
        self.core
            .lock()
            .thought_level_tracker
            .clear_for_model(model_slug);
    }

    pub fn clear_all_session_sticky_thought_levels(&self) {
        self.core
            .lock()
            .thought_level_tracker
            .clear_all_session_sticky();
    }

    pub async fn set_config_option(
        &self,
        config_id: String,
        value: String,
    ) -> Result<(), RuntimeError> {
        self.set_config_option_with_options(config_id, value, true, true)
            .await
    }

    /// Updates a chat config option with explicit control over whether the change records into
    /// cross-chat sticky thought-level memory (`record_manual`) and whether switching `model`
    /// automatically dispatches a follow-up thought-level sync (`sync_thought_on_model_switch`).
    pub async fn set_config_option_with_options(
        &self,
        config_id: String,
        value: String,
        record_manual: bool,
        sync_thought_on_model_switch: bool,
    ) -> Result<(), RuntimeError> {
        let _config_guard = self.config_mutation_lock.lock().await;

        let (
            client,
            external_chat_id,
            chat_id,
            provider_id,
            is_model_change,
            is_mode_change,
            is_thought_change,
        ) = {
            let core = self.core.lock();

            let current_options = &core.publisher.slots().config_options;

            let matched_option = current_options
                .iter()
                .find(|opt| opt.id.eq_ignore_ascii_case(&config_id));

            let is_model_change = config_id.eq_ignore_ascii_case("model")
                || matched_option.is_some_and(|opt| {
                    opt.category
                        .as_deref()
                        .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
                });

            let is_mode_change = config_id.eq_ignore_ascii_case("mode")
                || matched_option.is_some_and(|opt| {
                    opt.category
                        .as_deref()
                        .is_some_and(|cat| cat.eq_ignore_ascii_case("mode"))
                });

            if is_mode_change && is_chat_phase_working(core.publisher.slots().phase) {
                return Err(RuntimeError::invalid_request(
                    "Permissions cannot be changed while the agent is working",
                ));
            }

            let Some(client) = core.client.clone() else {
                return Err(RuntimeError::not_ready("Chat client is not running"));
            };

            let is_thought_change = is_thought_level_option_id(&config_id)
                || matched_option.is_some_and(is_thought_level_option);

            (
                client,
                core.external_chat_id.clone(),
                self.chat_id.clone(),
                core.provider_id.clone(),
                is_model_change,
                is_mode_change,
                is_thought_change,
            )
        };

        let mut updated = client
            .set_config_option(external_chat_id.clone(), config_id.clone(), value.clone())
            .await?;

        let mut synced_thought_value: Option<String> = None;

        {
            let mut core = self.core.lock();

            if !updated.is_empty() {
                core.driver_has_native_full_access =
                    config_options_have_native_full_access(&updated);

                apply_client_full_access_overlay(&mut updated, &mut core.full_access_active);

                core.publisher
                    .replace_slot(ViewSlotPatch::ConfigOptions(updated.clone()));

                core.publisher.flush();
            } else {
                let mut local_options = core.publisher.slots().config_options.clone();

                if let Some(opt) = local_options
                    .iter_mut()
                    .find(|opt| opt.id.eq_ignore_ascii_case(&config_id))
                    && opt.current_value != value
                {
                    opt.current_value = value.clone();

                    core.publisher
                        .replace_slot(ViewSlotPatch::ConfigOptions(local_options));

                    core.publisher.flush();
                }
            }
        }

        if is_thought_change {
            let mut core = self.core.lock();

            let (active_model, _) =
                extract_selected_model_and_thought(&core.publisher.slots().config_options);

            if record_manual {
                core.thought_level_tracker
                    .record_manual_selection(active_model.as_deref(), Some(&value));
            } else {
                core.thought_level_tracker
                    .seed_if_absent(active_model.as_deref(), Some(&value));
            }
        } else if is_model_change && sync_thought_on_model_switch {
            let provider_settings = self
                .db
                .lock()
                .get_provider(&provider_id)
                .ok()
                .flatten()
                .and_then(|provider| provider.models);

            let spec = provider_settings
                .as_ref()
                .and_then(|settings| settings.thought_level_spec(&value));

            let is_disabled =
                spec.is_some_and(|s| s.supported == ModelThoughtLevelsPolicy::Disabled);

            let custom_supported: Option<Vec<String>> = match spec.map(|s| &s.supported) {
                Some(ModelThoughtLevelsPolicy::Custom { levels }) => {
                    let values: Vec<String> = levels
                        .iter()
                        .map(|opt| opt.value.trim().to_string())
                        .filter(|val| !val.is_empty())
                        .collect();

                    (!values.is_empty()).then_some(values)
                }
                _ => None,
            };

            let follow_up_plan = if is_disabled {
                None
            } else {
                let mut core = self.core.lock();

                let native_thought = core
                    .publisher
                    .slots()
                    .config_options
                    .iter()
                    .find(|opt| is_thought_level_option(opt))
                    .map(|thought_opt| {
                        let native_supported = if thought_opt.options.is_empty() {
                            None
                        } else {
                            Some(
                                thought_opt
                                    .options
                                    .iter()
                                    .map(|choice| choice.value.clone())
                                    .collect::<Vec<_>>(),
                            )
                        };

                        (
                            thought_opt.id.clone(),
                            thought_opt.current_value.clone(),
                            native_supported,
                        )
                    });

                let effective_target = match (native_thought, custom_supported) {
                    (Some((thought_id, current_thought, _)), Some(custom)) => {
                        Some((thought_id, current_thought, Some(custom)))
                    }
                    (Some((thought_id, current_thought, native_supported)), None) => {
                        Some((thought_id, current_thought, native_supported))
                    }
                    (None, Some(custom)) => {
                        Some(("thought_level".to_string(), String::new(), Some(custom)))
                    }
                    (None, None) => None,
                };

                effective_target.map(|(thought_id, current_thought, supported)| {
                    let sticky = core.thought_level_tracker.get_sticky(Some(&value));

                    (thought_id, current_thought, sticky, supported)
                })
            };

            if let Some((thought_id, current_thought, sticky, supported)) = follow_up_plan {
                let target_thought = resolve_model_switch_thought_level(
                    Some(&value),
                    provider_settings.as_ref(),
                    sticky.as_deref(),
                    None,
                    None,
                    supported.as_deref(),
                );

                if let Some(target) = target_thought {
                    if target != current_thought {
                        match client
                            .set_config_option(external_chat_id, thought_id.clone(), target.clone())
                            .await
                        {
                            Ok(mut follow_up_options) => {
                                let mut core = self.core.lock();

                                if !follow_up_options.is_empty() {
                                    core.driver_has_native_full_access =
                                        config_options_have_native_full_access(&follow_up_options);

                                    apply_client_full_access_overlay(
                                        &mut follow_up_options,
                                        &mut core.full_access_active,
                                    );

                                    core.publisher.replace_slot(ViewSlotPatch::ConfigOptions(
                                        follow_up_options,
                                    ));
                                } else {
                                    let mut local_options =
                                        core.publisher.slots().config_options.clone();

                                    if let Some(opt) = local_options
                                        .iter_mut()
                                        .find(|opt| opt.id.eq_ignore_ascii_case(&thought_id))
                                    {
                                        opt.current_value = target.clone();
                                    }

                                    core.publisher
                                        .replace_slot(ViewSlotPatch::ConfigOptions(local_options));
                                }

                                core.thought_level_tracker
                                    .seed_if_absent(Some(&value), Some(&target));

                                core.publisher.flush();

                                synced_thought_value = Some(target);
                            }
                            Err(err) => {
                                tracing::debug!(
                                    chat_id = chat_id.as_str(),
                                    model = value.as_str(),
                                    thought_id = thought_id.as_str(),
                                    target = target.as_str(),
                                    error = %err,
                                    "failed to sync sticky thought level after model switch"
                                );
                            }
                        }
                    } else {
                        self.core
                            .lock()
                            .thought_level_tracker
                            .seed_if_absent(Some(&value), Some(&target));

                        synced_thought_value = Some(target);
                    }
                } else if !current_thought.trim().is_empty() {
                    self.core
                        .lock()
                        .thought_level_tracker
                        .seed_if_absent(Some(&value), Some(&current_thought));

                    synced_thought_value = Some(current_thought);
                }
            }
        }

        let mut patch = ChatRecordPatch::default();
        let mut persist_patch = false;

        if is_model_change {
            patch.last_model_id = Some(Some(value));

            if let Some(thought) = synced_thought_value {
                patch.last_thought_level = Some(Some(thought));
            }

            persist_patch = true;
        } else if is_thought_change {
            patch.last_thought_level = Some(Some(value));
            persist_patch = true;
        } else if is_mode_change {
            patch.last_mode_id = Some(Some(value));
            persist_patch = true;
        }

        if persist_patch {
            patch.updated_at_ms = Some(now_ms());

            let _ = self.db.lock().update_chat(&chat_id, &patch);
        }

        self.record_local_external_write_and_followup(false);

        Ok(())
    }

    pub fn remove_queued_prompt(self: &Arc<Self>, id: &str) -> bool {
        let (removed, next) = {
            let mut core = self.core.lock();

            let removed = core.queue.remove(id);

            if !removed {
                return false;
            }

            let popped = if core.is_ready_for_turn() {
                core.queue.pop_next()
            } else {
                None
            };

            core.sync_queue_slots();
            core.publisher.flush();

            (true, popped)
        };

        if let Some(item) = next {
            let _ = self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            );
        }

        removed
    }

    pub fn pause_queue(&self) {
        let mut core = self.core.lock();

        if core.queue.is_empty() {
            return;
        }

        core.queue.pause(QueuePauseReason::Manual);
        core.sync_queue_slots();
        core.publisher.flush();
    }

    pub fn clear_queue(&self) {
        let mut core = self.core.lock();

        if core.queue.is_empty() && core.queue.paused_reason().is_none() {
            return;
        }

        core.queue.clear();
        core.sync_queue_slots();
        core.publisher.flush();
    }

    pub fn set_queued_prompt_editing(
        self: &Arc<Self>,
        id: &str,
        editing: bool,
    ) -> Result<bool, RuntimeError> {
        let (updated, next) = {
            let mut core = self.core.lock();

            let updated = core.queue.set_editing(id, editing);

            if !updated {
                return Ok(false);
            }

            let popped = if !editing && core.is_ready_for_turn() {
                core.queue.pop_next()
            } else {
                None
            };

            core.sync_queue_slots();
            core.publisher.flush();

            (true, popped)
        };

        if let Some(item) = next {
            self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            )?;
        }

        Ok(updated)
    }

    pub fn clear_queued_prompt_editing(self: &Arc<Self>) -> Result<bool, RuntimeError> {
        let editing_ids: Vec<String> = {
            let core = self.core.lock();

            core.publisher
                .slots()
                .queued_prompts
                .as_ref()
                .map(|list| {
                    list.iter()
                        .filter(|entry| entry.editing == Some(true))
                        .map(|entry| entry.id.clone())
                        .collect()
                })
                .unwrap_or_default()
        };

        let mut cleared_any = false;

        for id in editing_ids {
            if self.set_queued_prompt_editing(&id, false)? {
                cleared_any = true;
            }
        }

        Ok(cleared_any)
    }

    pub fn update_queued_prompt(
        self: &Arc<Self>,
        id: &str,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<bool, RuntimeError> {
        if text.trim().is_empty() && attachments.is_empty() && references.is_empty() {
            return Err(RuntimeError::invalid_request("Prompt cannot be empty"));
        }

        let (updated, next) = {
            let mut core = self.core.lock();

            let refs_opt = (!references.is_empty()).then_some(references);
            let updated = core.queue.update_item(id, text, attachments, refs_opt);

            if !updated {
                return Ok(false);
            }

            let popped = if core.is_ready_for_turn() {
                core.queue.pop_next()
            } else {
                None
            };

            core.sync_queue_slots();
            core.publisher.flush();

            (true, popped)
        };

        if let Some(item) = next {
            self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            )?;
        }

        Ok(updated)
    }

    pub fn move_queued_prompt(&self, id: &str, delta: isize) -> bool {
        let mut core = self.core.lock();

        let moved = core.queue.move_item(id, delta);

        if moved {
            core.sync_queue_slots();
            core.publisher.flush();
        }

        moved
    }

    /// Sends a queued prompt immediately, cancelling any active turn before launching it.
    pub async fn steer_queued_prompt(self: &Arc<Self>, id: &str) -> Result<(), RuntimeError> {
        enum SteerPlan {
            StartNow(QueuedPromptItem),
            CancelThenRun {
                client: SharedAgentClient,
                external_chat_id: ExternalChatId,
            },
        }

        let plan = {
            let mut core = self.core.lock();

            if core.closed {
                return Err(RuntimeError::not_ready("Chat is closed"));
            }

            let Some(client) = core.client.clone() else {
                return Err(RuntimeError::not_ready("Chat client is hibernated"));
            };

            if core.queue.is_editing(id) {
                return Err(RuntimeError::busy(
                    "Finish editing this queued prompt before sending it",
                ));
            }

            match core.publisher.slots().phase {
                ChatPhase::Ready | ChatPhase::Idle | ChatPhase::Error => {
                    let Some(item) = core.queue.take(id) else {
                        return Ok(());
                    };

                    core.sync_queue_slots();
                    core.publisher.flush();

                    SteerPlan::StartNow(item)
                }
                ChatPhase::Prompting | ChatPhase::AwaitingPermission => {
                    if core.pending_steer.is_some() {
                        return Err(RuntimeError::busy("Another prompt is already steering"));
                    }

                    let Some(item) = core.queue.take(id) else {
                        return Ok(());
                    };

                    core.cancel_all_pending_interactions();

                    if core.waiting_for_background_work && !core.turn_in_flight {
                        core.waiting_for_background_work = false;

                        core.reactive_activity_epoch =
                            core.reactive_activity_epoch.saturating_add(1);

                        core.sync_queue_slots();
                        core.publisher.flush();

                        SteerPlan::StartNow(item)
                    } else {
                        core.pending_steer = Some(item);

                        core.publisher
                            .replace_slot(ViewSlotPatch::Phase(ChatPhase::Cancelling));

                        core.sync_queue_slots();
                        core.publisher.flush();

                        SteerPlan::CancelThenRun {
                            client,
                            external_chat_id: core.external_chat_id.clone(),
                        }
                    }
                }
                ChatPhase::Cancelling | ChatPhase::Starting | ChatPhase::Replaying => {
                    return Err(RuntimeError::busy(
                        "Wait for the current transition to finish before steering",
                    ));
                }
                ChatPhase::AuthRequired | ChatPhase::Closed => {
                    return Err(RuntimeError::not_ready("Chat is not ready to send prompts"));
                }
            }
        };

        match plan {
            SteerPlan::StartNow(item) => self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            ),
            SteerPlan::CancelThenRun {
                client,
                external_chat_id,
            } => {
                if let Err(err) = client.cancel_turn(external_chat_id).await {
                    let mut core = self.core.lock();

                    if let Some(steered) = core.pending_steer.take() {
                        core.queue.push_front(steered);

                        if core.publisher.slots().phase == ChatPhase::Cancelling
                            && core.active_turn_started_at_ms.is_some()
                        {
                            core.publisher
                                .replace_slot(ViewSlotPatch::Phase(ChatPhase::Prompting));
                        }

                        core.sync_queue_slots();
                        core.publisher.flush();

                        return Err(err);
                    }
                }

                Ok(())
            }
        }
    }

    /// Cancels an active turn and immediately runs a freshly submitted prompt once settled.
    pub async fn steer_prompt(
        self: &Arc<Self>,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), RuntimeError> {
        if text.trim().is_empty() && attachments.is_empty() && references.is_empty() {
            return Err(RuntimeError::invalid_request("Prompt cannot be empty"));
        }

        let cancel_target = {
            let mut core = self.core.lock();

            if core.closed {
                return Err(RuntimeError::not_ready("Chat is closed"));
            }

            let Some(client) = core.client.clone() else {
                return Err(RuntimeError::not_ready("Chat client is hibernated"));
            };

            let phase = core.publisher.slots().phase;

            if matches!(phase, ChatPhase::Prompting | ChatPhase::AwaitingPermission)
                && core.pending_steer.is_none()
            {
                if core.waiting_for_background_work && !core.turn_in_flight {
                    core.waiting_for_background_work = false;
                    core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

                    core.cancel_all_pending_interactions();

                    drop(core);

                    self.cancel_reactive_settle();
                    self.cancel_background_work_poller();

                    return self.start_turn(text, attachments, references);
                }

                let item = QueuedPromptItem {
                    id: Uuid::new_v4().to_string(),
                    text,
                    attachments,
                    references: (!references.is_empty()).then_some(references),
                    created_at_ms: now_ms(),
                    editing: None,
                };

                core.pending_steer = Some(item);

                core.cancel_all_pending_interactions();

                core.publisher
                    .replace_slot(ViewSlotPatch::Phase(ChatPhase::Cancelling));

                core.publisher.flush();

                Some((client, core.external_chat_id.clone()))
            } else {
                drop(core);

                return self.submit_prompt(text, attachments, references);
            }
        };

        if let Some((client, external_chat_id)) = cancel_target
            && let Err(err) = client.cancel_turn(external_chat_id).await
        {
            let mut core = self.core.lock();

            if let Some(steered) = core.pending_steer.take() {
                core.queue.push_front(steered);

                if core.publisher.slots().phase == ChatPhase::Cancelling
                    && core.active_turn_started_at_ms.is_some()
                {
                    core.publisher
                        .replace_slot(ViewSlotPatch::Phase(ChatPhase::Prompting));
                }

                core.sync_queue_slots();
                core.publisher.flush();

                return Err(err);
            }
        }

        Ok(())
    }

    pub fn resume_queue(self: &Arc<Self>) -> Result<(), RuntimeError> {
        let next = {
            let mut core = self.core.lock();

            core.queue.resume();
            core.sync_queue_slots();

            let popped = if core.is_ready_for_turn() {
                core.queue.pop_next()
            } else {
                None
            };

            if popped.is_some() {
                core.sync_queue_slots();
            }

            core.publisher.flush();

            popped
        };

        if let Some(item) = next {
            self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            )?;
        }

        Ok(())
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

            core.closed = mark_closed;
            core.pending_steer = None;
            core.turn_in_flight = false;
            core.waiting_for_background_work = false;
            core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

            core.cancel_all_pending_interactions();
            core.finish_streaming_blocks();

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
                core.metrics_emit_scheduled = false;

                core.publisher
                    .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
            }

            core.publisher
                .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));

            core.publisher
                .replace_slot(ViewSlotPatch::Phase(final_phase));

            core.publisher.flush();

            core.client.take()
        };

        if persist_checkpoint {
            let _ = self.tasks.lock().background_checkpoint.take();

            self.checkpoint_to_storage();
        } else {
            let pending_checkpoint = self.tasks.lock().background_checkpoint.take();

            if let Some(handle) = pending_checkpoint {
                let _ = handle.await;
            }

            // Wait for any earlier background checkpoint already past the `core.closed` check.
            drop(self.checkpoint_lock.lock());
        }

        if let Some(client) = client {
            client.close().await;

            if persist_checkpoint {
                self.record_local_external_write_and_followup(false);
            }
        }
    }

    fn start_turn(
        self: &Arc<Self>,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), RuntimeError> {
        let runtime_handle = self
            .resolve_tokio_handle()
            .ok_or_else(|| RuntimeError::not_ready("Tokio runtime is unavailable"))?;

        self.cancel_reactive_settle();
        self.cancel_background_work_poller();

        self.external_sync
            .allow_local_watermark_sync
            .store(true, Ordering::Relaxed);

        self.note_local_external_activity();

        let started_at_ms = now_ms();

        // Decode and Base64-encode prompt image blobs BEFORE locking `ChatCore` so disk I/O and
        // encoding never stall concurrent UI reads or the event pump.
        let encoded_images = if attachments.is_empty() || !self.is_live() {
            Vec::new()
        } else {
            load_prompt_images(&self.blobs, &attachments)
        };

        let (client, external_chat_id, images, submission_text, title_prompt) = {
            let mut core = self.core.lock();

            let Some(client) = core.client.clone() else {
                return Err(RuntimeError::not_ready("Chat client is not running"));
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

            core.finish_streaming_blocks();

            settle_pending_artifact_reviews(&mut core, ArtifactStatus::Dismissed);

            core.publisher
                .push_item(TranscriptItem::UserMessage(Box::new(user_item)));

            core.active_turn_started_at_ms = Some(started_at_ms);

            if let MetricsUpdate::EmitNow(metrics) =
                core.metrics_tracker.begin_turn(turn, started_at_ms)
            {
                core.metrics_emit_scheduled = false;

                core.publisher
                    .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
            }

            core.publisher
                .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(Some(started_at_ms)));

            core.publisher
                .replace_slot(ViewSlotPatch::Phase(ChatPhase::Prompting));

            core.publisher.replace_slot(ViewSlotPatch::LastError(None));
            core.publisher.flush();

            (
                client,
                core.external_chat_id.clone(),
                encoded_images,
                submission_text,
                title_prompt,
            )
        };

        let submission = PromptSubmission {
            text: submission_text,
            images,
            references,
            title_prompt,
        };

        let active = Arc::clone(self);

        let handle = runtime_handle.spawn(async move {
            // Wait for any in-flight model/effort/mode update to complete before dispatching the
            // prompt so sending a message right after switching models never uses the old model.
            let config_barrier = active.config_mutation_lock.lock().await;

            drop(config_barrier);

            let result = client.send_prompt(external_chat_id, submission).await;

            // Ensure every `ClientEvent` enqueued before `send_prompt` resolved is processed
            // before finalizing streaming blocks, pushing `TurnStatus`, or starting queued work.
            active.drain_pending_events().await;
            active.finish_turn(result, started_at_ms);
        });

        self.tasks.lock().turn = Some(handle);

        self.schedule_background_checkpoint();

        Ok(())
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

                    if core.closed
                        || core.turn_in_flight
                        || !core.waiting_for_background_work
                        || !core.has_awaited_background_work()
                    {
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

            active.try_settle_reactive_turn(expected_epoch);
        });

        self.tasks.lock().reactive_settle = Some(handle);
    }

    fn try_settle_reactive_turn(self: &Arc<Self>, expected_epoch: u64) {
        let ended_at_ms = now_ms();

        let (settled, next_queued, clear_persisted_handoff_chat) = {
            let mut core = self.core.lock();

            if core.closed
                || core.turn_in_flight
                || !core.waiting_for_background_work
                || core.reactive_activity_epoch != expected_epoch
                || core.has_awaited_background_work()
                || core.has_in_progress_tool_calls()
                || core.has_pending_interactions()
            {
                return;
            }

            core.waiting_for_background_work = false;

            core.finish_streaming_blocks();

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
                core.metrics_emit_scheduled = false;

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
        self.checkpoint_to_storage();

        if let Some(chat_id) = clear_persisted_handoff_chat {
            let patch = ChatRecordPatch {
                pending_handoff_text: Some(None),
                ..ChatRecordPatch::default()
            };

            let _ = self.db.lock().update_chat(&chat_id, &patch);
        }

        if let Some(item) = next_queued {
            let _ = self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            );
        }
    }

    fn finish_turn(
        self: &Arc<Self>,
        result: Result<PromptOutcome, RuntimeError>,
        started_at_ms: u64,
    ) {
        let ended_at_ms = now_ms();
        let duration_ms = ended_at_ms.saturating_sub(started_at_ms);

        let (next_queued, clear_persisted_handoff_chat, held_for_background) = {
            let mut core = self.core.lock();

            if core.closed {
                return;
            }

            core.turn_in_flight = false;

            core.finish_streaming_blocks();
            core.cancel_all_pending_interactions();

            let turn = core.publisher.turn_counter();
            let was_cancelling = core.publisher.slots().phase == ChatPhase::Cancelling;

            if let Ok(outcome) = &result
                && !matches!(outcome.stop_reason, PromptStopReason::Cancelled)
                && !was_cancelling
                && core.pending_steer.is_none()
                && core.policy().awaits_background_work_after_turn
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

                (None, None, true)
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
                                notice_kind: NoticeKind::General,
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
                    let only_non_bg = core.policy().cancel_turn_stops_only_non_background_work;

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
                    core.metrics_emit_scheduled = false;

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

                (popped, clear_handoff_chat, false)
            }
        };

        self.checkpoint_to_storage();

        if held_for_background {
            self.start_background_work_poller();

            return;
        }

        if let Some(chat_id) = clear_persisted_handoff_chat {
            let patch = ChatRecordPatch {
                pending_handoff_text: Some(None),
                ..ChatRecordPatch::default()
            };

            let _ = self.db.lock().update_chat(&chat_id, &patch);
        }

        if let Some(item) = next_queued {
            let _ = self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            );
        }
    }

    async fn drain_pending_events(&self) {
        let sync_tx = self
            .tasks
            .lock()
            .pump
            .as_ref()
            .map(|pump| pump.sync_tx.clone());

        let Some(sync_tx) = sync_tx else {
            return;
        };

        let (ack_tx, ack_rx) = oneshot::channel();

        if sync_tx.send(ack_tx).is_ok() {
            let _ = ack_rx.await;
        }
    }

    fn attach_event_stream(self: &Arc<Self>, mut rx: mpsc::UnboundedReceiver<ClientEvent>) {
        if let Ok(handle) = TokioHandle::try_current() {
            *self.tokio_handle.lock() = Some(handle);
        }

        let Some(runtime_handle) = self.resolve_tokio_handle() else {
            return;
        };

        let active = Arc::clone(self);

        let (sync_tx, mut sync_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();

        let task = runtime_handle.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    maybe_event = rx.recv() => {
                        match maybe_event {
                            Some(event) => active.handle_client_event(event),
                            None => break,
                        }
                    }

                    maybe_ack = sync_rx.recv() => {
                        let Some(ack) = maybe_ack else {
                            break;
                        };

                        while let Ok(event) = rx.try_recv() {
                            active.handle_client_event(event);
                        }

                        let _ = ack.send(());
                    }
                }
            }
        });

        self.tasks.lock().pump = Some(EventPump { task, sync_tx });
    }

    fn flush_throttled_metrics(&self) {
        let mut core = self.core.lock();

        core.metrics_emit_scheduled = false;

        if core.closed {
            return;
        }

        if let MetricsUpdate::EmitNow(metrics) = core.metrics_tracker.flush_scheduled(now_ms()) {
            core.publisher
                .replace_slot(ViewSlotPatch::TurnMetrics(metrics));

            core.publisher.flush();
        }
    }

    fn handle_client_event(self: &Arc<Self>, mut event: ClientEvent) {
        if self
            .external_sync
            .allow_local_watermark_sync
            .load(Ordering::Relaxed)
        {
            self.note_local_external_activity();
        }

        let mut flush_immediately = false;
        let mut schedule_coalesced_flush = false;
        let mut schedule_metrics_delay_ms: Option<u64> = None;
        let mut checkpoint_needed = false;
        let mut auto_title_persist: Option<(ChatId, String, Option<u64>)> = None;
        let mut reactive_settle_action = ReactiveSettleAction::None;
        let mut ensure_bg_poller = false;
        let mut cancel_bg_poller = false;

        let persisted_images = match &mut event {
            ClientEvent::AssistantImage(source) => {
                let cwd = matches!(source, InlineImageSource::LocalFile { .. })
                    .then_some(self.cwd.as_str());

                persist_inline_image(&self.blobs, source, cwd)
                    .into_iter()
                    .collect()
            }
            ClientEvent::ToolCallUpdated(update) if !update.images.is_empty() => {
                let raw_images = mem::take(&mut update.images);

                let needs_cwd = raw_images
                    .iter()
                    .any(|src| matches!(src, InlineImageSource::LocalFile { .. }));

                let cwd = needs_cwd.then_some(self.cwd.as_str());

                persist_inline_images(&self.blobs, &raw_images, cwd)
            }
            ClientEvent::SubagentTranscript { event: inner, .. } => {
                persist_transcript_event_images(&self.blobs, inner, Some(self.cwd.as_str()))
            }
            _ => Vec::new(),
        };

        let rehydrated_subagent_items = match &event {
            ClientEvent::SubagentUpserted(delta)
                if delta
                    .initial_prompt
                    .as_deref()
                    .is_some_and(|prompt| !prompt.trim().is_empty()) =>
            {
                self.rehydrate_subagent_items_if_needed(&delta.subagent_id, true)
            }
            ClientEvent::SubagentTranscript { subagent_id, .. } => {
                self.rehydrate_subagent_items_if_needed(subagent_id, false)
            }
            ClientEvent::SubagentRebound {
                from_subagent_id,
                to_subagent_id,
            } => {
                self.prepare_db_for_subagent_rebind(from_subagent_id, to_subagent_id);

                None
            }
            _ => None,
        };

        let mut pending_evicted_subagents = Vec::new();

        {
            let mut core = self.core.lock();

            if core.closed {
                return;
            }

            let now = now_ms();

            match event {
                ClientEvent::AssistantTextDelta { delta } => {
                    reactive_settle_action =
                        core.note_reactive_model_activity(now, &mut flush_immediately);

                    let metrics_update = core.metrics_tracker.record_model_text_chunk(&delta, now);

                    apply_metrics_update(
                        &mut core,
                        metrics_update,
                        &mut flush_immediately,
                        &mut schedule_metrics_delay_ms,
                    );

                    let outcome = core.publisher.apply_event(
                        TranscriptEvent::AssistantTextDelta(delta),
                        Vec::new(),
                        now,
                    );

                    flush_immediately |= outcome.flush_immediately;
                    schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                    checkpoint_needed |= outcome.checkpoint_needed;
                }
                ClientEvent::AssistantImage(source) => {
                    if !persisted_images.is_empty() {
                        reactive_settle_action =
                            core.note_reactive_model_activity(now, &mut flush_immediately);

                        let outcome = core.publisher.apply_event(
                            TranscriptEvent::AssistantImage(source),
                            persisted_images,
                            now,
                        );

                        flush_immediately |= outcome.flush_immediately;
                        schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                        checkpoint_needed |= outcome.checkpoint_needed;
                    }
                }
                ClientEvent::ThoughtTextDelta { delta } => {
                    reactive_settle_action =
                        core.note_reactive_model_activity(now, &mut flush_immediately);

                    let metrics_update =
                        core.metrics_tracker.record_thought_text_chunk(&delta, now);

                    apply_metrics_update(
                        &mut core,
                        metrics_update,
                        &mut flush_immediately,
                        &mut schedule_metrics_delay_ms,
                    );

                    let outcome = core.publisher.apply_event(
                        TranscriptEvent::ThoughtTextDelta(delta),
                        Vec::new(),
                        now,
                    );

                    flush_immediately |= outcome.flush_immediately;
                    schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                    checkpoint_needed |= outcome.checkpoint_needed;
                }
                ClientEvent::ToolInputDelta { delta } => {
                    let metrics_update = core.metrics_tracker.record_tool_input_chunk(&delta, now);

                    apply_metrics_update(
                        &mut core,
                        metrics_update,
                        &mut flush_immediately,
                        &mut schedule_metrics_delay_ms,
                    );
                }
                ClientEvent::ToolCallStarted {
                    tool_call_id,
                    name,
                    title,
                    tool_kind,
                    status,
                    locations,
                    input_text,
                } => {
                    let metrics_update = core.metrics_tracker.record_tool_call_activity(now);

                    apply_metrics_update(
                        &mut core,
                        metrics_update,
                        &mut flush_immediately,
                        &mut schedule_metrics_delay_ms,
                    );

                    let outcome = core.publisher.apply_event(
                        TranscriptEvent::ToolCallStarted {
                            tool_call_id,
                            name,
                            title,
                            tool_kind,
                            status,
                            locations,
                            input_text,
                        },
                        Vec::new(),
                        now,
                    );

                    core.sync_metrics_external_wait(now);

                    reactive_settle_action =
                        core.note_reactive_model_activity(now, &mut flush_immediately);

                    flush_immediately |= outcome.flush_immediately;
                    schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                    checkpoint_needed |= outcome.checkpoint_needed;
                }
                ClientEvent::ToolCallUpdated(update) => {
                    let outcome = core.publisher.apply_event(
                        TranscriptEvent::ToolCallUpdated(update),
                        persisted_images,
                        now,
                    );

                    core.sync_metrics_external_wait(now);

                    reactive_settle_action =
                        core.note_reactive_model_activity(now, &mut flush_immediately);

                    flush_immediately |= outcome.flush_immediately;
                    schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                    checkpoint_needed |= outcome.checkpoint_needed;
                }
                ClientEvent::PlanUpdated(steps) => {
                    core.turn_plan_updated = !steps.is_empty();

                    core.publisher.replace_slot(ViewSlotPatch::Plan(steps));

                    flush_immediately = true;
                }
                ClientEvent::ArtifactUpserted(artifact) => {
                    upsert_artifact(&mut core, artifact, now);

                    flush_immediately = true;
                    checkpoint_needed = true;
                }
                ClientEvent::CommandsUpdated(commands) => {
                    core.publisher
                        .replace_slot(ViewSlotPatch::Commands(commands));

                    flush_immediately = true;
                }
                ClientEvent::ConfigOptionsUpdated(mut options) => {
                    core.driver_has_native_full_access =
                        config_options_have_native_full_access(&options);

                    apply_client_full_access_overlay(&mut options, &mut core.full_access_active);

                    let (active_model, active_thought) =
                        extract_selected_model_and_thought(&options);

                    core.thought_level_tracker
                        .seed_if_absent(active_model.as_deref(), active_thought.as_deref());

                    core.publisher
                        .replace_slot(ViewSlotPatch::ConfigOptions(options));

                    flush_immediately = true;
                }
                ClientEvent::ModeChanged { mode_id } => {
                    if mode_id == "plan" {
                        core.full_access_active = false;
                    }

                    let effective_mode = if core.full_access_active {
                        "full-access".to_string()
                    } else {
                        mode_id
                    };

                    core.last_mode_id = Some(effective_mode.clone());

                    let mut options = core.publisher.slots().config_options.clone();

                    for opt in &mut options {
                        if opt.id == "mode" || opt.category.as_deref() == Some("mode") {
                            opt.current_value = effective_mode.clone();
                        }
                    }

                    core.publisher
                        .replace_slot(ViewSlotPatch::ConfigOptions(options));

                    flush_immediately = true;
                }
                ClientEvent::SessionInfoUpdated {
                    title,
                    updated_at_ms,
                } => {
                    if let Some(raw_title) = title {
                        let normalized = normalize_chat_title(&raw_title);

                        if !normalized.is_empty() && core.auto_title != normalized {
                            core.auto_title = normalized.clone();

                            if core.custom_title.is_none()
                                && core.publisher.slots().title != normalized
                            {
                                core.publisher
                                    .replace_slot(ViewSlotPatch::Title(normalized.clone()));

                                flush_immediately = true;
                            }

                            auto_title_persist =
                                Some((self.chat_id.clone(), normalized, updated_at_ms));
                        }
                    }
                }
                ClientEvent::UsageUpdated(usage) => {
                    core.publisher
                        .replace_slot(ViewSlotPatch::Usage(Some(usage)));

                    schedule_coalesced_flush = true;
                }
                ClientEvent::TurnUsageMetrics(sample) => {
                    let metrics_update = core.metrics_tracker.record_usage_sample(&sample, now);

                    apply_metrics_update(
                        &mut core,
                        metrics_update,
                        &mut flush_immediately,
                        &mut schedule_metrics_delay_ms,
                    );
                }
                ClientEvent::SubagentUpserted(delta) => {
                    let is_terminal = delta.status.is_some_and(SubagentStatus::is_terminal);
                    let main_turn = core.publisher.turn_counter();

                    let ChatCore {
                        publisher,
                        subagents,
                        ..
                    } = &mut *core;

                    subagents.upsert(delta, main_turn, now, publisher, rehydrated_subagent_items);

                    core.sync_metrics_external_wait(now);

                    reactive_settle_action = core.note_background_work_updated();

                    if core.waiting_for_background_work
                        && !core.turn_in_flight
                        && core.has_awaited_background_work()
                    {
                        ensure_bg_poller = true;
                    }

                    flush_immediately = true;

                    if is_terminal {
                        checkpoint_needed = true;
                    }
                }
                ClientEvent::SubagentTranscript {
                    subagent_id,
                    parent_subagent_id,
                    event: inner,
                } => {
                    let main_turn = core.publisher.turn_counter();

                    let ChatCore {
                        publisher,
                        subagents,
                        ..
                    } = &mut *core;

                    subagents.apply_transcript_event(
                        &subagent_id,
                        parent_subagent_id,
                        inner,
                        persisted_images,
                        main_turn,
                        now,
                        publisher,
                        rehydrated_subagent_items,
                    );

                    schedule_coalesced_flush = true;
                }
                ClientEvent::SubagentRebound {
                    from_subagent_id,
                    to_subagent_id,
                } => {
                    let resolved_label = {
                        let ChatCore {
                            publisher,
                            subagents,
                            ..
                        } = &mut *core;

                        subagents.rebind(&from_subagent_id, &to_subagent_id, now, publisher)
                    };

                    core.rebind_pending_interaction_subagent(
                        &from_subagent_id,
                        &to_subagent_id,
                        resolved_label.as_deref(),
                    );

                    flush_immediately = true;
                    checkpoint_needed = true;
                }
                ClientEvent::BackgroundTaskUpserted(task) => {
                    upsert_background_task(&mut core, task, now);

                    core.sync_metrics_external_wait(now);

                    reactive_settle_action = core.note_background_work_updated();

                    if core.waiting_for_background_work
                        && !core.turn_in_flight
                        && core.has_awaited_background_work()
                    {
                        ensure_bg_poller = true;
                    }

                    flush_immediately = true;
                }
                ClientEvent::BackgroundTaskRebound {
                    from_task_id,
                    to_task_id,
                } => {
                    rebind_background_task(&mut core, &from_task_id, &to_task_id);

                    core.sync_metrics_external_wait(now);

                    reactive_settle_action = core.note_background_work_updated();
                    flush_immediately = true;
                }
                ClientEvent::PermissionRequested {
                    mut prompt,
                    responder,
                } => {
                    core.stamp_subagent_attribution(
                        prompt.subagent_id.as_ref(),
                        &mut prompt.subagent_label,
                    );

                    if core.full_access_active
                        && let Some(allow_opt) = prompt
                            .options
                            .iter()
                            .find(|opt| opt.kind == PermissionOptionKind::AllowAlways)
                            .or_else(|| {
                                prompt
                                    .options
                                    .iter()
                                    .find(|opt| opt.kind == PermissionOptionKind::AllowOnce)
                            })
                    {
                        let _ = responder.send(PermissionDecision::Selected {
                            option_id: allow_opt.option_id.clone(),
                        });
                    } else if !prompt.is_question
                        && let Some(mcp_target) = prompt.mcp_target.as_ref()
                        && let Some(native_allow_id) =
                            find_native_mcp_allow_option_id(&prompt.options)
                    {
                        let server_key = normalize_mcp_server_key(&mcp_target.server_name);

                        let already_allowed = core.should_auto_allow_all_mcp()
                            || server_key.as_deref().is_some_and(|key| {
                                core.session_allowed_mcp_servers.contains(key)
                                    || core
                                        .mcp_approvals
                                        .as_ref()
                                        .is_some_and(|store| store.lock().is_always_allowed(key))
                            });

                        if already_allowed {
                            let _ = responder.send(PermissionDecision::Selected {
                                option_id: native_allow_id,
                            });
                        } else {
                            prompt.options = inject_client_mcp_permission_options(prompt.options);

                            core.metrics_tracker.pause_generation(now);

                            core.pending_permissions.push(PendingPermission {
                                prompt,
                                mcp_native_allow_option_id: Some(native_allow_id),
                                responder,
                            });

                            core.sync_pending_slots();

                            reactive_settle_action = ReactiveSettleAction::Cancel;
                            flush_immediately = true;
                        }
                    } else {
                        core.metrics_tracker.pause_generation(now);

                        core.pending_permissions.push(PendingPermission {
                            prompt,
                            mcp_native_allow_option_id: None,
                            responder,
                        });

                        core.sync_pending_slots();

                        reactive_settle_action = ReactiveSettleAction::Cancel;
                        flush_immediately = true;
                    }
                }
                ClientEvent::QuestionRequested {
                    mut prompt,
                    responder,
                } => {
                    core.stamp_subagent_attribution(
                        prompt.subagent_id.as_ref(),
                        &mut prompt.subagent_label,
                    );

                    core.metrics_tracker.pause_generation(now);

                    core.pending_questions
                        .push(PendingQuestion { prompt, responder });

                    core.sync_pending_slots();

                    reactive_settle_action = ReactiveSettleAction::Cancel;
                    flush_immediately = true;
                }
                ClientEvent::UrlRequested {
                    mut prompt,
                    responder,
                } => {
                    core.stamp_subagent_attribution(
                        prompt.subagent_id.as_ref(),
                        &mut prompt.subagent_label,
                    );

                    core.metrics_tracker.pause_generation(now);

                    core.pending_urls.push(PendingUrl { prompt, responder });
                    core.sync_pending_slots();

                    reactive_settle_action = ReactiveSettleAction::Cancel;
                    flush_immediately = true;
                }
                ClientEvent::UrlCompleted { elicitation_id } => {
                    core.pending_urls
                        .retain(|entry| entry.prompt.elicitation_id != elicitation_id);

                    core.sync_metrics_external_wait(now);
                    core.sync_pending_slots();

                    if let Some((epoch, delay_ms)) =
                        core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
                    {
                        reactive_settle_action = ReactiveSettleAction::Schedule { epoch, delay_ms };
                    }

                    flush_immediately = true;
                }
                ClientEvent::TurnCheckpointRecorded { kind, id } => {
                    let turn = core.publisher.turn_counter();

                    if turn > 0 && !id.trim().is_empty() {
                        let entry = core.turn_checkpoints.entry(turn).or_default();

                        match kind {
                            TurnCheckpointKind::UserMessage => {
                                if entry.user_message_id.is_none() {
                                    entry.user_message_id = Some(id);
                                    checkpoint_needed = true;
                                }
                            }
                            TurnCheckpointKind::AssistantMessage => {
                                if entry.assistant_message_id.as_deref() != Some(id.as_str()) {
                                    entry.assistant_message_id = Some(id);
                                    checkpoint_needed = true;
                                }
                            }
                            TurnCheckpointKind::RemoteTurn => {
                                if entry.remote_turn_id.is_none() {
                                    entry.remote_turn_id = Some(id);
                                    checkpoint_needed = true;
                                }
                            }
                        }
                    }
                }
                ClientEvent::ContextCompacted { message } => {
                    core.finish_streaming_blocks();

                    let turn = core.publisher.turn_counter().max(1);

                    let already_trailing_compacted = matches!(
                        core.publisher.items().last(),
                        Some(TranscriptItem::Notice(notice))
                            if notice.notice_kind == NoticeKind::ContextCompacted
                                && notice.turn == turn
                    );

                    if !already_trailing_compacted {
                        let text = message
                            .as_deref()
                            .map(str::trim)
                            .filter(|val| !val.is_empty())
                            .unwrap_or("Conversation compacted")
                            .to_string();

                        core.publisher
                            .push_item(TranscriptItem::Notice(Box::new(NoticeItem {
                                id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                                turn,
                                level: NoticeLevel::Info,
                                notice_kind: NoticeKind::ContextCompacted,
                                message: text,
                                created_at_ms: now,
                            })));

                        flush_immediately = true;
                        checkpoint_needed = true;
                    }
                }
                ClientEvent::Disconnected { reason } => {
                    core.turn_in_flight = false;
                    core.waiting_for_background_work = false;
                    core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

                    core.cancel_all_pending_interactions();
                    core.finish_streaming_blocks();

                    core.settle_active_background_work(
                        BackgroundTaskStatus::Stopped,
                        SubagentStatus::Unknown,
                        false,
                        now,
                    );

                    reactive_settle_action = ReactiveSettleAction::Cancel;
                    cancel_bg_poller = true;

                    if let MetricsUpdate::EmitNow(metrics) =
                        core.metrics_tracker.settle_turn(TurnOutcome::Error, now)
                    {
                        core.metrics_emit_scheduled = false;

                        core.publisher
                            .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
                    }

                    core.client = None;

                    if core.publisher.slots().phase != ChatPhase::Closed {
                        let disconnect_turn = core.publisher.turn_counter();

                        core.publisher
                            .replace_slot(ViewSlotPatch::LastError(Some(reason.clone())));

                        core.publisher
                            .push_item(TranscriptItem::Notice(Box::new(NoticeItem {
                                id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                                turn: disconnect_turn,
                                level: NoticeLevel::Error,
                                notice_kind: NoticeKind::General,
                                message: reason,
                                created_at_ms: now_ms(),
                            })));

                        core.publisher
                            .replace_slot(ViewSlotPatch::Phase(ChatPhase::Error));
                    }

                    flush_immediately = true;
                    checkpoint_needed = true;
                }
            }

            if let Some(wait_ms) = schedule_metrics_delay_ms
                && !core.metrics_emit_scheduled
                && let Some(runtime_handle) = self.resolve_tokio_handle()
            {
                core.metrics_emit_scheduled = true;

                let active = Arc::clone(self);

                runtime_handle.spawn(async move {
                    sleep(Duration::from_millis(wait_ms)).await;

                    active.flush_throttled_metrics();
                });
            }

            if flush_immediately {
                core.flush_scheduled = false;

                core.publisher.flush();
            } else if schedule_coalesced_flush && !core.flush_scheduled {
                let delay_ms = core.publisher.config().coalesce_ms;

                if delay_ms == 0 {
                    core.publisher.flush();
                } else if let Some(runtime_handle) = self.resolve_tokio_handle() {
                    core.flush_scheduled = true;

                    let active = Arc::clone(self);

                    runtime_handle.spawn(async move {
                        sleep(Duration::from_millis(delay_ms)).await;

                        active.flush_now();
                    });
                } else {
                    core.publisher.flush();
                }
            }

            if !checkpoint_needed {
                pending_evicted_subagents = core.subagents.take_pending_evicted_persists();
            }
        }

        if cancel_bg_poller {
            self.cancel_background_work_poller();
        } else if ensure_bg_poller {
            self.ensure_background_work_poller();
        }

        match reactive_settle_action {
            ReactiveSettleAction::None => {}
            ReactiveSettleAction::Cancel => self.cancel_reactive_settle(),
            ReactiveSettleAction::Schedule { epoch, delay_ms } => {
                self.schedule_reactive_settle(epoch, delay_ms);
            }
        }

        if checkpoint_needed {
            self.checkpoint_to_storage();
        } else {
            self.flush_subagent_persists(&pending_evicted_subagents);

            if let Some((chat_id, title, updated_at_ms)) = auto_title_persist {
                let _ = self.db.lock().update_chat_auto_title(
                    &chat_id,
                    &title,
                    updated_at_ms.unwrap_or_else(now_ms),
                );
            }

            if self.is_external_sync_monitoring_enabled()
                && self
                    .external_sync
                    .allow_local_watermark_sync
                    .load(Ordering::Relaxed)
            {
                let idle_live_chat = {
                    let core = self.core.lock();

                    (!core.closed
                        && core.client.is_some()
                        && !is_chat_phase_working(core.publisher.slots().phase))
                    .then(|| self.chat_id.clone())
                };

                if let Some(chat_id) = idle_live_chat
                    && self
                        .db
                        .lock()
                        .get_chat(&chat_id)
                        .ok()
                        .flatten()
                        .and_then(|record| record.backend_meta.external_import)
                        .and_then(|meta| meta.file_path)
                        .is_some()
                {
                    self.schedule_external_watermark_followup(chat_id);
                }
            }
        }
    }

    /// Applies a user-authored custom title override (`Some`) or clears it (`None`) to restore
    /// the latest harness auto title, syncing the resulting visible title to the live harness.
    pub fn apply_custom_title(&self, custom_title: Option<&str>) {
        let normalized_custom = custom_title
            .map(normalize_chat_title)
            .filter(|value| !value.is_empty());

        let rename_target = {
            let mut core = self.core.lock();

            core.custom_title = normalized_custom;

            let effective = core.effective_title().to_string();

            if core.publisher.slots().title != effective {
                core.publisher
                    .replace_slot(ViewSlotPatch::Title(effective.clone()));

                core.publisher.flush();
            }

            (!core.closed && !effective.is_empty())
                .then(|| {
                    core.client
                        .clone()
                        .map(|client| (client, core.external_chat_id.clone(), effective))
                })
                .flatten()
        };

        if let Some((client, external_chat_id, target_title)) = rename_target
            && let Some(handle) = self
                .tokio_handle
                .lock()
                .clone()
                .or_else(|| TokioHandle::try_current().ok())
        {
            handle.spawn(async move {
                client.rename_session(external_chat_id, target_title).await;
            });
        }
    }

    fn schedule_background_checkpoint(self: &Arc<Self>) {
        let handle = self
            .tokio_handle
            .lock()
            .clone()
            .or_else(|| TokioHandle::try_current().ok());

        if let Some(handle) = handle {
            let active = Arc::clone(self);

            let task = handle.spawn_blocking(move || {
                active.checkpoint_to_storage_inner(true);
            });

            self.tasks.lock().background_checkpoint = Some(task);
        } else {
            self.checkpoint_to_storage_inner(true);
        }
    }

    pub fn checkpoint_to_storage(&self) {
        self.checkpoint_to_storage_inner(false);
    }

    fn checkpoint_to_storage_inner(&self, skip_if_closed: bool) {
        let (chat_id, has_external_file) = {
            let _checkpoint_guard = self.checkpoint_lock.lock();

            let (
                chat_id,
                transcript_plan,
                dirty_subagents,
                auto_title,
                usage,
                plan,
                turn_checkpoints,
                last_turn_metrics,
            ) = {
                let mut core = self.core.lock();

                if skip_if_closed && core.closed {
                    return;
                }

                let transcript_plan = core.publisher.take_persistence_plan();
                let dirty_subagents = core.subagents.take_dirty_for_persist();

                (
                    self.chat_id.clone(),
                    transcript_plan,
                    dirty_subagents,
                    core.auto_title.clone(),
                    core.publisher.slots().usage,
                    core.publisher.slots().plan.clone(),
                    core.turn_checkpoints.clone(),
                    core.metrics_tracker.last_settled_metrics().cloned(),
                )
            };

            let checkpoint_now = now_ms();
            let db = self.db.lock();

            let transcript_failed =
                apply_transcript_persistence_plan(&db, &chat_id, &transcript_plan);

            let failed_subagents = if dirty_subagents.is_empty() {
                Vec::new()
            } else {
                persist_dirty_subagents(&db, &chat_id, &dirty_subagents)
            };

            let existing_meta = db
                .get_chat(&chat_id)
                .ok()
                .flatten()
                .map(|record| record.backend_meta)
                .unwrap_or_default();

            let mut next_meta = existing_meta.clone();

            next_meta.turn_checkpoints = turn_checkpoints;

            write_cached_turn_metrics(&mut next_meta, last_turn_metrics.as_ref());

            let monitoring_enabled = self.is_external_sync_monitoring_enabled();

            let allow_external_sync = monitoring_enabled
                && self
                    .external_sync
                    .allow_local_watermark_sync
                    .load(Ordering::Relaxed);

            if allow_external_sync {
                self.note_local_external_activity();
            }

            let has_external_file = if allow_external_sync
                && let Some(import_meta) = next_meta.external_import.as_mut()
            {
                import_meta.last_local_write_at_ms = Some(checkpoint_now);

                if let Some(file_path) = import_meta.file_path.as_deref() {
                    if let Some(disk) = read_file_watermark(Path::new(file_path)) {
                        import_meta.synced_mtime_ms = Some(disk.mtime_ms);
                        import_meta.synced_size_bytes = Some(disk.size_bytes);
                        import_meta.dismissed_mtime_ms = None;
                        import_meta.dismissed_size_bytes = None;
                    }

                    true
                } else {
                    false
                }
            } else {
                false
            };

            let backend_meta = (next_meta != existing_meta).then_some(next_meta);

            let has_activity_changes =
                !matches!(transcript_plan, TranscriptPersistencePlan::NoChange)
                    || !dirty_subagents.is_empty();

            let patch = ChatRecordPatch {
                title: (!auto_title.is_empty()).then_some(auto_title),
                usage: Some(usage),
                plan: Some(plan),
                backend_meta,
                updated_at_ms: has_activity_changes.then_some(checkpoint_now),
                ..ChatRecordPatch::default()
            };

            let _ = db.update_chat(&chat_id, &patch);

            drop(db);

            if transcript_failed || !failed_subagents.is_empty() {
                let mut core = self.core.lock();

                if transcript_failed {
                    core.publisher.mark_full_replace_needed();
                }

                if !failed_subagents.is_empty() {
                    core.subagents
                        .restore_dirty_after_persist_failure(&failed_subagents);
                }
            }

            (chat_id, has_external_file)
        };

        if has_external_file {
            self.schedule_external_watermark_followup(chat_id);
        }
    }
}

fn apply_transcript_persistence_plan(
    db: &SqliteDatabase,
    chat_id: &ChatId,
    plan: &TranscriptPersistencePlan,
) -> bool {
    match plan {
        TranscriptPersistencePlan::NoChange => false,
        TranscriptPersistencePlan::FullReplace(items) => {
            db.replace_transcript(chat_id, items).is_err()
        }
        TranscriptPersistencePlan::Incremental {
            truncate_from_seq,
            upserts,
        } => db
            .apply_transcript_delta(chat_id, *truncate_from_seq, upserts)
            .is_err(),
    }
}

fn apply_metrics_update(
    core: &mut ChatCore,
    update: MetricsUpdate,
    flush_immediately: &mut bool,
    schedule_metrics_delay_ms: &mut Option<u64>,
) {
    match update {
        MetricsUpdate::None => {}
        MetricsUpdate::EmitNow(metrics) => {
            core.metrics_emit_scheduled = false;

            core.publisher
                .replace_slot(ViewSlotPatch::TurnMetrics(metrics));

            *flush_immediately = true;
        }
        MetricsUpdate::ScheduleAfterMs(delay_ms) => {
            *schedule_metrics_delay_ms = Some(delay_ms);
        }
    }
}

impl ChatCore {
    fn rebuild_background_task_indices(&mut self) {
        self.background_task_indices.clear();
        self.background_task_settled_indices.clear();
        self.artifact_indices.clear();

        for (index, item) in self.publisher.items().iter().enumerate() {
            match item {
                TranscriptItem::BackgroundTask(task) => {
                    if task.is_settlement_entry() {
                        self.background_task_settled_indices
                            .insert(task.task_id.clone(), index);
                    } else {
                        self.background_task_indices
                            .insert(task.task_id.clone(), index);
                    }
                }
                TranscriptItem::Artifact(artifact) => {
                    self.artifact_indices
                        .insert(artifact.artifact_id.clone(), index);
                }
                _ => {}
            }
        }
    }
}

fn rebind_background_task(
    core: &mut ChatCore,
    from_task_id: &BackgroundTaskId,
    to_task_id: &BackgroundTaskId,
) {
    if from_task_id == to_task_id {
        return;
    }

    if let Some(mut task) = core.background_tasks.remove(from_task_id)
        && !core.background_tasks.contains_key(to_task_id)
    {
        task.task_id = to_task_id.clone();

        core.background_tasks.insert(to_task_id.clone(), task);
    }

    if let Some(index) = core.background_task_indices.remove(from_task_id)
        && !core.background_task_indices.contains_key(to_task_id)
    {
        if let Some(TranscriptItem::BackgroundTask(existing)) =
            core.publisher.items().get(index).cloned()
        {
            let mut rebound = *existing;

            rebound.id = TranscriptItemId::from(format!("bgtask-{}", to_task_id.as_str()));
            rebound.task_id = to_task_id.clone();

            core.publisher
                .replace_item(index, TranscriptItem::BackgroundTask(Box::new(rebound)));
        }

        core.background_task_indices
            .insert(to_task_id.clone(), index);
    }

    if let Some(index) = core.background_task_settled_indices.remove(from_task_id)
        && !core
            .background_task_settled_indices
            .contains_key(to_task_id)
    {
        if let Some(TranscriptItem::BackgroundTask(existing)) =
            core.publisher.items().get(index).cloned()
        {
            let mut rebound = *existing;

            rebound.id = TranscriptItemId::from(format!(
                "{BACKGROUND_TASK_SETTLED_ID_PREFIX}{}",
                to_task_id.as_str()
            ));

            rebound.task_id = to_task_id.clone();

            core.publisher
                .replace_item(index, TranscriptItem::BackgroundTask(Box::new(rebound)));
        }

        core.background_task_settled_indices
            .insert(to_task_id.clone(), index);
    }

    let list: Vec<BackgroundTask> = core.background_tasks.values().cloned().collect();

    core.publisher
        .replace_slot(ViewSlotPatch::BackgroundTasks(list));
}

fn build_background_task_item(
    task: &BackgroundTask,
    id: TranscriptItemId,
    turn: u32,
    created_at_ms: u64,
) -> BackgroundTaskItem {
    BackgroundTaskItem {
        id,
        turn,
        task_id: task.task_id.clone(),
        group_id: task.group_id.clone(),
        task_kind: task.task_kind,
        label: task.label.clone(),
        command: task.command.clone(),
        cwd: task.cwd.clone(),
        status: task.status,
        started_at_ms: task.started_at_ms,
        settled_at_ms: task.settled_at_ms,
        duration_ms: task.duration_ms,
        exit_code: task.exit_code,
        progress: task.progress.clone(),
        summary: task.summary.clone(),
        error: task.error.clone(),
        output_preview: task.output_preview.clone(),
        output_file: task.output_file.clone(),
        resource_links: task.resource_links.clone(),
        parent_tool_call_id: task.parent_tool_call_id.clone(),
        parent_subagent_id: task.parent_subagent_id.clone(),
        can_stop: task.can_stop,
        has_output: task.has_output,
        created_at_ms,
    }
}

fn upsert_background_task(core: &mut ChatCore, task: BackgroundTask, now: u64) {
    let task_id = task.task_id.clone();

    let is_settled = !matches!(
        task.status,
        BackgroundTaskStatus::Pending
            | BackgroundTaskStatus::Running
            | BackgroundTaskStatus::Stopping
    );

    core.background_tasks.insert(task_id.clone(), task.clone());

    let current_turn = task.turn.max(core.publisher.turn_counter());
    let start_id = TranscriptItemId::from(format!("bgtask-{}", task_id.as_str()));

    if let Some(&start_index) = core.background_task_indices.get(&task_id) {
        let (orig_turn, orig_created) = match core.publisher.items().get(start_index) {
            Some(TranscriptItem::BackgroundTask(existing)) => {
                (existing.turn, existing.created_at_ms)
            }
            _ => (current_turn, now),
        };

        let start_item = build_background_task_item(&task, start_id, orig_turn, orig_created);

        core.publisher.replace_item(
            start_index,
            TranscriptItem::BackgroundTask(Box::new(start_item)),
        );

        if is_settled {
            let has_intervening_items = start_index + 1 < core.publisher.items().len();
            let already_settled_idx = core.background_task_settled_indices.get(&task_id).copied();

            if already_settled_idx.is_some() || has_intervening_items {
                let settled_id = TranscriptItemId::from(format!(
                    "{BACKGROUND_TASK_SETTLED_ID_PREFIX}{}",
                    task_id.as_str()
                ));

                let settled_item = build_background_task_item(&task, settled_id, current_turn, now);

                if let Some(settled_index) = already_settled_idx {
                    core.publisher.replace_item(
                        settled_index,
                        TranscriptItem::BackgroundTask(Box::new(settled_item)),
                    );
                } else {
                    let settled_index = core
                        .publisher
                        .push_item(TranscriptItem::BackgroundTask(Box::new(settled_item)));

                    core.background_task_settled_indices
                        .insert(task_id, settled_index);
                }
            }
        }
    } else {
        let item = build_background_task_item(&task, start_id, current_turn, now);

        let index = core
            .publisher
            .push_item(TranscriptItem::BackgroundTask(Box::new(item)));

        core.background_task_indices.insert(task_id, index);
    }

    let list: Vec<BackgroundTask> = core.background_tasks.values().cloned().collect();

    core.publisher
        .replace_slot(ViewSlotPatch::BackgroundTasks(list));
}

fn upsert_artifact(core: &mut ChatCore, data: ArtifactUpsertData, now: u64) {
    let artifact_id = data.artifact_id.clone();

    let item = ArtifactItem {
        id: TranscriptItemId::from(format!("artifact-{artifact_id}")),
        turn: core.publisher.turn_counter(),
        artifact_id: artifact_id.clone(),
        artifact_kind: data.artifact_kind,
        title: data.title,
        summary: data.summary,
        path: data.path,
        request_feedback: data.request_feedback,
        status: data.status,
        created_at_ms: now,
    };

    if let Some(&index) = core.artifact_indices.get(&artifact_id) {
        core.publisher
            .replace_item(index, TranscriptItem::Artifact(Box::new(item.clone())));
    } else {
        let index = core
            .publisher
            .push_item(TranscriptItem::Artifact(Box::new(item.clone())));

        core.artifact_indices.insert(artifact_id, index);
    }

    if item.artifact_kind == ArtifactKind::Plan {
        core.publisher
            .replace_slot(ViewSlotPatch::LatestPlanArtifact(Some(item)));
    }
}

/// Marks any earlier-turn `AwaitingReview` artifacts as `Dismissed` when a later user turn exists
/// in `items`.
pub fn dismiss_superseded_artifact_reviews(items: &mut [TranscriptItem]) {
    let Some(max_user_turn) = max_user_message_turn(items) else {
        return;
    };

    for item in items.iter_mut() {
        if let TranscriptItem::Artifact(artifact) = item
            && artifact.status == ArtifactStatus::AwaitingReview
            && artifact.turn < max_user_turn
        {
            artifact.status = ArtifactStatus::Dismissed;
        }
    }
}

fn max_user_message_turn(items: &[TranscriptItem]) -> Option<u32> {
    items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::UserMessage(msg) => Some(msg.turn),
            _ => None,
        })
        .max()
}

fn latest_plan_artifact_from_items(items: &[TranscriptItem]) -> Option<ArtifactItem> {
    items.iter().rev().find_map(|item| match item {
        TranscriptItem::Artifact(artifact) if artifact.artifact_kind == ArtifactKind::Plan => {
            Some((**artifact).clone())
        }
        _ => None,
    })
}

fn settle_pending_artifact_reviews(core: &mut ChatCore, target_status: ArtifactStatus) {
    let pending_updates: Vec<(usize, ArtifactItem)> = core
        .publisher
        .items()
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            TranscriptItem::Artifact(artifact)
                if artifact.status == ArtifactStatus::AwaitingReview =>
            {
                let mut updated = (**artifact).clone();

                updated.status = target_status;

                Some((index, updated))
            }
            _ => None,
        })
        .collect();

    for (index, updated) in pending_updates {
        core.publisher
            .replace_item(index, TranscriptItem::Artifact(Box::new(updated)));
    }

    if let Some(latest) = core.publisher.slots().latest_plan_artifact.clone()
        && latest.status == ArtifactStatus::AwaitingReview
    {
        let mut updated = latest;

        updated.status = target_status;

        core.publisher
            .replace_slot(ViewSlotPatch::LatestPlanArtifact(Some(updated)));
    }
}

fn build_question_receipt(
    prompt: &QuestionPrompt,
    decision: &QuestionDecision,
    turn: u32,
) -> QuestionAnswerItem {
    let now = now_ms();

    let (outcome, entries) = match decision {
        QuestionDecision::Accepted { answers } => {
            let mapped: Vec<QuestionAnswerReceiptEntry> = prompt
                .questions
                .iter()
                .map(|field| {
                    let primary_answer = answers
                        .get(&field.id)
                        .map(|value| format_field_answer(field, value))
                        .unwrap_or_default();

                    let write_in_answer = field
                        .other_field_id
                        .as_deref()
                        .and_then(|other_id| answers.get(other_id))
                        .map(|value| format_field_answer(field, value))
                        .map(|text| text.trim().to_string())
                        .filter(|text| !text.is_empty());

                    let has_primary = answers.contains_key(&field.id);
                    let has_write_in = write_in_answer.is_some();

                    let answer_text = match (primary_answer.trim(), write_in_answer) {
                        ("", Some(write_in)) => format!("{write_in} (write-in)"),
                        (primary, Some(write_in)) => format!("{primary}, {write_in} (write-in)"),
                        (primary, None) => primary.to_string(),
                    };

                    QuestionAnswerReceiptEntry {
                        question: field.prompt.clone(),
                        answer: answer_text,
                        skipped: (!(has_primary || has_write_in)).then_some(true),
                    }
                })
                .collect();

            (
                QuestionAnswerOutcome::Answered,
                normalize_question_receipt_entries(&mapped),
            )
        }
        QuestionDecision::Declined => (QuestionAnswerOutcome::Declined, Vec::new()),
        QuestionDecision::Cancelled => (QuestionAnswerOutcome::Cancelled, Vec::new()),
    };

    QuestionAnswerItem {
        id: TranscriptItemId::from(Uuid::new_v4().to_string()),
        turn,
        request_kind: QuestionAnswerRequestKind::Form,
        title: prompt.message.clone(),
        entries,
        outcome,
        url: None,
        display_host: None,
        elicitation_id: None,
        completed_at_ms: Some(now),
        created_at_ms: now,
    }
}

fn resolve_option_label<'a>(field: &'a QuestionField, raw: &'a str) -> &'a str {
    field
        .options
        .iter()
        .find(|option| option.id == raw)
        .map(|option| option.label.as_str())
        .unwrap_or(raw)
}

fn format_field_answer(field: &QuestionField, value: &Value) -> String {
    match value {
        Value::String(text) => resolve_option_label(field, text).to_string(),
        Value::Array(items) => items
            .iter()
            .map(|item| format_field_answer(field, item))
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

fn persist_inline_images(
    blobs: &BlobStore,
    sources: &[InlineImageSource],
    chat_cwd: Option<&str>,
) -> Vec<BlobRef> {
    let mut stored = Vec::new();
    let mut seen = HashSet::new();

    for source in sources.iter().take(MAX_INLINE_IMAGES_PER_ITEM) {
        if let Some(blob) = persist_inline_image(blobs, source, chat_cwd)
            && seen.insert(blob.blob_id.clone())
        {
            stored.push(blob);
        }
    }

    stored
}

fn persist_inline_image(
    blobs: &BlobStore,
    source: &InlineImageSource,
    chat_cwd: Option<&str>,
) -> Option<BlobRef> {
    let bytes = match source {
        InlineImageSource::Base64 { base64_data, .. } => {
            let trimmed = base64_data.trim();

            if trimmed.is_empty() {
                return None;
            }

            let cleaned: Cow<'_, str> = if trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
                Cow::Owned(
                    trimmed
                        .chars()
                        .filter(|ch| !ch.is_ascii_whitespace())
                        .collect(),
                )
            } else {
                Cow::Borrowed(trimmed)
            };

            if (cleaned.len() / 4).saturating_mul(3) > MAX_IMAGE_BLOB_BYTES + 64 {
                return None;
            }

            BASE64_STANDARD
                .decode(cleaned.as_bytes())
                .or_else(|_| BASE64_STANDARD_NO_PAD.decode(cleaned.as_bytes()))
                .ok()?
        }
        InlineImageSource::LocalFile { path } => {
            let raw_path = Path::new(path);

            let resolved: PathBuf = if raw_path.is_absolute() {
                raw_path.to_path_buf()
            } else {
                let cwd = chat_cwd.filter(|val| !val.trim().is_empty())?;

                Path::new(cwd).join(raw_path)
            };

            let meta = fs::symlink_metadata(&resolved).ok()?;

            if meta.file_type().is_symlink()
                || !meta.is_file()
                || meta.len() == 0
                || meta.len() > MAX_IMAGE_BLOB_BYTES as u64
            {
                return None;
            }

            fs::read(&resolved).ok()?
        }
    };

    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BLOB_BYTES {
        return None;
    }

    let media_type = sniff_image_media_type(&bytes)?;

    blobs.put(&bytes, media_type).ok()
}

fn persist_transcript_event_images(
    blobs: &BlobStore,
    event: &mut TranscriptEvent,
    chat_cwd: Option<&str>,
) -> Vec<BlobRef> {
    match event {
        TranscriptEvent::UserMessage { images, .. } if !images.is_empty() => {
            let raw = mem::take(images);

            persist_inline_images(blobs, &raw, chat_cwd)
        }
        TranscriptEvent::AssistantImage(source) => persist_inline_image(blobs, source, chat_cwd)
            .into_iter()
            .collect(),
        TranscriptEvent::ToolCallUpdated(update) if !update.images.is_empty() => {
            let raw = mem::take(&mut update.images);

            persist_inline_images(blobs, &raw, chat_cwd)
        }
        _ => Vec::new(),
    }
}

fn load_prompt_images(blobs: &BlobStore, attachments: &[BlobRef]) -> Vec<PromptImagePayload> {
    let mut images = Vec::with_capacity(attachments.len());

    for blob_ref in attachments {
        if let Some(stored) = blobs.get(&blob_ref.blob_id) {
            images.push(PromptImagePayload {
                media_type: blob_ref.media_type.clone(),
                base64_data: BASE64_STANDARD.encode(&stored.bytes),
            });
        }
    }

    images
}

fn is_duplicate_error_text(assistant_text: &str, error_message: &str) -> bool {
    let assistant = assistant_text.trim();
    let error = error_message.trim();

    !assistant.is_empty() && !error.is_empty() && assistant == error
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc as std_mpsc;
    use std::thread;

    use nmd_protocol::chat::{
        BackgroundTaskKind, ChatBackendMeta, ChatConfigOptionType, PlanStepStatus, ToolCallKind,
        ToolCallStatus, ViewOp,
    };
    use nmd_protocol::id::ToolCallId;
    use nmd_protocol::workspace::{ChatKind, ChatLifecycle, WorkspaceConfig};
    use tempfile::TempDir;
    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::*;
    use crate::agent_client::{
        AgentClient, BoxFuture, ChatSessionStart, InitializeOutcome, ListedExternalChat,
        ToolCallUpdateData, TranscriptEvent,
    };

    struct ImmediateReplyClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
    }

    impl AgentClient for ImmediateReplyClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
            Box::pin(async {
                Ok(InitializeOutcome {
                    agent_name: None,
                    agent_version: None,
                    capabilities: ClientCapabilities::default(),
                })
            })
        }

        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            Box::pin(async {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("ext-1"),
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id,
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn resume_chat(
            &self,
            external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
        }

        fn fork_chat(
            &self,
            source_external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id: source_external_chat_id,
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn list_chats(
            &self,
            _cwd: Option<String>,
        ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
            let events_tx = self.events_tx.clone();

            Box::pin(async move {
                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Reply: {}", submission.text),
                });

                let _ = events_tx.send(ClientEvent::TurnCheckpointRecorded {
                    kind: TurnCheckpointKind::AssistantMessage,
                    id: format!("ckpt-{}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn cancel_turn(
            &self,
            _external_chat_id: ExternalChatId,
        ) -> BoxFuture<'_, Result<(), RuntimeError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_mode(
            &self,
            _external_chat_id: ExternalChatId,
            _mode_id: String,
        ) -> BoxFuture<'_, Result<(), RuntimeError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            _config_id: String,
            _value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn finish_turn_drains_enqueued_client_events_before_turn_status() {
        let dir = TempDir::new().expect("temp dir");

        let db = Arc::new(Mutex::new(
            SqliteDatabase::open_in_memory().expect("in-memory sqlite"),
        ));

        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let client: SharedAgentClient = Arc::new(ImmediateReplyClient { events_tx });

        let record = ChatRecord {
            chat_id: ChatId::from("chat-drain"),
            workspace_id: WorkspaceId::from("ws-drain"),
            provider_id: None,
            provider_kind: ProviderKind::Codex,
            external_chat_id: ExternalChatId::from("ext-drain"),
            cwd: dir.path().to_string_lossy().to_string(),
            title: "Drain test".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
        };

        let initial_slots = ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        };

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots,
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig {
                coalesce_ms: 50,
                ..ViewPublisherConfig::default()
            },
            db,
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        let (_, mut patches) = active.attach(None);

        for turn in 1..=50u32 {
            let prompt = format!("turn-{turn}");

            active
                .submit_prompt(prompt.clone(), Vec::new(), Vec::new())
                .expect("submit prompt");

            loop {
                let patch = patches.recv().await.expect("receive chat patch");

                if patch.ops.iter().any(|op| {
                    matches!(
                        op,
                        ViewOp::ReplaceSlot {
                            slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                        }
                    )
                }) {
                    break;
                }
            }

            let (snapshot, _) = active.attach(Some(256));
            let expected_len = (turn as usize) * 3;

            assert_eq!(
                snapshot.items.len(),
                expected_len,
                "turn {turn} must flush UserMessage + AssistantMessage + TurnStatus before Ready"
            );

            match &snapshot.items[expected_len - 2] {
                TranscriptItem::AssistantMessage(msg) => {
                    assert_eq!(msg.turn, turn);
                    assert_eq!(msg.text, format!("Reply: {prompt}"));
                    assert!(!msg.streaming, "assistant message must be finalized");
                }
                other => panic!("expected AssistantMessage before TurnStatus, got {other:?}"),
            }

            match &snapshot.items[expected_len - 1] {
                TranscriptItem::TurnStatus(status) => {
                    assert_eq!(status.turn, turn);
                    assert_eq!(status.status, TurnOutcome::Completed);
                }
                other => panic!("expected TurnStatus at end of turn, got {other:?}"),
            }

            let checkpoint = active
                .core
                .lock()
                .turn_checkpoints
                .get(&turn)
                .and_then(|record| record.assistant_message_id.clone());

            assert_eq!(
                checkpoint.as_deref(),
                Some(format!("ckpt-{prompt}").as_str())
            );
        }

        active.close().await;
    }

    #[test]
    fn provider_normalizers_extract_inline_images_across_formats() {
        use serde_json::json;

        use crate::agent_client::extract_inline_image_from_block;
        use crate::claude::normalize::extract_claude_tool_output;
        use crate::codex::normalize::normalize_codex_item_completed_event;
        use crate::dsh::normalize::extract_dsh_tool_result_patch;

        let anthropic_block = json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/png",
                "data": "iVBORw0KGgo="
            }
        });

        assert!(matches!(
            extract_inline_image_from_block(Some(&anthropic_block)),
            Some(InlineImageSource::Base64 {
                media_type: Some(mime),
                base64_data,
            }) if mime == "image/png" && base64_data == "iVBORw0KGgo="
        ));

        let data_url_block = json!({
            "type": "image_url",
            "image_url": {
                "url": "data:image/webp;base64,UklGRh4AAABXRUJQ"
            }
        });

        assert!(matches!(
            extract_inline_image_from_block(Some(&data_url_block)),
            Some(InlineImageSource::Base64 {
                media_type: Some(mime),
                base64_data,
            }) if mime == "image/webp" && base64_data == "UklGRh4AAABXRUJQ"
        ));

        let claude_tool_content = json!([
            { "type": "text", "text": "Read screenshot" },
            anthropic_block
        ]);

        let claude_out = extract_claude_tool_output("Read", Some(&claude_tool_content), None);

        assert_eq!(claude_out.output_text.as_deref(), Some("Read screenshot"));
        assert_eq!(claude_out.images.len(), 1);

        let codex_mcp = json!({
            "id": "mcp-1",
            "type": "mcpToolCall",
            "server": "browser",
            "tool": "screenshot",
            "status": "completed",
            "result": {
                "content": [
                    { "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" }
                ]
            }
        });

        let codex_mcp_event = normalize_codex_item_completed_event(
            codex_mcp.as_object().expect("codex mcp object"),
            None,
        );

        assert!(matches!(
            codex_mcp_event,
            Some(TranscriptEvent::ToolCallUpdated(update)) if update.images.len() == 1
        ));

        let codex_view = json!({
            "id": "view-1",
            "type": "imageView",
            "path": "shot.png"
        });

        let codex_view_event = normalize_codex_item_completed_event(
            codex_view.as_object().expect("codex imageView object"),
            None,
        );

        assert!(matches!(
            codex_view_event,
            Some(TranscriptEvent::ToolCallUpdated(update))
                if matches!(
                    update.images.as_slice(),
                    [InlineImageSource::LocalFile { path }] if path == "shot.png"
                )
        ));

        let dsh_result = json!({
            "message": {
                "content": [
                    {
                        "type": "tool-result",
                        "toolCallId": "dsh-tc-1",
                        "content": [
                            { "type": "text", "text": "ok" },
                            { "type": "image", "mediaType": "image/png", "data": "iVBORw0KGgo=" }
                        ]
                    }
                ]
            }
        });

        let dsh_patch =
            extract_dsh_tool_result_patch(&dsh_result, Some("read_image")).expect("dsh patch");

        assert_eq!(dsh_patch.output_text.as_deref(), Some("ok"));
        assert_eq!(dsh_patch.images.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn persists_assistant_and_tool_inline_images_deduplicated_and_rejects_invalid() {
        use nmd_protocol::workspace::WorkspaceConfig;

        use crate::agent_client::{
            AgentClient, BoxFuture, ChatSessionStart, InitializeOutcome, ListedExternalChat,
        };

        const TINY_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";
        const TINY_GIF_B64: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

        struct InlineImageMockClient {
            events_tx: mpsc::UnboundedSender<ClientEvent>,
        }

        impl AgentClient for InlineImageMockClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: Some("Mock".to_string()),
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-img"),
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn resume_chat(
                &self,
                external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn fork_chat(
                &self,
                source_external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id: source_external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _external_chat_id: ExternalChatId,
                _submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                let tx = self.events_tx.clone();

                Box::pin(async move {
                    let tool_id = ToolCallId::from("tc-shot-1");

                    let _ = tx.send(ClientEvent::ToolCallStarted {
                        tool_call_id: tool_id.clone(),
                        name: "screenshot".to_string(),
                        title: "Take screenshot".to_string(),
                        tool_kind: ToolCallKind::Read,
                        status: ToolCallStatus::InProgress,
                        locations: Vec::new(),
                        input_text: None,
                    });

                    let _ = tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: tool_id,
                        name: Some("screenshot".to_string()),
                        title: None,
                        tool_kind: None,
                        status: Some(ToolCallStatus::Completed),
                        locations: Vec::new(),
                        diffs: Vec::new(),
                        images: vec![
                            InlineImageSource::Base64 {
                                media_type: Some("image/png".to_string()),
                                base64_data: TINY_PNG_B64.to_string(),
                            },
                            InlineImageSource::Base64 {
                                media_type: Some("image/png".to_string()),
                                base64_data: TINY_PNG_B64.to_string(),
                            },
                            InlineImageSource::LocalFile {
                                path: "local_shot.gif".to_string(),
                            },
                            InlineImageSource::Base64 {
                                media_type: Some("image/png".to_string()),
                                base64_data: BASE64_STANDARD
                                    .encode(b"<svg><script>x</script></svg>"),
                            },
                        ],
                        input_text: None,
                        output_text: None,
                        exit_code: None,
                    }));

                    let _ = tx.send(ClientEvent::AssistantImage(InlineImageSource::Base64 {
                        media_type: Some("image/png".to_string()),
                        base64_data: TINY_PNG_B64.to_string(),
                    }));

                    let _ = tx.send(ClientEvent::AssistantTextDelta {
                        delta: "Here is the rendered screenshot.".to_string(),
                    });

                    let _ = tx.send(ClientEvent::AssistantImage(InlineImageSource::Base64 {
                        media_type: Some("image/png".to_string()),
                        base64_data: TINY_PNG_B64.to_string(),
                    }));

                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                })
            }

            fn cancel_turn(
                &self,
                _external_chat_id: ExternalChatId,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _external_chat_id: ExternalChatId,
                _mode_id: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _external_chat_id: ExternalChatId,
                _config_id: String,
                _value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        let dir = TempDir::new().expect("temp dir");
        let gif_bytes = BASE64_STANDARD.decode(TINY_GIF_B64).expect("decode gif");

        fs::write(dir.path().join("local_shot.gif"), &gif_bytes).expect("write local gif");

        let db = Arc::new(Mutex::new(
            SqliteDatabase::open_in_memory().expect("in-memory sqlite"),
        ));

        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let client: SharedAgentClient = Arc::new(InlineImageMockClient { events_tx });
        let chat_id = ChatId::from("chat-inline-images");

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: WorkspaceId::from("ws-img"),
            provider_id: None,
            provider_kind: ProviderKind::Claude,
            external_chat_id: ExternalChatId::from("ext-img"),
            cwd: dir.path().to_string_lossy().to_string(),
            title: "Inline images".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
        };

        let workspace = WorkspaceConfig {
            id: WorkspaceId::from("ws-img"),
            name: "Img Workspace".to_string(),
            root_path: dir.path().to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            temporary: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        };

        {
            let db_guard = db.lock();

            db_guard
                .upsert_workspace(&workspace, Some(0))
                .expect("insert workspace");

            db_guard.upsert_chat(&record).expect("insert chat record");
        }

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig {
                coalesce_ms: 10,
                ..ViewPublisherConfig::default()
            },
            db: Arc::clone(&db),
            blobs: Arc::clone(&blobs),
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        let (_, mut patches) = active.attach(None);

        active
            .submit_prompt("Capture a screenshot".to_string(), Vec::new(), Vec::new())
            .expect("submit prompt");

        loop {
            let patch = patches.recv().await.expect("receive patch");

            if patch.ops.iter().any(|op| {
                matches!(
                    op,
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    }
                )
            }) {
                break;
            }
        }

        let (snapshot, _) = active.attach(Some(32));

        let tool_item = snapshot
            .items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .expect("tool call item");

        let tool_images = tool_item.images.as_ref().expect("tool images");

        assert_eq!(tool_images.len(), 2);
        assert_eq!(tool_images[0].media_type, "image/png");
        assert_eq!(tool_images[1].media_type, "image/gif");
        assert!(blobs.has(&tool_images[0].blob_id));
        assert!(blobs.has(&tool_images[1].blob_id));

        let assistant_item = snapshot
            .items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::AssistantMessage(msg) => Some(msg),
                _ => None,
            })
            .expect("assistant message item");

        assert_eq!(assistant_item.text, "Here is the rendered screenshot.");

        let assistant_images = assistant_item.images.as_ref().expect("assistant images");

        assert_eq!(assistant_images.len(), 1);
        assert_eq!(assistant_images[0].media_type, "image/png");
        assert!(blobs.has(&assistant_images[0].blob_id));

        // Verify persisted SQLite transcript retains both tool and assistant image references.
        let reloaded = db
            .lock()
            .get_transcript_tail(&chat_id, 32)
            .expect("reload transcript");

        assert!(reloaded.items.iter().any(|item| matches!(
            item,
            TranscriptItem::ToolCall(tc) if tc.images.as_ref().is_some_and(|imgs| imgs.len() == 2)
        )));

        assert!(reloaded.items.iter().any(|item| matches!(
            item,
            TranscriptItem::AssistantMessage(msg)
                if msg.images.as_ref().is_some_and(|imgs| imgs.len() == 1)
        )));

        active.close().await;
    }

    #[tokio::test]
    async fn active_chat_open_hydrates_last_model_activity_and_error_turn_preserves_it() {
        struct ImmediateErrorClient;

        impl AgentClient for ImmediateErrorClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: None,
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-err"),
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn resume_chat(
                &self,
                external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn fork_chat(
                &self,
                source_external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id: source_external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _external_chat_id: ExternalChatId,
                _submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                Box::pin(async { Err(RuntimeError::internal("network unreachable")) })
            }

            fn cancel_turn(
                &self,
                _external_chat_id: ExternalChatId,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _external_chat_id: ExternalChatId,
                _mode_id: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _external_chat_id: ExternalChatId,
                _config_id: String,
                _value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        let dir = TempDir::new().expect("temp dir");

        let db = Arc::new(Mutex::new(
            SqliteDatabase::open_in_memory().expect("in-memory sqlite"),
        ));

        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
        let (_events_tx, events_rx) = mpsc::unbounded_channel();
        let client: SharedAgentClient = Arc::new(ImmediateErrorClient);
        let prior_ended_at_ms = 1_700_000_123_456u64;

        let record = ChatRecord {
            chat_id: ChatId::from("chat-activity"),
            workspace_id: WorkspaceId::from("ws-activity"),
            provider_id: None,
            provider_kind: ProviderKind::Claude,
            external_chat_id: ExternalChatId::from("ext-activity"),
            cwd: dir.path().to_string_lossy().to_string(),
            title: "Activity test".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
        };

        let initial_items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("item-u1"),
                turn: 1,
                text: "Hello".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: prior_ended_at_ms - 5_000,
            })),
            TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                id: TranscriptItemId::from("item-s1"),
                turn: 1,
                status: TurnOutcome::Completed,
                started_at_ms: prior_ended_at_ms - 5_000,
                ended_at_ms: prior_ended_at_ms,
                duration_ms: 5_000,
                plan: None,
                created_at_ms: prior_ended_at_ms,
            })),
        ];

        let initial_slots = ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        };

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items,
            initial_slots,
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db,
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        let (initial_snap, mut patches) = active.attach(None);

        assert_eq!(
            initial_snap.slots.last_model_activity_at_ms,
            Some(prior_ended_at_ms),
            "ActiveChat::open must derive last_model_activity_at_ms from hydrated items"
        );

        active
            .submit_prompt("Will fail".to_string(), Vec::new(), Vec::new())
            .expect("submit prompt");

        loop {
            let patch = patches.recv().await.expect("receive chat patch");

            if patch.ops.iter().any(|op| {
                matches!(
                    op,
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Error),
                    }
                )
            }) {
                break;
            }
        }

        let (after_err_snap, _) = active.attach(None);

        assert_eq!(
            after_err_snap.slots.last_model_activity_at_ms,
            Some(prior_ended_at_ms),
            "an error turn with no model output must not reset last_model_activity_at_ms"
        );

        active.close().await;
    }

    struct BackgroundTurnClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        is_daemon: bool,
        task_id: String,
    }

    impl AgentClient for BackgroundTurnClient {
        fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
            Box::pin(async {
                Ok(InitializeOutcome {
                    capabilities: ClientCapabilities::default(),
                    agent_name: Some("MockAntigravity".to_string()),
                    agent_version: Some("1.0".to_string()),
                })
            })
        }

        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            Box::pin(async {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("ext-bg"),
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id,
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn resume_chat(
            &self,
            external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id,
                    config_options: Vec::new(),
                    commands: Vec::new(),
                })
            })
        }

        fn fork_chat(
            &self,
            _source_external_chat_id: ExternalChatId,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
            Box::pin(async { Err(RuntimeError::unsupported("not used")) })
        }

        fn list_chats(
            &self,
            _cwd: Option<String>,
        ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
            let events_tx = self.events_tx.clone();
            let is_daemon = self.is_daemon;
            let task_id = self.task_id.clone();

            Box::pin(async move {
                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
                    task_id: BackgroundTaskId::from(task_id),
                    group_id: "default".to_string(),
                    turn: 1,
                    task_kind: BackgroundTaskKind::Command,
                    label: "cargo test".to_string(),
                    command: Some("cargo test".to_string()),
                    cwd: None,
                    status: BackgroundTaskStatus::Running,
                    started_at_ms: now_ms(),
                    settled_at_ms: None,
                    duration_ms: None,
                    exit_code: None,
                    progress: None,
                    summary: None,
                    error: None,
                    output_preview: None,
                    output_file: None,
                    resource_links: None,
                    parent_tool_call_id: None,
                    parent_subagent_id: None,
                    can_stop: Some(false),
                    has_output: Some(false),
                    is_daemon: Some(is_daemon),
                }));

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: "Waiting for background task to finish...".to_string(),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn cancel_turn(
            &self,
            _external_chat_id: ExternalChatId,
        ) -> BoxFuture<'_, Result<(), RuntimeError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_mode(
            &self,
            _external_chat_id: ExternalChatId,
            _mode_id: String,
        ) -> BoxFuture<'_, Result<(), RuntimeError>> {
            Box::pin(async { Ok(()) })
        }

        fn set_config_option(
            &self,
            _external_chat_id: ExternalChatId,
            _config_id: String,
            _value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn background_task_keeps_phase_prompting_until_reactive_followup_settles() {
        let dir = TempDir::new().expect("temp dir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let client: SharedAgentClient = Arc::new(BackgroundTurnClient {
            events_tx: events_tx.clone(),
            is_daemon: false,
            task_id: "conv-1/task-42".to_string(),
        });

        let workspace = WorkspaceConfig {
            id: WorkspaceId::from("ws-bg"),
            name: "Bg".to_string(),
            root_path: dir.path().to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            temporary: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        };

        db.lock().upsert_workspace(&workspace, None).expect("ws");

        let record = ChatRecord {
            chat_id: ChatId::from("chat-bg-hold"),
            workspace_id: workspace.id.clone(),
            provider_id: None,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from("ext-bg"),
            cwd: workspace.root_path.clone(),
            title: "Bg Hold".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
        };

        db.lock().upsert_chat(&record).expect("chat");

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db,
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        active
            .submit_prompt("Run tests".to_string(), Vec::new(), Vec::new())
            .expect("submit prompt");

        // Allow send_prompt to resolve with EndTurn and drain events.
        sleep(Duration::from_millis(80)).await;

        let (snap_waiting, _) = active.attach(None);

        assert_eq!(
            snap_waiting.slots.phase,
            ChatPhase::Prompting,
            "phase must stay Prompting while a non-daemon background task is running"
        );

        // Settle the background task and emit a reactive follow-up reply.
        let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
            task_id: BackgroundTaskId::from("conv-1/task-42"),
            group_id: "default".to_string(),
            turn: 1,
            task_kind: BackgroundTaskKind::Command,
            label: "cargo test".to_string(),
            command: Some("cargo test".to_string()),
            cwd: None,
            status: BackgroundTaskStatus::Completed,
            started_at_ms: now_ms(),
            settled_at_ms: Some(now_ms()),
            duration_ms: Some(100),
            exit_code: Some(0),
            progress: None,
            summary: None,
            error: None,
            output_preview: None,
            output_file: None,
            resource_links: None,
            parent_tool_call_id: None,
            parent_subagent_id: None,
            can_stop: Some(false),
            has_output: Some(false),
            is_daemon: Some(false),
        }));

        sleep(Duration::from_millis(30)).await;

        let _ = events_tx.send(ClientEvent::AssistantTextDelta {
            delta: "All tests passed!".to_string(),
        });

        sleep(Duration::from_millis(50)).await;

        let (snap_streaming, _) = active.attach(None);

        assert_eq!(
            snap_streaming.slots.phase,
            ChatPhase::Prompting,
            "phase must stay Prompting during reactive follow-up streaming"
        );

        // Wait for the reactive idle settle window to finish cleanly.
        let mut settled = false;

        for _ in 0..40 {
            let (snap, _) = active.attach(None);

            if snap.slots.phase == ChatPhase::Ready {
                settled = true;

                break;
            }

            sleep(Duration::from_millis(100)).await;
        }

        assert!(
            settled,
            "phase must return to Ready after reactive follow-up finishes"
        );

        active.close().await;
    }

    #[tokio::test]
    async fn background_wait_cancel_and_daemon_task_return_to_ready() {
        let dir = TempDir::new().expect("temp dir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

        let workspace = WorkspaceConfig {
            id: WorkspaceId::from("ws-bg-2"),
            name: "Bg2".to_string(),
            root_path: dir.path().to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            temporary: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        };

        db.lock().upsert_workspace(&workspace, None).expect("ws");

        // 1. Clicking Stop while awaiting a background task returns immediately to Ready.
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let client: SharedAgentClient = Arc::new(BackgroundTurnClient {
            events_tx,
            is_daemon: false,
            task_id: "conv-2/task-stop".to_string(),
        });

        let record = ChatRecord {
            chat_id: ChatId::from("chat-bg-cancel"),
            workspace_id: workspace.id.clone(),
            provider_id: None,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from("ext-bg-cancel"),
            cwd: workspace.root_path.clone(),
            title: "Bg Cancel".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
        };

        db.lock().upsert_chat(&record).expect("chat");

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db: Arc::clone(&db),
            blobs: Arc::clone(&blobs),
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        active
            .submit_prompt("Run long job".to_string(), Vec::new(), Vec::new())
            .expect("submit");

        sleep(Duration::from_millis(80)).await;

        assert_eq!(active.attach(None).0.slots.phase, ChatPhase::Prompting);

        active.cancel_turn().await.expect("cancel turn");

        assert_eq!(active.attach(None).0.slots.phase, ChatPhase::Ready);

        active.close().await;

        // Long-lived daemons (IsDaemon: true) must not hold the chat in Prompting after EndTurn.
        let (daemon_tx, daemon_rx) = mpsc::unbounded_channel();

        let daemon_client: SharedAgentClient = Arc::new(BackgroundTurnClient {
            events_tx: daemon_tx,
            is_daemon: true,
            task_id: "conv-2/task-daemon".to_string(),
        });

        let daemon_record = ChatRecord {
            chat_id: ChatId::from("chat-bg-daemon"),
            workspace_id: workspace.id.clone(),
            provider_id: None,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from("ext-bg-daemon"),
            cwd: workspace.root_path.clone(),
            title: "Bg Daemon".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
        };

        db.lock().upsert_chat(&daemon_record).expect("daemon chat");

        let daemon_active = ActiveChat::open(ActiveChatInit {
            record: daemon_record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(daemon_client),
            events_rx: Some(daemon_rx),
            publisher_config: ViewPublisherConfig::default(),
            db,
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        daemon_active
            .submit_prompt("Start dev server".to_string(), Vec::new(), Vec::new())
            .expect("submit daemon");

        sleep(Duration::from_millis(80)).await;

        assert_eq!(
            daemon_active.attach(None).0.slots.phase,
            ChatPhase::Ready,
            "daemon background tasks must not keep the composer locked in Prompting"
        );

        daemon_active.close().await;
    }

    #[tokio::test]
    async fn active_chat_multi_step_tool_turn_tracks_model_time_without_inflated_tps() {
        use crate::agent_client::{TurnUsageMetricsSample, TurnUsageMetricsScope};

        struct MultiStepMetricsClient {
            events_tx: mpsc::UnboundedSender<ClientEvent>,
        }

        impl AgentClient for MultiStepMetricsClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: Some("MockAntigravity".to_string()),
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-multi-step"),
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn resume_chat(
                &self,
                external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn fork_chat(
                &self,
                source_external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(source_external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _external_chat_id: ExternalChatId,
                _submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                let events_tx = self.events_tx.clone();

                Box::pin(async move {
                    // Step 1: silent thinking + tool call generation (~120ms).
                    sleep(Duration::from_millis(120)).await;

                    let _ = events_tx.send(ClientEvent::ToolCallStarted {
                        tool_call_id: ToolCallId::from("call-1"),
                        name: "read_file".to_string(),
                        title: "Read Cargo.toml".to_string(),
                        tool_kind: ToolCallKind::Read,
                        status: ToolCallStatus::InProgress,
                        locations: Vec::new(),
                        input_text: None,
                    });

                    // Tool execution wait (~20ms).
                    sleep(Duration::from_millis(20)).await;

                    let _ = events_tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from("call-1"),
                        name: None,
                        title: None,
                        tool_kind: None,
                        status: Some(ToolCallStatus::Completed),
                        locations: Vec::new(),
                        diffs: Vec::new(),
                        images: Vec::new(),
                        input_text: None,
                        output_text: Some("ok".to_string()),
                        exit_code: Some(0),
                    }));

                    // Step 2: silent thinking (~160ms), then brief visible reply (~20ms).
                    sleep(Duration::from_millis(160)).await;

                    let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                        delta: "12".to_string(),
                    });

                    sleep(Duration::from_millis(20)).await;

                    let _ = events_tx.send(ClientEvent::TurnUsageMetrics(TurnUsageMetricsSample {
                        scope: TurnUsageMetricsScope::Turn,
                        call_id: None,
                        total_input_tokens: Some(25_465),
                        cached_read_tokens: Some(11_496),
                        cache_write_tokens: Some(0),
                        output_tokens: Some(309),
                        cumulative_output_tokens: None,
                        thought_tokens: Some(276),
                        api_ttft_ms: None,
                    }));

                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                })
            }

            fn cancel_turn(
                &self,
                _external_chat_id: ExternalChatId,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _external_chat_id: ExternalChatId,
                _mode_id: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _external_chat_id: ExternalChatId,
                _config_id: String,
                _value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        let dir = TempDir::new().expect("tempdir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

        let workspace = WorkspaceConfig {
            id: WorkspaceId::from("ws-multi-step"),
            name: "MultiStep".to_string(),
            root_path: dir.path().to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            temporary: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        };

        db.lock()
            .upsert_workspace(&workspace, None)
            .expect("workspace");

        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let client: SharedAgentClient = Arc::new(MultiStepMetricsClient { events_tx });

        let record = ChatRecord {
            chat_id: ChatId::from("chat-multi-step"),
            workspace_id: workspace.id.clone(),
            provider_id: None,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from("ext-multi-step"),
            cwd: workspace.root_path.clone(),
            title: "Multi-step metrics".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
        };

        db.lock().upsert_chat(&record).expect("chat");

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db,
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        active
            .submit_prompt("Read Cargo.toml".to_string(), Vec::new(), Vec::new())
            .expect("submit");

        for _ in 0..80 {
            if active.attach(None).0.slots.phase == ChatPhase::Ready
                && active
                    .attach(None)
                    .0
                    .slots
                    .turn_metrics
                    .as_ref()
                    .is_some_and(|m| !m.streaming)
            {
                break;
            }

            sleep(Duration::from_millis(15)).await;
        }

        let settled = active
            .attach(None)
            .0
            .slots
            .turn_metrics
            .expect("settled turn metrics");

        assert!(!settled.streaming);
        assert_eq!(settled.output_tokens, Some(309));
        // Must include both Step 1 (~120ms) and Step 2 (~180ms) model active time (~300ms),
        // not only the final 20ms text chunk.
        assert!(
            settled.generation_ms.unwrap_or(0) >= 200,
            "expected multi-step active generation_ms >= 200ms, got {:?}",
            settled.generation_ms
        );

        active.close().await;
    }

    #[tokio::test]
    async fn background_poller_and_task_rebind_settle_antigravity_turn_to_ready() {
        use std::sync::atomic::AtomicUsize;

        struct PollingSubagentClient {
            events_tx: mpsc::UnboundedSender<ClientEvent>,
            poll_count: Arc<AtomicUsize>,
        }

        impl AgentClient for PollingSubagentClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: Some("MockAntigravity".to_string()),
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-poll"),
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn resume_chat(
                &self,
                external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn fork_chat(
                &self,
                _source_external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async { Err(RuntimeError::unsupported("not used")) })
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _external_chat_id: ExternalChatId,
                _submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                let events_tx = self.events_tx.clone();

                Box::pin(async move {
                    // Emit a provisional background task, rebind it to its canonical ID, and also
                    // spawn a running subagent before EndTurn.
                    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
                        task_id: BackgroundTaskId::from("tc-prov-1"),
                        group_id: "default".to_string(),
                        turn: 1,
                        task_kind: BackgroundTaskKind::Command,
                        label: "Run analysis".to_string(),
                        command: Some("rg foo".to_string()),
                        cwd: None,
                        status: BackgroundTaskStatus::Running,
                        started_at_ms: now_ms(),
                        settled_at_ms: None,
                        duration_ms: None,
                        exit_code: None,
                        progress: None,
                        summary: None,
                        error: None,
                        output_preview: None,
                        output_file: None,
                        resource_links: None,
                        parent_tool_call_id: None,
                        parent_subagent_id: None,
                        can_stop: Some(false),
                        has_output: Some(false),
                        is_daemon: Some(false),
                    }));

                    let _ = events_tx.send(ClientEvent::BackgroundTaskRebound {
                        from_task_id: BackgroundTaskId::from("tc-prov-1"),
                        to_task_id: BackgroundTaskId::from("conv-poll/task-5"),
                    });

                    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
                        task_id: BackgroundTaskId::from("conv-poll/task-5"),
                        group_id: "default".to_string(),
                        turn: 1,
                        task_kind: BackgroundTaskKind::Command,
                        label: "Run analysis".to_string(),
                        command: Some("rg foo".to_string()),
                        cwd: None,
                        status: BackgroundTaskStatus::Running,
                        started_at_ms: now_ms(),
                        settled_at_ms: None,
                        duration_ms: None,
                        exit_code: None,
                        progress: None,
                        summary: None,
                        error: None,
                        output_preview: None,
                        output_file: None,
                        resource_links: None,
                        parent_tool_call_id: None,
                        parent_subagent_id: None,
                        can_stop: Some(false),
                        has_output: Some(false),
                        is_daemon: Some(false),
                    }));

                    let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                        subagent_id: SubagentId::from("sub-poll-1"),
                        status: Some(SubagentStatus::Running),
                        started_at_ms: Some(now_ms()),
                        ..SubagentDelta::default()
                    }));

                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                })
            }

            fn cancel_turn(
                &self,
                _external_chat_id: ExternalChatId,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _external_chat_id: ExternalChatId,
                _mode_id: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _external_chat_id: ExternalChatId,
                _config_id: String,
                _value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn poll_background_work(&self, _external_chat_id: ExternalChatId) -> BoxFuture<'_, ()> {
                let events_tx = self.events_tx.clone();
                let count = self.poll_count.fetch_add(1, Ordering::AcqRel);

                Box::pin(async move {
                    if count == 0 {
                        let _ =
                            events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
                                task_id: BackgroundTaskId::from("conv-poll/task-5"),
                                group_id: "default".to_string(),
                                turn: 1,
                                task_kind: BackgroundTaskKind::Command,
                                label: "Run analysis".to_string(),
                                command: Some("rg foo".to_string()),
                                cwd: None,
                                status: BackgroundTaskStatus::Completed,
                                started_at_ms: now_ms(),
                                settled_at_ms: Some(now_ms()),
                                duration_ms: Some(100),
                                exit_code: Some(0),
                                progress: None,
                                summary: None,
                                error: None,
                                output_preview: None,
                                output_file: None,
                                resource_links: None,
                                parent_tool_call_id: None,
                                parent_subagent_id: None,
                                can_stop: Some(false),
                                has_output: Some(false),
                                is_daemon: Some(false),
                            }));

                        let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                            subagent_id: SubagentId::from("sub-poll-1"),
                            status: Some(SubagentStatus::Completed),
                            settled_at_ms: Some(now_ms()),
                            ..SubagentDelta::default()
                        }));
                    }
                })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        let dir = TempDir::new().expect("temp dir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let poll_count = Arc::new(AtomicUsize::new(0));

        let client: SharedAgentClient = Arc::new(PollingSubagentClient {
            events_tx,
            poll_count: Arc::clone(&poll_count),
        });

        let workspace = WorkspaceConfig {
            id: WorkspaceId::from("ws-poll"),
            name: "Poll".to_string(),
            root_path: dir.path().to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: None,
            default_provider_id: None,
            temporary: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        };

        db.lock().upsert_workspace(&workspace, None).expect("ws");

        let record = ChatRecord {
            chat_id: ChatId::from("chat-poll-settle"),
            workspace_id: workspace.id.clone(),
            provider_id: None,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from("ext-poll"),
            cwd: workspace.root_path.clone(),
            title: "Poll Settle".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
        };

        db.lock().upsert_chat(&record).expect("chat");

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db,
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        active
            .submit_prompt("Analyze files".to_string(), Vec::new(), Vec::new())
            .expect("submit");

        sleep(Duration::from_millis(80)).await;

        let (waiting_snap, _) = active.attach(None);

        assert_eq!(waiting_snap.slots.phase, ChatPhase::Prompting);
        assert_eq!(
            waiting_snap.slots.background_tasks.as_ref().map(Vec::len),
            Some(1),
            "rebound task must replace provisional task instead of duplicating"
        );

        let mut settled = false;

        for _ in 0..80 {
            if active.attach(None).0.slots.phase == ChatPhase::Ready {
                settled = true;

                break;
            }

            sleep(Duration::from_millis(100)).await;
        }

        assert!(
            poll_count.load(Ordering::Acquire) >= 1,
            "background work poller must poll while waiting_for_background_work is true"
        );
        assert!(
            settled,
            "chat must settle to Ready once poller reconciles background task and subagent"
        );

        // Verify start and settlement entries both exist when intervening items separate them.
        let (final_snap, _) = active.attach(None);

        let bg_items: Vec<&BackgroundTaskItem> = final_snap
            .items
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::BackgroundTask(bt) => Some(bt.as_ref()),
                _ => None,
            })
            .collect();

        assert_eq!(
            bg_items.len(),
            2,
            "background task settling after intervening subagent item must emit both start and finish entries"
        );
        assert!(!bg_items[0].is_settlement_entry());
        assert!(bg_items[1].is_settlement_entry());
        assert_eq!(bg_items[0].task_id.as_str(), "conv-poll/task-5");
        assert_eq!(bg_items[1].task_id.as_str(), "conv-poll/task-5");

        active.close().await;
    }

    #[tokio::test]
    async fn incremental_checkpoint_preserves_untouched_rows_and_start_turn_does_not_block_on_db() {
        struct DeferredReplyClient {
            prompt_started_tx: Mutex<Option<oneshot::Sender<()>>>,
            release_reply_rx: Mutex<Option<oneshot::Receiver<()>>>,
            events_tx: mpsc::UnboundedSender<ClientEvent>,
        }

        impl AgentClient for DeferredReplyClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: None,
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-inc"),
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn resume_chat(
                &self,
                external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn fork_chat(
                &self,
                source_external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id: source_external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _external_chat_id: ExternalChatId,
                _submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                let started_tx = self.prompt_started_tx.lock().take();
                let release_rx = self.release_reply_rx.lock().take();
                let events_tx = self.events_tx.clone();

                Box::pin(async move {
                    if let Some(tx) = started_tx {
                        let _ = tx.send(());
                    }

                    if let Some(rx) = release_rx {
                        let _ = rx.await;
                    }

                    let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                        delta: "second reply".to_string(),
                    });

                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                })
            }

            fn cancel_turn(
                &self,
                _external_chat_id: ExternalChatId,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _external_chat_id: ExternalChatId,
                _mode_id: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _external_chat_id: ExternalChatId,
                _config_id: String,
                _value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        let dir = TempDir::new().expect("temp dir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let chat_id = ChatId::from("chat-incremental");

        let seed_items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u1"),
                turn: 1,
                text: "historical turn 1".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: 100,
            })),
            TranscriptItem::Notice(Box::new(NoticeItem {
                id: TranscriptItemId::from("n1"),
                turn: 1,
                level: NoticeLevel::Info,
                notice_kind: NoticeKind::General,
                message: "historical note".to_string(),
                created_at_ms: 101,
            })),
        ];

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: WorkspaceId::from("ws-inc"),
            provider_id: None,
            provider_kind: ProviderKind::Claude,
            external_chat_id: ExternalChatId::from("ext-inc"),
            cwd: dir.path().to_string_lossy().to_string(),
            title: "Incremental test".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            pending_handoff_text: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        };

        {
            let guard = db.lock();

            guard
                .upsert_workspace(
                    &WorkspaceConfig {
                        id: WorkspaceId::from("ws-inc"),
                        name: "WS".to_string(),
                        root_path: dir.path().to_string_lossy().to_string(),
                        additional_dirs: Vec::new(),
                        trust_policy: None,
                        default_provider_id: None,
                        temporary: false,
                        created_at_ms: 1,
                        updated_at_ms: 1,
                    },
                    None,
                )
                .expect("upsert workspace");

            guard.upsert_chat(&record).expect("upsert chat");

            guard
                .replace_transcript(&chat_id, &seed_items)
                .expect("seed transcript");
        }

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (prompt_started_tx, prompt_started_rx) = oneshot::channel();
        let (release_reply_tx, release_reply_rx) = oneshot::channel();

        let client: SharedAgentClient = Arc::new(DeferredReplyClient {
            prompt_started_tx: Mutex::new(Some(prompt_started_tx)),
            release_reply_rx: Mutex::new(Some(release_reply_rx)),
            events_tx,
        });

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: seed_items,
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db: Arc::clone(&db),
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        // Stamp a sentinel directly onto seq 0 in SQLite AFTER ActiveChat::open. If subsequent
        // checkpoints run incrementally (not FullReplace), seq 0 stays untouched in SQLite.
        let sentinel_row = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u1-sentinel"),
            turn: 1,
            text: "untouched historical row".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 100,
        }));

        db.lock()
            .upsert_transcript_item(&chat_id, 0, &sentinel_row)
            .expect("write sentinel");

        // Hold `db.lock()` on a separate OS thread while calling `submit_prompt` to prove
        // `start_turn` returns immediately and dispatches `send_prompt` without blocking on SQLite.
        let (db_locked_tx, db_locked_rx) = oneshot::channel();
        let (release_db_tx, release_db_rx) = std_mpsc::channel::<()>();
        let db_blocker_ref = Arc::clone(&db);

        let db_blocker = thread::spawn(move || {
            let _guard = db_blocker_ref.lock();
            let _ = db_locked_tx.send(());
            let _ = release_db_rx.recv();
        });

        db_locked_rx.await.expect("db blocker acquired lock");

        active
            .submit_prompt("turn 2 prompt".to_string(), Vec::new(), Vec::new())
            .expect("submit prompt while db is locked");

        timeout(Duration::from_secs(2), prompt_started_rx)
            .await
            .expect("send_prompt must start even while db.lock() is held")
            .expect("started channel");

        let _ = release_db_tx.send(());

        db_blocker.join().expect("join db blocker");

        // Release the mock turn reply and wait until turn 2 settles.
        let _ = release_reply_tx.send(());

        let mut settled = false;

        for _ in 0..50 {
            if active.attach(None).0.slots.phase == ChatPhase::Ready {
                settled = true;

                break;
            }

            sleep(Duration::from_millis(20)).await;
        }

        assert!(settled, "turn 2 must complete cleanly");

        let persisted = db
            .lock()
            .get_transcript_tail(&chat_id, 20)
            .expect("read persisted tail");

        // seq 0 still keeps the sentinel -> proves incremental delta was used, not FullReplace!
        assert_eq!(persisted.items[0].id().as_str(), "u1-sentinel");
        assert_eq!(persisted.items[1].id().as_str(), "n1");
        assert!(persisted.items.iter().any(|item| matches!(
            item,
            TranscriptItem::UserMessage(msg) if msg.text == "turn 2 prompt"
        )));
        assert!(persisted.items.iter().any(|item| matches!(
            item,
            TranscriptItem::AssistantMessage(msg) if msg.text == "second reply"
        )));

        active.close().await;
    }

    #[tokio::test]
    async fn client_managed_mcp_permissions_support_session_and_always_allow() {
        use nmd_protocol::chat::{PermissionOption, ToolCallKind};
        use nmd_protocol::id::ToolCallId;
        use nmd_protocol::mcp::McpPermissionTarget;

        let dir = tempfile::tempdir().expect("tempdir");

        let db = Arc::new(Mutex::new(
            SqliteDatabase::open_in_memory().expect("in-memory sqlite"),
        ));

        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let mcp_approvals = Arc::new(Mutex::new(McpApprovalStore::load_from_db(&db.lock())));

        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let record = ChatRecord {
            chat_id: ChatId::from("chat-mcp-perm"),
            workspace_id: WorkspaceId::from("ws-mcp-perm"),
            provider_id: Some(ProviderId::from("antigravity")),
            provider_kind: ProviderKind::Antigravity,
            cwd: dir.path().to_string_lossy().to_string(),
            external_chat_id: ExternalChatId::from("ext-mcp-perm"),
            title: "MCP Review".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            tab_order: 0,
            last_mode_id: Some("auto".to_string()),
            last_model_id: None,
            last_thought_level: None,
            pending_handoff_text: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        };

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: None,
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db: Arc::clone(&db),
            blobs,
            thought_level_memory: None,
            mcp_approvals: Some(Arc::clone(&mcp_approvals)),
            auto_allow_mcp_in_auto_mode: false,
        });

        let make_mcp_prompt = |req_id: &str, server: &str, tool: &str| PermissionPrompt {
            permission_request_id: req_id.to_string(),
            tool_call_id: ToolCallId::from(format!("tc-{req_id}")),
            title: format!("MCP Tool {tool}"),
            tool_kind: ToolCallKind::Execute,
            is_question: false,
            raw_input_preview: None,
            options: vec![
                PermissionOption {
                    option_id: "allow".to_string(),
                    name: "Allow".to_string(),
                    kind: PermissionOptionKind::AllowOnce,
                    warning: None,
                },
                PermissionOption {
                    option_id: "driver_always".to_string(),
                    name: "Driver Always".to_string(),
                    kind: PermissionOptionKind::AllowAlways,
                    warning: None,
                },
                PermissionOption {
                    option_id: "deny".to_string(),
                    name: "Deny".to_string(),
                    kind: PermissionOptionKind::RejectOnce,
                    warning: None,
                },
            ],
            subagent_id: None,
            subagent_label: None,
            mcp_target: McpPermissionTarget::new(server, Some(tool.to_string())),
        };

        // 1. Two concurrent MCP requests for `fastsh` + one non-MCP request.
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        let (tx_shell, rx_shell) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp_prompt("req-fastsh-1", "fastsh", "run"),
                responder: tx1,
            })
            .unwrap();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp_prompt("req-fastsh-2", "fastsh", "run_batch"),
                responder: tx2,
            })
            .unwrap();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: PermissionPrompt {
                    permission_request_id: "req-shell-1".to_string(),
                    tool_call_id: ToolCallId::from("tc-shell-1"),
                    title: "Run cargo test".to_string(),
                    tool_kind: ToolCallKind::Execute,
                    is_question: false,
                    raw_input_preview: None,
                    options: vec![
                        PermissionOption {
                            option_id: "allow".to_string(),
                            name: "Allow".to_string(),
                            kind: PermissionOptionKind::AllowOnce,
                            warning: None,
                        },
                        PermissionOption {
                            option_id: "deny".to_string(),
                            name: "Deny".to_string(),
                            kind: PermissionOptionKind::RejectOnce,
                            warning: None,
                        },
                    ],
                    subagent_id: None,
                    subagent_label: None,
                    mcp_target: None,
                },
                responder: tx_shell,
            })
            .unwrap();

        active.drain_pending_events().await;

        let pending = active.attach(None).0.slots.pending_permissions;

        assert_eq!(pending.len(), 3);

        let fastsh_opt_ids: Vec<&str> = pending[0]
            .options
            .iter()
            .map(|o| o.option_id.as_str())
            .collect();

        assert_eq!(
            fastsh_opt_ids,
            vec![
                "allow",
                MCP_ALLOW_SESSION_OPTION_ID,
                MCP_ALLOW_ALWAYS_OPTION_ID,
                "deny",
            ]
        );

        let shell_opt_ids: Vec<&str> = pending[2]
            .options
            .iter()
            .map(|o| o.option_id.as_str())
            .collect();

        assert_eq!(shell_opt_ids, vec!["allow", "deny"]);

        // 2. Choose "Allow in this session" on req-fastsh-1 -> translates to native "allow",
        //    drains queued req-fastsh-2, leaves req-shell-1 pending, does NOT persist to SQLite.
        active
            .respond_permission(
                "req-fastsh-1",
                PermissionDecision::Selected {
                    option_id: MCP_ALLOW_SESSION_OPTION_ID.to_string(),
                },
            )
            .expect("respond session allow");

        assert_eq!(
            rx1.await.unwrap(),
            PermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );
        assert_eq!(
            rx2.await.unwrap(),
            PermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );
        assert!(
            db.lock()
                .get_mcp_approvals()
                .unwrap()
                .always_allowed_servers
                .is_empty()
        );

        let remaining = active.attach(None).0.slots.pending_permissions;

        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].permission_request_id, "req-shell-1");

        // Resolve shell request normally.
        active
            .respond_permission(
                "req-shell-1",
                PermissionDecision::Selected {
                    option_id: "allow".to_string(),
                },
            )
            .unwrap();

        assert_eq!(
            rx_shell.await.unwrap(),
            PermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );

        // 3. Subsequent `fastsh` call (even different tool / different case) auto-approves immediately.
        let (tx3, rx3) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp_prompt("req-fastsh-3", "FASTSH", "session"),
                responder: tx3,
            })
            .unwrap();

        active.drain_pending_events().await;

        assert_eq!(
            rx3.await.unwrap(),
            PermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );
        assert!(active.attach(None).0.slots.pending_permissions.is_empty());

        // 4. Different MCP server (`renderdoc`) still prompts; choosing "Always allow" persists to SQLite.
        let (tx_rd1, rx_rd1) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp_prompt("req-rd-1", "renderdoc", "open_capture"),
                responder: tx_rd1,
            })
            .unwrap();

        active.drain_pending_events().await;

        assert_eq!(active.attach(None).0.slots.pending_permissions.len(), 1);

        active
            .respond_permission(
                "req-rd-1",
                PermissionDecision::Selected {
                    option_id: MCP_ALLOW_ALWAYS_OPTION_ID.to_string(),
                },
            )
            .expect("respond always allow");

        assert_eq!(
            rx_rd1.await.unwrap(),
            PermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );

        let persisted = db
            .lock()
            .get_mcp_approvals()
            .expect("read persisted approvals");

        assert_eq!(persisted.always_allowed_servers.len(), 1);
        assert_eq!(persisted.always_allowed_servers[0].server_name, "renderdoc");

        // Next `renderdoc` call auto-approves immediately.
        let (tx_rd2, rx_rd2) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp_prompt("req-rd-2", "renderdoc", "pick_pixel"),
                responder: tx_rd2,
            })
            .unwrap();

        active.drain_pending_events().await;

        assert_eq!(
            rx_rd2.await.unwrap(),
            PermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );

        // 5. Revoking restores prompting immediately.
        assert!(mcp_approvals.lock().revoke_always_allow("renderdoc"));

        active.revoke_session_mcp_server("renderdoc");

        let (tx_rd3, _rx_rd3) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp_prompt("req-rd-3", "renderdoc", "pick_pixel"),
                responder: tx_rd3,
            })
            .unwrap();

        active.drain_pending_events().await;

        assert_eq!(active.attach(None).0.slots.pending_permissions.len(), 1);

        active.close().await;
    }

    #[tokio::test]
    async fn antigravity_auto_allow_mcp_in_auto_mode_respects_mode_and_live_toggle() {
        use nmd_protocol::chat::{
            ChatConfigOptionType, ConfigSelectOption, PermissionOption, ToolCallKind,
        };
        use nmd_protocol::id::ToolCallId;
        use nmd_protocol::mcp::McpPermissionTarget;

        let dir = tempfile::tempdir().expect("tempdir");

        let db = Arc::new(Mutex::new(
            SqliteDatabase::open_in_memory().expect("in-memory sqlite"),
        ));

        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let record = ChatRecord {
            chat_id: ChatId::from("chat-agy-auto-mcp"),
            workspace_id: WorkspaceId::from("ws-agy-auto-mcp"),
            provider_id: Some(ProviderId::from("antigravity")),
            provider_kind: ProviderKind::Antigravity,
            cwd: dir.path().to_string_lossy().to_string(),
            external_chat_id: ExternalChatId::from("ext-agy-auto-mcp"),
            title: "Antigravity Auto MCP".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            tab_order: 0,
            last_mode_id: Some("auto".to_string()),
            last_model_id: None,
            last_thought_level: None,
            pending_handoff_text: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        };

        let initial_slots = ViewSlots {
            phase: ChatPhase::Ready,
            config_options: vec![ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                description: None,
                category: Some("mode".to_string()),
                option_type: ChatConfigOptionType::Select,
                current_value: "auto".to_string(),
                options: vec![
                    ConfigSelectOption {
                        value: "auto".to_string(),
                        name: "Auto".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                    ConfigSelectOption {
                        value: "ask".to_string(),
                        name: "Ask".to_string(),
                        description: None,
                        is_custom: None,
                        is_favorite: None,
                    },
                ],
            }],
            ..ViewSlots::default()
        };

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots,
            capabilities: ClientCapabilities::default(),
            client: None,
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db,
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        let make_mcp = |req_id: &str, server: &str| PermissionPrompt {
            permission_request_id: req_id.to_string(),
            tool_call_id: ToolCallId::from(format!("tc-{req_id}")),
            title: format!("MCP Tool {server}"),
            tool_kind: ToolCallKind::Execute,
            is_question: false,
            raw_input_preview: None,
            options: vec![
                PermissionOption {
                    option_id: "allow".to_string(),
                    name: "Allow".to_string(),
                    kind: PermissionOptionKind::AllowOnce,
                    warning: None,
                },
                PermissionOption {
                    option_id: "deny".to_string(),
                    name: "Deny".to_string(),
                    kind: PermissionOptionKind::RejectOnce,
                    warning: None,
                },
            ],
            subagent_id: None,
            subagent_label: None,
            mcp_target: McpPermissionTarget::new(server, Some("run".to_string())),
        };

        let make_shell = |req_id: &str| PermissionPrompt {
            permission_request_id: req_id.to_string(),
            tool_call_id: ToolCallId::from(format!("tc-{req_id}")),
            title: "Run cargo test".to_string(),
            tool_kind: ToolCallKind::Execute,
            is_question: false,
            raw_input_preview: None,
            options: vec![
                PermissionOption {
                    option_id: "allow".to_string(),
                    name: "Allow".to_string(),
                    kind: PermissionOptionKind::AllowOnce,
                    warning: None,
                },
                PermissionOption {
                    option_id: "deny".to_string(),
                    name: "Deny".to_string(),
                    kind: PermissionOptionKind::RejectOnce,
                    warning: None,
                },
            ],
            subagent_id: None,
            subagent_label: None,
            mcp_target: None,
        };

        // 1. Default OFF: MCP + shell both prompt in Auto mode.
        let (tx_mcp1, rx_mcp1) = oneshot::channel();
        let (tx_shell1, rx_shell1) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp("mcp-1", "fastsh"),
                responder: tx_mcp1,
            })
            .unwrap();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_shell("shell-1"),
                responder: tx_shell1,
            })
            .unwrap();

        active.drain_pending_events().await;

        assert_eq!(active.attach(None).0.slots.pending_permissions.len(), 2);

        // 2. Toggle ON live: queued MCP prompt is auto-approved immediately, shell stays pending.
        active.set_auto_allow_mcp_in_auto_mode(true);

        assert_eq!(
            rx_mcp1.await.unwrap(),
            PermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );

        let pending = active.attach(None).0.slots.pending_permissions;

        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].permission_request_id, "shell-1");

        active
            .respond_permission(
                "shell-1",
                PermissionDecision::Selected {
                    option_id: "allow".to_string(),
                },
            )
            .unwrap();

        assert_eq!(
            rx_shell1.await.unwrap(),
            PermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );

        // 3. Any other MCP server auto-approves in Auto mode, while non-MCP shell still prompts.
        let (tx_mcp2, rx_mcp2) = oneshot::channel();
        let (tx_shell2, _rx_shell2) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp("mcp-2", "renderdoc"),
                responder: tx_mcp2,
            })
            .unwrap();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_shell("shell-2"),
                responder: tx_shell2,
            })
            .unwrap();

        active.drain_pending_events().await;

        assert_eq!(
            rx_mcp2.await.unwrap(),
            PermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );

        let pending = active.attach(None).0.slots.pending_permissions;

        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].permission_request_id, "shell-2");

        // 4. Switch out of Auto mode (to "ask"): MCP prompts again even while toggle is ON.
        events_tx
            .send(ClientEvent::ModeChanged {
                mode_id: "ask".to_string(),
            })
            .unwrap();

        let (tx_mcp3, _rx_mcp3) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp("mcp-3", "fastsh"),
                responder: tx_mcp3,
            })
            .unwrap();

        active.drain_pending_events().await;

        let pending = active.attach(None).0.slots.pending_permissions;

        assert_eq!(pending.len(), 2);
        assert!(pending.iter().any(|p| p.permission_request_id == "mcp-3"));

        // 5. Switch back to Auto mode, then toggle OFF: MCP prompts again.
        events_tx
            .send(ClientEvent::ModeChanged {
                mode_id: "auto".to_string(),
            })
            .unwrap();

        active.drain_pending_events().await;

        active.set_auto_allow_mcp_in_auto_mode(false);

        let (tx_mcp4, _rx_mcp4) = oneshot::channel();

        events_tx
            .send(ClientEvent::PermissionRequested {
                prompt: make_mcp("mcp-4", "fastsh"),
                responder: tx_mcp4,
            })
            .unwrap();

        active.drain_pending_events().await;

        assert!(
            active
                .attach(None)
                .0
                .slots
                .pending_permissions
                .iter()
                .any(|p| p.permission_request_id == "mcp-4")
        );

        active.close().await;
    }

    #[test]
    fn build_question_receipt_resolves_option_labels_and_folds_optional_freeform() {
        use nmd_protocol::chat::{QuestionFieldKind, QuestionOption, QuestionPromptSource};

        let q1_prompt = "How should gpui_tokio be handled?";
        let q2_prompt = "Switch CI workflows to the standalone repo?";

        let prompt = QuestionPrompt {
            question_request_id: "req-1".to_string(),
            source: QuestionPromptSource::ElicitationForm,
            tool_call_id: None,
            message: Some("The agent has 2 questions.".to_string()),
            questions: vec![
                QuestionField {
                    id: "q1".to_string(),
                    header: None,
                    prompt: q1_prompt.to_string(),
                    input_kind: QuestionFieldKind::SingleSelect,
                    options: vec![
                        QuestionOption {
                            id: "1".to_string(),
                            label: "Keep local third_party/gpui_tokio".to_string(),
                            description: None,
                            recommended: Some(true),
                        },
                        QuestionOption {
                            id: "2".to_string(),
                            label: "Move into gpui repo".to_string(),
                            description: None,
                            recommended: None,
                        },
                    ],
                    required: true,
                    allow_other: false,
                    other_field_id: None,
                    other_placeholder: None,
                    default_value: None,
                    min_length: None,
                    min_items: None,
                    max_items: None,
                },
                QuestionField {
                    id: "q1_freeform".to_string(),
                    header: None,
                    prompt: format!("Optional free-form answer to: {q1_prompt}"),
                    input_kind: QuestionFieldKind::Text,
                    options: Vec::new(),
                    required: false,
                    allow_other: false,
                    other_field_id: None,
                    other_placeholder: None,
                    default_value: None,
                    min_length: None,
                    min_items: None,
                    max_items: None,
                },
                QuestionField {
                    id: "q2".to_string(),
                    header: None,
                    prompt: q2_prompt.to_string(),
                    input_kind: QuestionFieldKind::MultiSelect,
                    options: vec![
                        QuestionOption {
                            id: "ci".to_string(),
                            label: "Update CI".to_string(),
                            description: None,
                            recommended: None,
                        },
                        QuestionOption {
                            id: "release".to_string(),
                            label: "Update release workflows".to_string(),
                            description: None,
                            recommended: None,
                        },
                    ],
                    required: false,
                    allow_other: false,
                    other_field_id: None,
                    other_placeholder: None,
                    default_value: None,
                    min_length: None,
                    min_items: None,
                    max_items: None,
                },
                QuestionField {
                    id: "q2_freeform".to_string(),
                    header: None,
                    prompt: format!("Optional free-form answer to: {q2_prompt}"),
                    input_kind: QuestionFieldKind::Text,
                    options: Vec::new(),
                    required: false,
                    allow_other: false,
                    other_field_id: None,
                    other_placeholder: None,
                    default_value: None,
                    min_length: None,
                    min_items: None,
                    max_items: None,
                },
            ],
            subagent_id: None,
            subagent_label: None,
        };

        let mut answers = BTreeMap::new();

        answers.insert("q1".to_string(), Value::String("1".to_string()));

        answers.insert(
            "q2".to_string(),
            Value::Array(vec![
                Value::String("ci".to_string()),
                Value::String("release".to_string()),
            ]),
        );

        answers.insert(
            "q2_freeform".to_string(),
            Value::String("Also update docs".to_string()),
        );

        let receipt = build_question_receipt(&prompt, &QuestionDecision::Accepted { answers }, 1);

        assert_eq!(receipt.outcome, QuestionAnswerOutcome::Answered);
        assert_eq!(receipt.entries.len(), 2);
        assert_eq!(receipt.entries[0].question, q1_prompt);
        assert_eq!(
            receipt.entries[0].answer,
            "Keep local third_party/gpui_tokio"
        );
        assert_eq!(receipt.entries[0].skipped, None);
        assert_eq!(receipt.entries[1].question, q2_prompt);
        assert_eq!(
            receipt.entries[1].answer,
            "Update CI, Update release workflows, Also update docs (write-in)"
        );
        assert_eq!(receipt.entries[1].skipped, None);

        // Verify receipts also resolve write-in answers when fields are already folded via `other_field_id`.
        use nmd_protocol::chat::fold_optional_freeform_fields;

        let folded_prompt = QuestionPrompt {
            questions: fold_optional_freeform_fields(prompt.questions),
            ..prompt
        };

        assert_eq!(folded_prompt.questions.len(), 2);

        let mut folded_answers = BTreeMap::new();

        folded_answers.insert(
            "q1_freeform".to_string(),
            Value::String("Use a workspace crate".to_string()),
        );

        folded_answers.insert(
            "q2".to_string(),
            Value::Array(vec![Value::String("ci".to_string())]),
        );

        folded_answers.insert(
            "q2_freeform".to_string(),
            Value::String("Also update docs".to_string()),
        );

        let folded_receipt = build_question_receipt(
            &folded_prompt,
            &QuestionDecision::Accepted {
                answers: folded_answers,
            },
            2,
        );

        assert_eq!(folded_receipt.entries.len(), 2);
        assert_eq!(
            folded_receipt.entries[0].answer,
            "Use a workspace crate (write-in)"
        );
        assert_eq!(folded_receipt.entries[0].skipped, None);
        assert_eq!(
            folded_receipt.entries[1].answer,
            "Update CI, Also update docs (write-in)"
        );
        assert_eq!(folded_receipt.entries[1].skipped, None);
    }

    #[tokio::test]
    async fn context_compacted_client_event_emits_deduplicated_notice() {
        let dir = TempDir::new().expect("temp dir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let chat_id = ChatId::from("chat-compacted");

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: WorkspaceId::from("ws-cmp"),
            provider_id: None,
            provider_kind: ProviderKind::Claude,
            external_chat_id: ExternalChatId::from("ext-cmp"),
            cwd: dir.path().to_string_lossy().to_string(),
            title: "Compacted test".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            pending_handoff_text: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        };

        {
            let guard = db.lock();

            guard
                .upsert_workspace(
                    &WorkspaceConfig {
                        id: WorkspaceId::from("ws-cmp"),
                        name: "WS".to_string(),
                        root_path: dir.path().to_string_lossy().to_string(),
                        additional_dirs: Vec::new(),
                        trust_policy: None,
                        default_provider_id: None,
                        temporary: false,
                        created_at_ms: 1,
                        updated_at_ms: 1,
                    },
                    None,
                )
                .expect("upsert workspace");

            guard.upsert_chat(&record).expect("upsert chat");
        }

        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: None,
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db: Arc::clone(&db),
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        let _ = events_tx.send(ClientEvent::AssistantTextDelta {
            delta: "Before compaction".to_string(),
        });

        let _ = events_tx.send(ClientEvent::ContextCompacted { message: None });

        let _ = events_tx.send(ClientEvent::ContextCompacted {
            message: Some("Duplicate".to_string()),
        });

        let _ = events_tx.send(ClientEvent::AssistantTextDelta {
            delta: "After compaction".to_string(),
        });

        let _ = events_tx.send(ClientEvent::ContextCompacted { message: None });

        active.drain_pending_events().await;

        let (snapshot, _) = active.attach(None);

        let compacted_count = snapshot
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    TranscriptItem::Notice(notice)
                        if notice.notice_kind == NoticeKind::ContextCompacted
                )
            })
            .count();

        assert_eq!(compacted_count, 2);
        assert!(matches!(
            &snapshot.items[0],
            TranscriptItem::AssistantMessage(msg) if msg.text == "Before compaction" && !msg.streaming
        ));
        assert!(matches!(
            &snapshot.items[1],
            TranscriptItem::Notice(notice)
                if notice.notice_kind == NoticeKind::ContextCompacted
                    && notice.message == "Conversation compacted"
        ));
        assert!(matches!(
            &snapshot.items[2],
            TranscriptItem::AssistantMessage(msg) if msg.text == "After compaction" && !msg.streaming
        ));
        assert!(matches!(
            &snapshot.items[3],
            TranscriptItem::Notice(notice)
                if notice.notice_kind == NoticeKind::ContextCompacted
        ));
    }

    #[tokio::test]
    async fn continuing_conversation_dismisses_pending_artifact_review_while_explicit_approval_is_preserved()
     {
        let dir = TempDir::new().expect("temp dir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

        let record = ChatRecord {
            chat_id: ChatId::from("chat-art-review"),
            workspace_id: WorkspaceId::from("ws-art"),
            provider_id: None,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from("ext-art"),
            cwd: dir.path().to_string_lossy().to_string(),
            title: "Plan review test".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            pending_handoff_text: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        };

        {
            let guard = db.lock();

            guard
                .upsert_workspace(
                    &WorkspaceConfig {
                        id: WorkspaceId::from("ws-art"),
                        name: "WS".to_string(),
                        root_path: dir.path().to_string_lossy().to_string(),
                        additional_dirs: Vec::new(),
                        trust_policy: None,
                        default_provider_id: None,
                        temporary: false,
                        created_at_ms: 1,
                        updated_at_ms: 1,
                    },
                    None,
                )
                .expect("upsert workspace");

            guard.upsert_chat(&record).expect("upsert chat");
        }

        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let client: SharedAgentClient = Arc::new(ImmediateReplyClient {
            events_tx: events_tx.clone(),
        });

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db: Arc::clone(&db),
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        let _ = events_tx.send(ClientEvent::ArtifactUpserted(ArtifactUpsertData {
            artifact_id: "plan-1".to_string(),
            artifact_kind: ArtifactKind::Plan,
            title: "implementation_plan.md".to_string(),
            summary: Some("Initial plan".to_string()),
            path: Some("implementation_plan.md".to_string()),
            request_feedback: true,
            status: ArtifactStatus::AwaitingReview,
        }));

        active.drain_pending_events().await;

        let (snap_before, _) = active.attach(None);

        assert_eq!(
            snap_before
                .slots
                .latest_plan_artifact
                .as_ref()
                .map(|art| art.status),
            Some(ArtifactStatus::AwaitingReview)
        );

        active
            .submit_prompt("Change step 2 instead".to_string(), Vec::new(), Vec::new())
            .expect("submit follow-up");

        for _ in 0..50 {
            if active.phase() == ChatPhase::Ready {
                break;
            }

            sleep(Duration::from_millis(10)).await;
        }

        let (snap_after_continue, _) = active.attach(None);

        assert_eq!(
            snap_after_continue
                .slots
                .latest_plan_artifact
                .as_ref()
                .map(|art| art.status),
            Some(ArtifactStatus::Dismissed)
        );
        assert!(snap_after_continue.items.iter().any(|item| matches!(
            item,
            TranscriptItem::Artifact(art)
                if art.artifact_id == "plan-1" && art.status == ArtifactStatus::Dismissed
        )));

        let _ = events_tx.send(ClientEvent::ArtifactUpserted(ArtifactUpsertData {
            artifact_id: "plan-2".to_string(),
            artifact_kind: ArtifactKind::Plan,
            title: "implementation_plan.md".to_string(),
            summary: Some("Revised plan".to_string()),
            path: Some("implementation_plan.md".to_string()),
            request_feedback: true,
            status: ArtifactStatus::AwaitingReview,
        }));

        active.drain_pending_events().await;

        assert!(active.set_artifact_status("plan-2", ArtifactStatus::Approved));

        active
            .submit_prompt(
                "Proceed with implementation_plan.md".to_string(),
                Vec::new(),
                Vec::new(),
            )
            .expect("submit proceed");

        for _ in 0..50 {
            if active.phase() == ChatPhase::Ready {
                break;
            }

            sleep(Duration::from_millis(10)).await;
        }

        let (snap_after_approve, _) = active.attach(None);

        assert_eq!(
            snap_after_approve
                .slots
                .latest_plan_artifact
                .as_ref()
                .map(|art| (art.artifact_id.as_str(), art.status)),
            Some(("plan-2", ArtifactStatus::Approved))
        );
    }

    #[test]
    fn dismiss_superseded_artifact_reviews_uses_turn_order() {
        let mut items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u1"),
                turn: 1,
                text: "Draft a plan".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: 1,
            })),
            TranscriptItem::Artifact(Box::new(ArtifactItem {
                id: TranscriptItemId::from("artifact-old"),
                turn: 1,
                artifact_id: "old-plan".to_string(),
                artifact_kind: ArtifactKind::Plan,
                title: "old.md".to_string(),
                summary: None,
                path: Some("old.md".to_string()),
                request_feedback: true,
                status: ArtifactStatus::AwaitingReview,
                created_at_ms: 2,
            })),
            TranscriptItem::Artifact(Box::new(ArtifactItem {
                id: TranscriptItemId::from("artifact-updated-in-place"),
                turn: 2,
                artifact_id: "latest-plan".to_string(),
                artifact_kind: ArtifactKind::Plan,
                title: "latest.md".to_string(),
                summary: None,
                path: Some("latest.md".to_string()),
                request_feedback: true,
                status: ArtifactStatus::AwaitingReview,
                created_at_ms: 4,
            })),
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u2"),
                turn: 2,
                text: "Revise it".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: 3,
            })),
        ];

        dismiss_superseded_artifact_reviews(&mut items);

        assert!(matches!(
            &items[1],
            TranscriptItem::Artifact(art) if art.status == ArtifactStatus::Dismissed
        ));
        assert!(matches!(
            &items[2],
            TranscriptItem::Artifact(art) if art.status == ArtifactStatus::AwaitingReview
        ));
    }

    #[tokio::test]
    async fn turn_status_persists_completed_plan_and_clears_slot_on_next_turn() {
        struct PlanOnFirstTurnClient {
            events_tx: mpsc::UnboundedSender<ClientEvent>,
            prompts: Mutex<usize>,
        }

        impl AgentClient for PlanOnFirstTurnClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: None,
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-plan-turn"),
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn resume_chat(
                &self,
                external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn fork_chat(
                &self,
                source_external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(source_external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _external_chat_id: ExternalChatId,
                _submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                let tx = self.events_tx.clone();

                let turn_num = {
                    let mut count = self.prompts.lock();

                    *count += 1;

                    *count
                };

                Box::pin(async move {
                    if turn_num == 1 {
                        let _ = tx.send(ClientEvent::PlanUpdated(vec![
                            PlanStep {
                                content: "Inspect layout".to_string(),
                                status: PlanStepStatus::Completed,
                                priority: None,
                            },
                            PlanStep {
                                content: "Render chip".to_string(),
                                status: PlanStepStatus::Completed,
                                priority: None,
                            },
                        ]));
                    }

                    let _ = tx.send(ClientEvent::AssistantTextDelta {
                        delta: format!("Reply {turn_num}"),
                    });

                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                })
            }

            fn cancel_turn(
                &self,
                _external_chat_id: ExternalChatId,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _external_chat_id: ExternalChatId,
                _mode_id: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _external_chat_id: ExternalChatId,
                _config_id: String,
                _value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        let dir = TempDir::new().expect("temp dir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

        let record = ChatRecord {
            chat_id: ChatId::from("chat-plan-turn"),
            workspace_id: WorkspaceId::from("ws-plan"),
            provider_id: None,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from("ext-plan-turn"),
            cwd: dir.path().to_string_lossy().to_string(),
            title: "Plan persistence test".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            pending_handoff_text: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        };

        {
            let guard = db.lock();

            guard
                .upsert_workspace(
                    &WorkspaceConfig {
                        id: WorkspaceId::from("ws-plan"),
                        name: "WS".to_string(),
                        root_path: dir.path().to_string_lossy().to_string(),
                        additional_dirs: Vec::new(),
                        trust_policy: None,
                        default_provider_id: None,
                        temporary: false,
                        created_at_ms: 1,
                        updated_at_ms: 1,
                    },
                    None,
                )
                .expect("upsert workspace");

            guard.upsert_chat(&record).expect("upsert chat");
        }

        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let client: SharedAgentClient = Arc::new(PlanOnFirstTurnClient {
            events_tx,
            prompts: Mutex::new(0),
        });

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db: Arc::clone(&db),
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        active
            .submit_prompt("Turn 1".to_string(), Vec::new(), Vec::new())
            .expect("submit turn 1");

        for _ in 0..50 {
            if active.phase() == ChatPhase::Ready {
                break;
            }

            sleep(Duration::from_millis(10)).await;
        }

        let (snap1, _) = active.attach(None);

        assert_eq!(snap1.slots.plan.len(), 2);

        let turn1_status = snap1
            .items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::TurnStatus(status) if status.turn == 1 => Some(status),
                _ => None,
            })
            .expect("turn 1 status");

        assert_eq!(
            turn1_status.plan.as_ref().map(Vec::len),
            Some(2),
            "Turn 1 TurnStatusItem must snapshot completed plan steps"
        );

        active
            .submit_prompt("Turn 2".to_string(), Vec::new(), Vec::new())
            .expect("submit turn 2");

        for _ in 0..50 {
            if active.phase() == ChatPhase::Ready {
                break;
            }

            sleep(Duration::from_millis(10)).await;
        }

        let (snap2, _) = active.attach(None);

        assert!(
            snap2.slots.plan.is_empty(),
            "starting Turn 2 without a new plan must clear slots.plan"
        );

        let turn1_after = snap2
            .items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::TurnStatus(status) if status.turn == 1 => Some(status),
                _ => None,
            })
            .expect("turn 1 status after turn 2");

        let turn2_after = snap2
            .items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::TurnStatus(status) if status.turn == 2 => Some(status),
                _ => None,
            })
            .expect("turn 2 status");

        assert_eq!(turn1_after.plan.as_ref().map(Vec::len), Some(2));
        assert!(turn2_after.plan.is_none());
    }

    #[tokio::test]
    async fn completed_turn_promotes_trailing_in_progress_plan_step_in_slot_and_snapshot() {
        struct TrailingInProgressPlanClient {
            events_tx: mpsc::UnboundedSender<ClientEvent>,
            prompts: Mutex<u32>,
        }

        impl AgentClient for TrailingInProgressPlanClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: None,
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-plan-trailing"),
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn resume_chat(
                &self,
                external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn fork_chat(
                &self,
                source_external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(source_external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _external_chat_id: ExternalChatId,
                _submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                let tx = self.events_tx.clone();

                let turn_num = {
                    let mut count = self.prompts.lock();

                    *count += 1;

                    *count
                };

                Box::pin(async move {
                    match turn_num {
                        1 => {
                            let _ = tx.send(ClientEvent::PlanUpdated(vec![
                                PlanStep {
                                    content: "Rename worker".to_string(),
                                    status: PlanStepStatus::Completed,
                                    priority: None,
                                },
                                PlanStep {
                                    content: "Fix CI token permissions".to_string(),
                                    status: PlanStepStatus::InProgress,
                                    priority: None,
                                },
                            ]));

                            let _ = tx.send(ClientEvent::AssistantTextDelta {
                                delta: "All done.".to_string(),
                            });

                            Ok(PromptOutcome {
                                stop_reason: PromptStopReason::EndTurn,
                                usage: None,
                            })
                        }
                        2 => {
                            let _ = tx.send(ClientEvent::PlanUpdated(vec![
                                PlanStep {
                                    content: "Step 1".to_string(),
                                    status: PlanStepStatus::Completed,
                                    priority: None,
                                },
                                PlanStep {
                                    content: "Step 2".to_string(),
                                    status: PlanStepStatus::InProgress,
                                    priority: None,
                                },
                                PlanStep {
                                    content: "Step 3".to_string(),
                                    status: PlanStepStatus::Pending,
                                    priority: None,
                                },
                            ]));

                            let _ = tx.send(ClientEvent::AssistantTextDelta {
                                delta: "Need confirmation before step 3.".to_string(),
                            });

                            Ok(PromptOutcome {
                                stop_reason: PromptStopReason::EndTurn,
                                usage: None,
                            })
                        }
                        _ => {
                            let _ = tx.send(ClientEvent::PlanUpdated(vec![
                                PlanStep {
                                    content: "Step A".to_string(),
                                    status: PlanStepStatus::Completed,
                                    priority: None,
                                },
                                PlanStep {
                                    content: "Step B".to_string(),
                                    status: PlanStepStatus::InProgress,
                                    priority: None,
                                },
                            ]));

                            Ok(PromptOutcome {
                                stop_reason: PromptStopReason::Cancelled,
                                usage: None,
                            })
                        }
                    }
                })
            }

            fn cancel_turn(
                &self,
                _external_chat_id: ExternalChatId,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _external_chat_id: ExternalChatId,
                _mode_id: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _external_chat_id: ExternalChatId,
                _option_id: String,
                _value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        let dir = TempDir::new().expect("temp dir");

        let db = Arc::new(Mutex::new(
            SqliteDatabase::open_in_memory().expect("open db"),
        ));

        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let chat_id = ChatId::from("chat-plan-trailing-settle");

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: WorkspaceId::from("ws-plan-trailing"),
            provider_id: None,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from("ext-plan-trailing"),
            cwd: dir.path().to_string_lossy().to_string(),
            title: "Trailing Plan".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        };

        {
            let guard = db.lock();

            guard
                .upsert_workspace(
                    &WorkspaceConfig {
                        id: WorkspaceId::from("ws-plan-trailing"),
                        name: "WS".to_string(),
                        root_path: dir.path().to_string_lossy().to_string(),
                        additional_dirs: Vec::new(),
                        trust_policy: None,
                        default_provider_id: None,
                        temporary: false,
                        created_at_ms: 1,
                        updated_at_ms: 1,
                    },
                    None,
                )
                .expect("upsert workspace");

            guard.upsert_chat(&record).expect("upsert chat");
        }

        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let client: SharedAgentClient = Arc::new(TrailingInProgressPlanClient {
            events_tx,
            prompts: Mutex::new(0),
        });

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig::default(),
            db: Arc::clone(&db),
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        // Turn 1: completed with trailing InProgress and no Pending -> promoted to Completed.
        active
            .submit_prompt("Turn 1".to_string(), Vec::new(), Vec::new())
            .expect("submit turn 1");

        for _ in 0..50 {
            if active.phase() == ChatPhase::Ready {
                break;
            }

            sleep(Duration::from_millis(10)).await;
        }

        let (snap1, _) = active.attach(None);

        assert!(
            snap1
                .slots
                .plan
                .iter()
                .all(|step| step.status == PlanStepStatus::Completed),
            "slots.plan must promote trailing InProgress steps on normal completion"
        );

        let turn1_status = snap1
            .items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::TurnStatus(status) if status.turn == 1 => Some(status),
                _ => None,
            })
            .expect("turn 1 status");

        assert!(
            turn1_status
                .plan
                .as_ref()
                .expect("turn 1 plan")
                .iter()
                .all(|step| step.status == PlanStepStatus::Completed),
            "TurnStatusItem.plan must snapshot all steps as Completed"
        );

        // Turn 2: completed with a remaining Pending step -> InProgress stays untouched.
        active
            .submit_prompt("Turn 2".to_string(), Vec::new(), Vec::new())
            .expect("submit turn 2");

        for _ in 0..50 {
            if active.phase() == ChatPhase::Ready {
                break;
            }

            sleep(Duration::from_millis(10)).await;
        }

        let (snap2, _) = active.attach(None);

        let turn2_status = snap2
            .items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::TurnStatus(status) if status.turn == 2 => Some(status),
                _ => None,
            })
            .expect("turn 2 status");

        let turn2_plan = turn2_status.plan.as_ref().expect("turn 2 plan");

        assert_eq!(turn2_plan[1].status, PlanStepStatus::InProgress);
        assert_eq!(turn2_plan[2].status, PlanStepStatus::Pending);

        // Turn 3: cancelled with trailing InProgress -> InProgress stays untouched.
        active
            .submit_prompt("Turn 3".to_string(), Vec::new(), Vec::new())
            .expect("submit turn 3");

        for _ in 0..50 {
            if active.phase() == ChatPhase::Ready {
                break;
            }

            sleep(Duration::from_millis(10)).await;
        }

        let (snap3, _) = active.attach(None);

        let turn3_status = snap3
            .items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::TurnStatus(status) if status.turn == 3 => Some(status),
                _ => None,
            })
            .expect("turn 3 status");

        let turn3_plan = turn3_status.plan.as_ref().expect("turn 3 plan");

        assert_eq!(turn3_status.status, TurnOutcome::Cancelled);
        assert_eq!(turn3_plan[1].status, PlanStepStatus::InProgress);
    }

    #[tokio::test]
    async fn sync_provider_updates_identity_and_model_switch_serializes_before_turn() {
        struct DelayedModelClient {
            active_model: Arc<Mutex<String>>,
            prompt_models_seen: Arc<Mutex<Vec<String>>>,
            model_switch_release: Arc<Notify>,
            model_switch_entered: Arc<Notify>,
        }

        impl AgentClient for DelayedModelClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: None,
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-sync"),
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id: id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn resume_chat(
                &self,
                id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id: id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn fork_chat(
                &self,
                source_external_chat_id: ExternalChatId,
                cwd: String,
                additional_dirs: Vec<String>,
                mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                self.load_chat(source_external_chat_id, cwd, additional_dirs, mcp_servers)
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _id: ExternalChatId,
                _submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                let model_now = self.active_model.lock().clone();

                self.prompt_models_seen.lock().push(model_now);

                Box::pin(async {
                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                })
            }

            fn cancel_turn(&self, _id: ExternalChatId) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _id: ExternalChatId,
                _mode: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _id: ExternalChatId,
                config_id: String,
                value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                let active_model = Arc::clone(&self.active_model);
                let release = Arc::clone(&self.model_switch_release);
                let entered = Arc::clone(&self.model_switch_entered);

                Box::pin(async move {
                    if config_id == "model" {
                        entered.notify_one();
                        release.notified().await;

                        *active_model.lock() = value.clone();
                    }

                    Ok(vec![ChatConfigOption {
                        id: "model".to_string(),
                        name: "Model".to_string(),
                        category: Some("model".to_string()),
                        description: None,
                        option_type: ChatConfigOptionType::Select,
                        current_value: active_model.lock().clone(),
                        options: vec![
                            ConfigSelectOption {
                                value: "old-model".to_string(),
                                name: "Old Model".to_string(),
                                description: None,
                                is_custom: None,
                                is_favorite: None,
                            },
                            ConfigSelectOption {
                                value: "new-model".to_string(),
                                name: "New Model".to_string(),
                                description: None,
                                is_custom: None,
                                is_favorite: None,
                            },
                        ],
                    }])
                })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        let dir = tempfile::tempdir().expect("temp dir");
        let db = Arc::new(Mutex::new(SqliteDatabase::open_in_memory().expect("db")));
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
        let memory = Arc::new(Mutex::new(ModelThoughtLevelMemory::new()));

        let ws_id = WorkspaceId::from("ws-sync-test");
        let chat_id = ChatId::from("chat-sync-test");

        let record = ChatRecord {
            chat_id: chat_id.clone(),
            workspace_id: ws_id.clone(),
            external_chat_id: ExternalChatId::from("local-1"),
            provider_id: None,
            provider_kind: ProviderKind::Antigravity,
            title: String::new(),
            custom_title: None,
            cwd: dir.path().to_string_lossy().to_string(),
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            usage: None,
            plan: Vec::new(),
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        };

        {
            let guard = db.lock();

            guard
                .upsert_workspace(
                    &WorkspaceConfig {
                        id: ws_id.clone(),
                        name: "Test".to_string(),
                        root_path: dir.path().to_string_lossy().to_string(),
                        additional_dirs: Vec::new(),
                        trust_policy: None,
                        default_provider_id: None,
                        temporary: false,
                        created_at_ms: 1,
                        updated_at_ms: 1,
                    },
                    None,
                )
                .expect("ws");

            guard.upsert_chat(&record).expect("chat");
        }

        // Open dormant ActiveChat initially associated with antigravity.
        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots::default(),
            capabilities: ClientCapabilities::default(),
            client: None,
            events_rx: None,
            publisher_config: ViewPublisherConfig::default(),
            db: Arc::clone(&db),
            blobs,
            thought_level_memory: Some(Arc::clone(&memory)),
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        // Switch provider on dormant chat before attaching Codex client.
        active.sync_provider(
            ProviderId::from("codex-custom"),
            ProviderKind::Codex,
            Some(Arc::clone(&memory)),
        );

        assert_eq!(active.core.lock().provider_id.as_str(), "codex-custom");
        assert_eq!(active.core.lock().provider_kind, ProviderKind::Codex);

        let active_model = Arc::new(Mutex::new("old-model".to_string()));
        let prompt_models_seen = Arc::new(Mutex::new(Vec::new()));
        let model_switch_release = Arc::new(Notify::new());
        let model_switch_entered = Arc::new(Notify::new());

        let (_events_tx, events_rx) = mpsc::unbounded_channel();

        let client: SharedAgentClient = Arc::new(DelayedModelClient {
            active_model: Arc::clone(&active_model),
            prompt_models_seen: Arc::clone(&prompt_models_seen),
            model_switch_release: Arc::clone(&model_switch_release),
            model_switch_entered: Arc::clone(&model_switch_entered),
        });

        active.attach_client(
            ExternalChatId::from("ext-sync"),
            ClientCapabilities::default(),
            client,
            events_rx,
        );

        // Start a slow model switch and immediately submit a prompt before it finishes.
        let active_for_switch = Arc::clone(&active);

        let switch_task = tokio::spawn(async move {
            active_for_switch
                .set_config_option("model".to_string(), "new-model".to_string())
                .await
                .expect("switch model");
        });

        model_switch_entered.notified().await;

        active
            .submit_prompt(
                "Hello after model switch".to_string(),
                Vec::new(),
                Vec::new(),
            )
            .expect("submit prompt");

        // Let the turn task reach the config_mutation_lock barrier, then release the switch.
        sleep(Duration::from_millis(20)).await;

        assert!(
            prompt_models_seen.lock().is_empty(),
            "turn must wait for in-flight model switch instead of sending with old model"
        );

        model_switch_release.notify_one();
        switch_task.await.expect("switch task done");

        for _ in 0..50 {
            if !prompt_models_seen.lock().is_empty() && active.phase() == ChatPhase::Ready {
                break;
            }

            sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            prompt_models_seen.lock().as_slice(),
            &["new-model".to_string()],
            "prompt sent immediately after switching model must execute with new-model"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_subagent_history_load_releases_in_flight_slot_and_non_tokio_submit_uses_stored_handle()
     {
        use std::future::pending;
        use std::sync::atomic::AtomicUsize;
        use std::thread;

        use nmd_protocol::chat::ChatBackendMeta;
        use nmd_protocol::workspace::{ChatKind, ChatLifecycle};
        use tokio::sync::Notify;

        use crate::agent_client::LoadedSubagentHistory;

        struct CancellableHistoryClient {
            load_calls: Arc<AtomicUsize>,
            first_call_entered: Arc<Notify>,
            prompts_received: Arc<Mutex<Vec<String>>>,
        }

        impl AgentClient for CancellableHistoryClient {
            fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
                Box::pin(async {
                    Ok(InitializeOutcome {
                        agent_name: Some("Mock".to_string()),
                        agent_version: None,
                        capabilities: ClientCapabilities::default(),
                    })
                })
            }

            fn start_chat(
                &self,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async {
                    Ok(ChatSessionStart {
                        external_chat_id: ExternalChatId::from("ext-guard"),
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn load_chat(
                &self,
                external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn resume_chat(
                &self,
                external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async move {
                    Ok(ChatSessionStart {
                        external_chat_id,
                        config_options: Vec::new(),
                        commands: Vec::new(),
                    })
                })
            }

            fn fork_chat(
                &self,
                _source_external_chat_id: ExternalChatId,
                _cwd: String,
                _additional_dirs: Vec<String>,
                _mcp_servers: Vec<McpServerConfig>,
            ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
                Box::pin(async { Err(RuntimeError::invalid_request("unused")) })
            }

            fn list_chats(
                &self,
                _cwd: Option<String>,
            ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn send_prompt(
                &self,
                _external_chat_id: ExternalChatId,
                submission: PromptSubmission,
            ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
                self.prompts_received.lock().push(submission.text);

                Box::pin(async {
                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                })
            }

            fn cancel_turn(
                &self,
                _external_chat_id: ExternalChatId,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_mode(
                &self,
                _external_chat_id: ExternalChatId,
                _mode_id: String,
            ) -> BoxFuture<'_, Result<(), RuntimeError>> {
                Box::pin(async { Ok(()) })
            }

            fn set_config_option(
                &self,
                _external_chat_id: ExternalChatId,
                _config_id: String,
                _value: String,
            ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
                Box::pin(async { Ok(Vec::new()) })
            }

            fn load_subagent_history(
                &self,
                _external_chat_id: ExternalChatId,
                _subagent_id: SubagentId,
            ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, RuntimeError>> {
                let call_idx = self.load_calls.fetch_add(1, Ordering::SeqCst);
                let entered = Arc::clone(&self.first_call_entered);

                Box::pin(async move {
                    if call_idx == 0 {
                        entered.notify_one();

                        pending::<()>().await;
                    }

                    Ok(Some(LoadedSubagentHistory {
                        events: vec![TranscriptEvent::AssistantTextDelta(
                            "recovered history".to_string(),
                        )],
                        summary_patch: None,
                        refresh_on_reopen: false,
                    }))
                })
            }

            fn close(&self) -> BoxFuture<'_, ()> {
                Box::pin(async {})
            }
        }

        let dir = TempDir::new().expect("temp dir");

        let db = Arc::new(Mutex::new(
            SqliteDatabase::open_in_memory().expect("in-memory sqlite"),
        ));

        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));

        let record = ChatRecord {
            chat_id: ChatId::from("chat-phase0-guards"),
            workspace_id: WorkspaceId::from("ws-phase0"),
            provider_id: Some(ProviderId::from("claude")),
            provider_kind: ProviderKind::Claude,
            external_chat_id: ExternalChatId::from("ext-guard"),
            cwd: dir.path().to_string_lossy().to_string(),
            title: "Phase 0 Guards".to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            hibernated: false,
            chat_kind: ChatKind::Main,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            pending_handoff_text: None,
            tab_order: 0,
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            plan: Vec::new(),
            usage: None,
            backend_meta: ChatBackendMeta::default(),
            created_at_ms: 1,
            updated_at_ms: 1,
            archived_at_ms: None,
        };

        let load_calls = Arc::new(AtomicUsize::new(0));
        let first_call_entered = Arc::new(Notify::new());
        let prompts_received = Arc::new(Mutex::new(Vec::new()));

        let client: SharedAgentClient = Arc::new(CancellableHistoryClient {
            load_calls: Arc::clone(&load_calls),
            first_call_entered: Arc::clone(&first_call_entered),
            prompts_received: Arc::clone(&prompts_received),
        });

        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let active = ActiveChat::open(ActiveChatInit {
            record,
            initial_items: Vec::new(),
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: Some(client),
            events_rx: Some(events_rx),
            publisher_config: ViewPublisherConfig {
                coalesce_ms: 0,
                ..ViewPublisherConfig::default()
            },
            db,
            blobs,
            thought_level_memory: None,
            mcp_approvals: None,
            auto_allow_mcp_in_auto_mode: false,
        });

        // Register a subagent via event so apply_loaded_history has a target entry.
        let sub_id = SubagentId::from("sub-cancel-test");

        let mut delta = SubagentDelta::new(sub_id.clone());

        delta.label = Some("Worker".to_string());
        delta.status = Some(SubagentStatus::Completed);
        delta.has_transcript = Some(true);

        let _ = events_tx.send(ClientEvent::SubagentUpserted(delta));

        active.drain_pending_events().await;

        // 1. Start and cancel the first history load mid-await.
        let active_first = Arc::clone(&active);
        let sub_first = sub_id.clone();

        let task = tokio::spawn(async move {
            let _ = active_first
                .load_subagent_history_if_needed(sub_first)
                .await;
        });

        first_call_entered.notified().await;
        task.abort();

        let _ = task.await;

        // 2. Subsequent load must NOT be permanently blocked by the cancelled load.
        let snap = active
            .load_subagent_history_if_needed(sub_id)
            .await
            .expect("second load must succeed after first was cancelled");

        assert_eq!(load_calls.load(Ordering::SeqCst), 2);
        assert!(!snap.view.items.is_empty());

        // 3. Submitting a prompt from a non-Tokio OS thread must use stored tokio_handle without panicking.
        let active_off_thread = Arc::clone(&active);

        let submit_result = thread::spawn(move || {
            active_off_thread.submit_prompt("from ui thread".to_string(), Vec::new(), Vec::new())
        })
        .join()
        .expect("non-tokio thread must not panic");

        assert!(submit_result.is_ok());

        for _ in 0..50 {
            if !prompts_received.lock().is_empty() && active.phase() == ChatPhase::Ready {
                break;
            }

            sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            prompts_received.lock().as_slice(),
            &["from ui thread".to_string()]
        );
    }
}
