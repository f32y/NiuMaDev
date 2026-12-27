//! Unit and async integration tests for `ActiveChat`.

mod background_and_subagents;
mod domain_events;
mod permissions_and_artifacts;
mod queue_and_questions;
mod turn_and_streaming;

use std::time::Duration;

use nmd_agent_core::harness::{HarnessCapabilities, HarnessRegistry, MockHarness};
use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{
    BackgroundTaskStatus, BackgroundTaskType, ChatBackendMeta, McpPermissionTarget,
    PermissionOption, PermissionOptionType, PermissionPrompt, PlanStep, PlanStepStatus,
    QuestionField, QuestionFieldType, QuestionPrompt, QuestionPromptDeliveryMode,
    QuestionPromptSource, ToolCallType, UserMessageItem, ViewOp, ViewSlotPatch,
};
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::records::WorkspaceConfig;
use tempfile::TempDir;
use tokio::sync::broadcast;
use tokio::time::sleep;

use super::*;
use crate::agent_client::{
    ClientSessionPolicy, PromptOutcome, PromptStopReason, TranscriptEvent, TurnCheckpointType,
};
use crate::host_events::HostEventBus;
use crate::test_support::{ScriptedAgentClient, ScriptedAgentHandle, TurnScript};

pub(super) fn test_workspace(id: &str, name: &str, root_path: String) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: name.to_string(),
        root_path,
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 0,
        updated_at_ms: 0,
    }
}

pub(super) fn test_chat_record(
    chat_id: &str,
    workspace_id: &str,
    provider_kind: ProviderType,
    external_chat_id: &str,
    cwd: String,
    title: &str,
) -> ChatRecord {
    ChatRecord {
        chat_id: ChatId::from(chat_id),
        workspace_id: WorkspaceId::from(workspace_id),
        provider_id: None,
        provider_type: provider_kind,
        external_chat_id: ExternalChatId::from(external_chat_id),
        cwd,
        title: title.to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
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
        last_activity_at_ms: None,
        archived_at_ms: None,
    }
}

pub(super) struct ActiveChatHarness {
    pub(super) dir: TempDir,
    pub(super) db: Database,
    pub(super) blobs: Arc<BlobStore>,
    pub(super) workspace: WorkspaceConfig,
    pub(super) record: ChatRecord,
    pub(super) seed_items: Vec<TranscriptItem>,
    pub(super) initial_window: Option<InitialTranscriptWindow>,
    pub(super) initial_slots: ViewSlots,
    pub(super) capabilities: ClientCapabilities,
    pub(super) client: Option<SharedAgentClient>,
    pub(super) events_rx: Option<mpsc::UnboundedReceiver<ClientEvent>>,
    pub(super) publisher_config: ViewPublisherConfig,
    pub(super) thought_level_memory: Option<Arc<Mutex<ModelThoughtLevelMemory>>>,
    pub(super) mcp_approvals: Option<Arc<Mutex<McpApprovalStore>>>,
    pub(super) prompt_injector: Option<Arc<dyn PromptInjector>>,
    pub(super) host_events: Option<HostEventBus>,
    pub(super) harnesses: Arc<HarnessRegistry>,
    seed_db: bool,
}

impl ActiveChatHarness {
    pub(super) fn new(chat_id: &str, ws_id: &str, provider: ProviderType) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
        let root = dir.path().to_string_lossy().to_string();
        let workspace = test_workspace(ws_id, "Test WS", root.clone());

        let record = test_chat_record(
            chat_id,
            ws_id,
            provider,
            &format!("ext-{chat_id}"),
            root,
            chat_id,
        );

        Self {
            dir,
            db,
            blobs,
            workspace,
            record,
            seed_items: Vec::new(),
            initial_window: None,
            initial_slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
            capabilities: ClientCapabilities::default(),
            client: None,
            events_rx: None,
            publisher_config: ViewPublisherConfig::default(),
            thought_level_memory: None,
            mcp_approvals: None,
            prompt_injector: None,
            host_events: None,
            harnesses: MockHarness::registry_with_default_profiles(),
            seed_db: true,
        }
    }

    pub(super) fn with_disk_db(mut self) -> Self {
        self.db = Database::open(self.dir.path().join("db.sqlite")).expect("open disk db");
        self
    }

    pub(super) fn without_seed(mut self) -> Self {
        self.seed_db = false;
        self
    }

    pub(super) fn with_provider_id(mut self, id: &str) -> Self {
        self.record.provider_id = Some(ProviderId::from(id));
        self
    }

    pub(super) fn with_harnesses(mut self, harnesses: Arc<HarnessRegistry>) -> Self {
        self.harnesses = harnesses;
        self
    }

    pub(super) fn with_title(mut self, title: &str) -> Self {
        self.record.title = title.to_string();
        self
    }

    pub(super) fn with_last_mode(mut self, mode: &str) -> Self {
        self.record.last_mode_id = Some(mode.to_string());
        self
    }

    pub(super) fn with_initial_items(mut self, items: Vec<TranscriptItem>) -> Self {
        self.seed_items = items;
        self.initial_window = None;
        self
    }

    pub(super) fn with_persisted_tail(
        mut self,
        all_items: Vec<TranscriptItem>,
        first_seq: usize,
    ) -> Self {
        let total_items = all_items.len();
        let tail_items = all_items[first_seq..].to_vec();
        self.seed_items = all_items;

        self.initial_window = Some(InitialTranscriptWindow::PersistedTail {
            first_seq,
            total_items,
            items: tail_items,
        });

        self
    }

    pub(super) fn with_capabilities(mut self, capabilities: ClientCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub(super) fn with_initial_slots(mut self, slots: ViewSlots) -> Self {
        self.initial_slots = slots;
        self
    }

    pub(super) fn with_client(
        mut self,
        client: SharedAgentClient,
        events_rx: mpsc::UnboundedReceiver<ClientEvent>,
    ) -> Self {
        self.client = Some(client);
        self.events_rx = Some(events_rx);
        self
    }

    pub(super) fn with_events_rx(
        mut self,
        events_rx: mpsc::UnboundedReceiver<ClientEvent>,
    ) -> Self {
        self.events_rx = Some(events_rx);
        self
    }

    pub(super) fn with_coalesce_ms(mut self, coalesce_ms: u64) -> Self {
        self.publisher_config.coalesce_ms = coalesce_ms;
        self
    }

    pub(super) fn with_thought_level_memory(
        mut self,
        memory: Arc<Mutex<ModelThoughtLevelMemory>>,
    ) -> Self {
        self.thought_level_memory = Some(memory);
        self
    }

    pub(super) fn with_mcp_approvals(mut self, approvals: Arc<Mutex<McpApprovalStore>>) -> Self {
        self.mcp_approvals = Some(approvals);
        self
    }

    pub(super) fn with_prompt_injector(mut self, injector: Arc<dyn PromptInjector>) -> Self {
        self.prompt_injector = Some(injector);
        self
    }

    pub(super) fn with_host_events(mut self, host_events: HostEventBus) -> Self {
        self.host_events = Some(host_events);
        self
    }

    pub(super) fn with_session_policy(mut self, policy: ClientSessionPolicy) -> Self {
        let ty = self.record.provider_type;

        let harness = MockHarness::new(ty).with_capabilities(HarnessCapabilities {
            default_session_policy: policy,
            ..HarnessCapabilities::default()
        });
        self.harnesses = Arc::new(HarnessRegistry::from_harnesses(vec![Arc::new(harness)]));

        self
    }

    async fn seed_if_enabled(&self) {
        if !self.seed_db {
            return;
        }

        let ws = self.workspace.clone();
        let rec = self.record.clone();
        let chat_id = rec.chat_id.clone();
        let items = self.seed_items.clone();

        self.db
            .write(move |db| {
                db.upsert_workspace(&ws, None)?;
                db.upsert_chat(&rec)?;
                if !items.is_empty() {
                    db.replace_transcript(&chat_id, &items)?;
                }
                Ok(())
            })
            .await
            .expect("seed active chat harness");
    }

    fn into_init(
        self,
    ) -> (
        TempDir,
        Database,
        Arc<BlobStore>,
        WorkspaceConfig,
        ActiveChatInit,
    ) {
        let initial_window = match self.initial_window {
            Some(window) => window,
            None if self.seed_items.is_empty() => InitialTranscriptWindow::Empty,
            None if self.seed_db => InitialTranscriptWindow::PersistedComplete(self.seed_items),
            None => InitialTranscriptWindow::CompleteUnpersisted(self.seed_items),
        };

        let init = ActiveChatInit {
            record: self.record,
            initial_window,
            initial_slots: self.initial_slots,
            capabilities: self.capabilities,
            client: self.client,
            events_rx: self.events_rx,
            publisher_config: self.publisher_config,
            db: self.db.clone(),
            blobs: Arc::clone(&self.blobs),
            thought_level_memory: self.thought_level_memory,
            mcp_approvals: self.mcp_approvals,
            auto_allow_mcp_in_auto_mode: false,
            prompt_injector: self.prompt_injector,
            host_events: self.host_events,
            harnesses: self.harnesses,
        };

        (self.dir, self.db, self.blobs, self.workspace, init)
    }

    pub(super) async fn open(self) -> OpenedChat {
        self.seed_if_enabled().await;
        let (dir, db, blobs, workspace, init) = self.into_init();
        let active = ActiveChat::open(init).await;

        OpenedChat {
            _dir: dir,
            db,
            blobs,
            workspace,
            active,
        }
    }

    pub(super) async fn open_empty(self) -> OpenedChat {
        self.seed_if_enabled().await;
        let (dir, db, blobs, workspace, init) = self.into_init();
        let active = ActiveChat::open_empty(init);

        OpenedChat {
            _dir: dir,
            db,
            blobs,
            workspace,
            active,
        }
    }
}

pub(super) struct OpenedChat {
    _dir: TempDir,
    pub(super) db: Database,
    pub(super) blobs: Arc<BlobStore>,
    pub(super) workspace: WorkspaceConfig,
    pub(super) active: Arc<ActiveChat>,
}

pub(super) async fn wait_phase(active: &ActiveChat, target: ChatPhase) {
    for _ in 0..80 {
        if active.phase() == target {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }

    panic!(
        "timed out waiting for phase {target:?}, got {:?}",
        active.phase()
    );
}

pub(super) async fn recv_phase_patch(
    patches: &mut broadcast::Receiver<ChatPatch>,
    target: ChatPhase,
) {
    loop {
        let patch = patches.recv().await.expect("receive chat patch");

        if patch.ops.iter().any(|op| {
            matches!(
                op,
                ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Phase(phase),
                } if *phase == target
            )
        }) {
            return;
        }
    }
}

pub(super) fn bg_task(
    task_id: &str,
    label: &str,
    cmd: &str,
    status: BackgroundTaskStatus,
    is_daemon: bool,
) -> BackgroundTask {
    let completed = status != BackgroundTaskStatus::Running;

    BackgroundTask {
        task_id: BackgroundTaskId::from(task_id),
        group_id: "default".to_string(),
        turn: 1,
        task_type: BackgroundTaskType::Command,
        label: label.to_string(),
        command: Some(cmd.to_string()),
        status,
        started_at_ms: now_ms(),
        settled_at_ms: completed.then(now_ms),
        duration_ms: completed.then_some(100),
        exit_code: completed.then_some(0),
        can_stop: Some(false),
        has_output: Some(false),
        is_daemon: Some(is_daemon),
        ..BackgroundTask::default()
    }
}

pub(super) fn perm_prompt(
    req_id: &str,
    title: &str,
    mcp_target: Option<McpPermissionTarget>,
    include_driver_always: bool,
) -> PermissionPrompt {
    let mut options = vec![PermissionOption {
        option_id: "allow".to_string(),
        name: "Allow".to_string(),
        option_type: PermissionOptionType::AllowOnce,
        warning: None,
    }];

    if include_driver_always {
        options.push(PermissionOption {
            option_id: "driver_always".to_string(),
            name: "Driver Always".to_string(),
            option_type: PermissionOptionType::AllowAlways,
            warning: None,
        });
    }

    options.push(PermissionOption {
        option_id: "deny".to_string(),
        name: "Deny".to_string(),
        option_type: PermissionOptionType::RejectOnce,
        warning: None,
    });

    PermissionPrompt {
        permission_request_id: req_id.to_string(),
        tool_call_id: ToolCallId::from(format!("tc-{req_id}")),
        title: title.to_string(),
        tool_type: ToolCallType::Execute,
        is_question: false,
        raw_input_preview: None,
        options,
        subagent_id: None,
        subagent_label: None,
        mcp_target,
    }
}

pub(super) fn question_field(
    id: &str,
    prompt: &str,
    input_type: QuestionFieldType,
    required: bool,
) -> QuestionField {
    QuestionField {
        id: id.into(),
        header: None,
        prompt: prompt.into(),
        input_type,
        options: Vec::new(),
        required,
        allow_other: false,
        other_field_id: None,
        other_placeholder: None,
        default_value: None,
        min_length: None,
        min_items: None,
        max_items: None,
    }
}

pub(super) fn async_question_prompt(msg_id: &str, questions: Vec<QuestionField>) -> QuestionPrompt {
    QuestionPrompt {
        question_request_id: format!("async-msg:{msg_id}"),
        source: QuestionPromptSource::AsyncMessage,
        delivery_mode: QuestionPromptDeliveryMode::Async,
        source_message_id: Some(msg_id.into()),
        tool_call_id: None,
        message: None,
        questions,
        subagent_id: None,
        subagent_label: None,
    }
}

pub(super) fn plan_step(content: &str, status: PlanStepStatus) -> PlanStep {
    PlanStep {
        content: content.to_string(),
        status,
        priority: None,
    }
}

pub(super) fn user_msg_item(id: &str, turn: u32, text: &str, created_at_ms: u64) -> TranscriptItem {
    TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        attachments: Vec::new(),
        references: None,
        async_question_replies: None,
        created_at_ms,
    }))
}

pub(super) fn immediate_reply_client() -> (
    SharedAgentClient,
    mpsc::UnboundedReceiver<ClientEvent>,
    ScriptedAgentHandle,
) {
    let (client, rx, handle) = ScriptedAgentClient::builder()
        .default_turn(|submission| {
            TurnScript::EmitAndFinish(
                vec![
                    ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(format!(
                        "Reply: {}",
                        submission.text
                    ))),
                    ClientEvent::TurnCheckpointRecorded {
                        ty: TurnCheckpointType::AssistantMessage,
                        id: format!("ckpt-{}", submission.text),
                    },
                ],
                PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                },
            )
        })
        .build();

    (Arc::new(client) as SharedAgentClient, rx, handle)
}
