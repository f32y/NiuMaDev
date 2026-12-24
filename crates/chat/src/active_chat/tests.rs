//! Comprehensive unit and async integration tests for `ActiveChat`.

use std::fs;
use std::sync::mpsc as std_mpsc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{
    BackgroundTaskItem, BackgroundTaskType, ChatBackendMeta, ConfigSelectOption,
    MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID, PermissionOptionType, PlanStepStatus,
    QuestionAnswerOutcome, QuestionField, ToolCallStatus, ToolCallType, ViewOp,
};
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::records::WorkspaceConfig;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::interactions::build_question_receipt;
use super::*;
use crate::agent_client::{
    ArtifactUpsertData, BoxFuture, InlineImageSource, QuestionDecision, SubagentDelta,
    ToolCallUpdateData, TranscriptEvent, TurnCheckpointType,
};
use crate::test_support::TestAgentClient;

fn test_workspace(id: &str, name: &str, root_path: String) -> WorkspaceConfig {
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

fn test_chat_record(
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

struct ImmediateReplyClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
}

impl TestAgentClient for ImmediateReplyClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let events_tx = self.events_tx.clone();

        Box::pin(async move {
            let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                delta: format!("Reply: {}", submission.text),
            });

            let _ = events_tx.send(ClientEvent::TurnCheckpointRecorded {
                ty: TurnCheckpointType::AssistantMessage,
                id: format!("ckpt-{}", submission.text),
            });

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finish_turn_drains_enqueued_client_events_before_turn_status() {
    let dir = TempDir::new().expect("temp dir");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let client: SharedAgentClient = Arc::new(ImmediateReplyClient { events_tx });

    let record = test_chat_record(
        "chat-drain",
        "ws-drain",
        ProviderType::Codex,
        "ext-drain",
        dir.path().to_string_lossy().to_string(),
        "Drain test",
    );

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
        prompt_injector: None,
    })
    .await;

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
    const TINY_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";
    const TINY_GIF_B64: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

    struct InlineImageMockClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
    }

    impl TestAgentClient for InlineImageMockClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();

            Box::pin(async move {
                let tool_id = ToolCallId::from("tc-shot-1");

                let _ = tx.send(ClientEvent::ToolCallStarted {
                    tool_call_id: tool_id.clone(),
                    name: "screenshot".to_string(),
                    title: "Take screenshot".to_string(),
                    tool_kind: ToolCallType::Read,
                    status: ToolCallStatus::InProgress,
                    locations: Vec::new(),
                    input_text: None,
                });

                let _ = tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                    tool_call_id: tool_id,
                    name: Some("screenshot".to_string()),
                    status: Some(ToolCallStatus::Completed),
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
                            base64_data: BASE64_STANDARD.encode(b"<svg><script>x</script></svg>"),
                        },
                    ],
                    ..ToolCallUpdateData::default()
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
    }

    let dir = TempDir::new().expect("temp dir");
    let gif_bytes = BASE64_STANDARD.decode(TINY_GIF_B64).expect("decode gif");

    fs::write(dir.path().join("local_shot.gif"), &gif_bytes).expect("write local gif");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let client: SharedAgentClient = Arc::new(InlineImageMockClient { events_tx });
    let chat_id = ChatId::from("chat-inline-images");

    let record = test_chat_record(
        chat_id.as_str(),
        "ws-img",
        ProviderType::Claude,
        "ext-img",
        dir.path().to_string_lossy().to_string(),
        "Inline images",
    );

    let workspace = test_workspace(
        "ws-img",
        "Img Workspace",
        dir.path().to_string_lossy().to_string(),
    );

    let record_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&workspace, Some(0))?;

        db.upsert_chat(&record_seed)
    })
    .await
    .expect("seed workspace and chat");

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
        db: db.clone(),
        blobs: Arc::clone(&blobs),
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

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
    let chat_id_read = chat_id.clone();

    let reloaded = db
        .read(move |db| db.get_transcript_tail(&chat_id_read, 32))
        .await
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

    impl TestAgentClient for ImmediateErrorClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            Box::pin(async { Err(ChatError::internal("network unreachable")) })
        }
    }

    let dir = TempDir::new().expect("temp dir");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
    let (_events_tx, events_rx) = mpsc::unbounded_channel();
    let client: SharedAgentClient = Arc::new(ImmediateErrorClient);
    let prior_ended_at_ms = 1_700_000_123_456u64;

    let record = test_chat_record(
        "chat-activity",
        "ws-activity",
        ProviderType::Claude,
        "ext-activity",
        dir.path().to_string_lossy().to_string(),
        "Activity test",
    );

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
        prompt_injector: None,
    })
    .await;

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

impl TestAgentClient for BackgroundTurnClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let events_tx = self.events_tx.clone();
        let is_daemon = self.is_daemon;
        let task_id = self.task_id.clone();

        Box::pin(async move {
            let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
                task_id: BackgroundTaskId::from(task_id),
                group_id: "default".to_string(),
                turn: 1,
                task_type: BackgroundTaskType::Command,
                label: "cargo test".to_string(),
                command: Some("cargo test".to_string()),
                status: BackgroundTaskStatus::Running,
                started_at_ms: now_ms(),
                can_stop: Some(false),
                has_output: Some(false),
                is_daemon: Some(is_daemon),
                ..BackgroundTask::default()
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
}

#[tokio::test]
async fn background_task_keeps_phase_prompting_until_reactive_followup_settles() {
    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let client: SharedAgentClient = Arc::new(BackgroundTurnClient {
        events_tx: events_tx.clone(),
        is_daemon: false,
        task_id: "conv-1/task-42".to_string(),
    });

    let workspace = test_workspace("ws-bg", "Bg", dir.path().to_string_lossy().to_string());

    let record = test_chat_record(
        "chat-bg-hold",
        workspace.id.as_str(),
        ProviderType::Antigravity,
        "ext-bg",
        workspace.root_path.clone(),
        "Bg Hold",
    );

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&workspace, None)?;

        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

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
        prompt_injector: None,
    })
    .await;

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
        task_type: BackgroundTaskType::Command,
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
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let workspace = test_workspace("ws-bg-2", "Bg2", dir.path().to_string_lossy().to_string());
    let ws_seed = workspace.clone();

    db.write(move |db| db.upsert_workspace(&ws_seed, None))
        .await
        .expect("ws");

    // 1. Clicking Stop while awaiting a background task returns immediately to Ready.
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let client: SharedAgentClient = Arc::new(BackgroundTurnClient {
        events_tx,
        is_daemon: false,
        task_id: "conv-2/task-stop".to_string(),
    });

    let record = test_chat_record(
        "chat-bg-cancel",
        workspace.id.as_str(),
        ProviderType::Antigravity,
        "ext-bg-cancel",
        workspace.root_path.clone(),
        "Bg Cancel",
    );

    let rec_seed = record.clone();

    db.write(move |db| db.upsert_chat(&rec_seed))
        .await
        .expect("chat");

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
        db: db.clone(),
        blobs: Arc::clone(&blobs),
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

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

    let daemon_record = test_chat_record(
        "chat-bg-daemon",
        workspace.id.as_str(),
        ProviderType::Antigravity,
        "ext-bg-daemon",
        workspace.root_path.clone(),
        "Bg Daemon",
    );

    let daemon_seed = daemon_record.clone();

    db.write(move |db| db.upsert_chat(&daemon_seed))
        .await
        .expect("daemon chat");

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
        prompt_injector: None,
    })
    .await;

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
async fn active_chat_multi_step_tool_turn_tracks_step_decode_time_excluding_ttft_and_tool_wait() {
    use crate::agent_client::{TurnUsageMetricsSample, TurnUsageMetricsScope};

    struct MultiStepMetricsClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
    }

    impl TestAgentClient for MultiStepMetricsClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();

            Box::pin(async move {
                // Step 1: pre-TTFT wait (~80ms), then decode (~50ms) before tool handoff.
                sleep(Duration::from_millis(80)).await;

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: "Reading Cargo.toml".to_string(),
                });

                sleep(Duration::from_millis(50)).await;

                let _ = events_tx.send(ClientEvent::ToolCallStarted {
                    tool_call_id: ToolCallId::from("call-1"),
                    name: "read_file".to_string(),
                    title: "Read Cargo.toml".to_string(),
                    tool_kind: ToolCallType::Read,
                    status: ToolCallStatus::InProgress,
                    locations: Vec::new(),
                    input_text: None,
                });

                // Tool execution wait (~120ms) must be excluded from decode time.
                sleep(Duration::from_millis(120)).await;

                let _ = events_tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                    tool_call_id: ToolCallId::from("call-1"),
                    status: Some(ToolCallStatus::Completed),
                    output_text: Some("ok".to_string()),
                    exit_code: Some(0),
                    ..ToolCallUpdateData::default()
                }));

                // Step 2: pre-first-token wait (~80ms), then reply decode (~50ms).
                sleep(Duration::from_millis(80)).await;

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: "Done.".to_string(),
                });

                sleep(Duration::from_millis(50)).await;

                let _ = events_tx.send(ClientEvent::TurnUsageMetrics(TurnUsageMetricsSample {
                    scope: TurnUsageMetricsScope::Turn,
                    call_id: None,
                    total_input_tokens: Some(25_465),
                    cached_read_tokens: Some(11_496),
                    cache_write_tokens: Some(0),
                    output_tokens: Some(309),
                    decode_ms: None,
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
    }

    let dir = TempDir::new().expect("tempdir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let workspace = test_workspace(
        "ws-multi-step",
        "MultiStep",
        dir.path().to_string_lossy().to_string(),
    );

    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let client: SharedAgentClient = Arc::new(MultiStepMetricsClient { events_tx });

    let record = test_chat_record(
        "chat-multi-step",
        workspace.id.as_str(),
        ProviderType::Antigravity,
        "ext-multi-step",
        workspace.root_path.clone(),
        "Multi-step metrics",
    );

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&workspace, None)?;

        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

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
        prompt_injector: None,
    })
    .await;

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
    assert!(!settled.tokens_per_sec_estimated);
    assert_eq!(settled.output_tokens, Some(309));

    // Must accumulate both Step 1 (~50ms) and Step 2 (~50ms) decode intervals (~100ms),
    // while excluding pre-TTFT (~80ms + ~80ms) and tool wait (~120ms) (total wall >= 380ms).
    let gen_ms = settled.generation_ms.unwrap_or(0);

    assert!(
        (80..260).contains(&gen_ms),
        "expected per-step decode generation_ms in 80..260ms, got {:?}",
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

    impl TestAgentClient for PollingSubagentClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();

            Box::pin(async move {
                // Emit a provisional background task, rebind it to its canonical ID, and also
                // spawn a running subagent before EndTurn.
                let make_task = |id: &str| BackgroundTask {
                    task_id: BackgroundTaskId::from(id),
                    group_id: "default".to_string(),
                    turn: 1,
                    task_type: BackgroundTaskType::Command,
                    label: "Run analysis".to_string(),
                    command: Some("rg foo".to_string()),
                    status: BackgroundTaskStatus::Running,
                    started_at_ms: now_ms(),
                    can_stop: Some(false),
                    has_output: Some(false),
                    is_daemon: Some(false),
                    ..BackgroundTask::default()
                };

                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(make_task("tc-prov-1")));

                let _ = events_tx.send(ClientEvent::BackgroundTaskRebound {
                    from_task_id: BackgroundTaskId::from("tc-prov-1"),
                    to_task_id: BackgroundTaskId::from("conv-poll/task-5"),
                });

                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(make_task(
                    "conv-poll/task-5",
                )));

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

        fn poll_background_work(&self, _external_chat_id: ExternalChatId) -> BoxFuture<'_, ()> {
            let events_tx = self.events_tx.clone();
            let count = self.poll_count.fetch_add(1, Ordering::AcqRel);

            Box::pin(async move {
                if count == 0 {
                    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
                        task_id: BackgroundTaskId::from("conv-poll/task-5"),
                        group_id: "default".to_string(),
                        turn: 1,
                        task_type: BackgroundTaskType::Command,
                        label: "Run analysis".to_string(),
                        command: Some("rg foo".to_string()),
                        status: BackgroundTaskStatus::Completed,
                        started_at_ms: now_ms(),
                        settled_at_ms: Some(now_ms()),
                        duration_ms: Some(100),
                        exit_code: Some(0),
                        can_stop: Some(false),
                        has_output: Some(false),
                        is_daemon: Some(false),
                        ..BackgroundTask::default()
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
    }

    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let poll_count = Arc::new(AtomicUsize::new(0));

    let client: SharedAgentClient = Arc::new(PollingSubagentClient {
        events_tx,
        poll_count: Arc::clone(&poll_count),
    });

    let workspace = test_workspace("ws-poll", "Poll", dir.path().to_string_lossy().to_string());

    let record = test_chat_record(
        "chat-poll-settle",
        workspace.id.as_str(),
        ProviderType::Antigravity,
        "ext-poll",
        workspace.root_path.clone(),
        "Poll Settle",
    );

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&workspace, None)?;

        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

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
        prompt_injector: None,
    })
    .await;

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

    impl TestAgentClient for DeferredReplyClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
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
    }

    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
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
            notice_type: NoticeType::General,
            message: "historical note".to_string(),
            created_at_ms: 101,
        })),
    ];

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: WorkspaceId::from("ws-inc"),
        provider_id: None,
        provider_type: ProviderType::Claude,
        external_chat_id: ExternalChatId::from("ext-inc"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Incremental test".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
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
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-inc"),
        name: "WS".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();
    let chat_seed = chat_id.clone();
    let items_seed = seed_items.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;
        db.upsert_chat(&rec_seed)?;

        db.replace_transcript(&chat_seed, &items_seed)
    })
    .await
    .expect("seed incremental test");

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
        db: db.clone(),
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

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

    let chat_sentinel = chat_id.clone();

    db.write(move |db| db.upsert_transcript_item(&chat_sentinel, 0, &sentinel_row))
        .await
        .expect("write sentinel");

    // Hold the DB writer thread busy while calling `submit_prompt` to prove
    // `start_turn` returns immediately and dispatches `send_prompt` without blocking on SQLite.
    let (db_locked_tx, db_locked_rx) = oneshot::channel();
    let (release_db_tx, release_db_rx) = std_mpsc::channel::<()>();
    let db_blocker_ref = db.clone();

    let db_blocker = tokio::spawn(async move {
        let _ = db_blocker_ref
            .write(move |_| {
                let _ = db_locked_tx.send(());
                let _ = release_db_rx.recv();

                Ok(())
            })
            .await;
    });

    db_locked_rx.await.expect("db blocker acquired writer");

    active
        .submit_prompt("turn 2 prompt".to_string(), Vec::new(), Vec::new())
        .expect("submit prompt while db writer is busy");

    timeout(Duration::from_secs(2), prompt_started_rx)
        .await
        .expect("send_prompt must start even while db writer is busy")
        .expect("started channel");

    let _ = release_db_tx.send(());

    db_blocker.await.expect("join db blocker");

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

    let chat_read = chat_id.clone();

    let persisted = db
        .read(move |db| db.get_transcript_tail(&chat_read, 20))
        .await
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
    use nmd_base::id::ToolCallId;
    use nmd_protocol::chat::{McpPermissionTarget, PermissionOption, ToolCallType};

    let dir = tempfile::tempdir().expect("tempdir");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let mcp_approvals = Arc::new(Mutex::new(
        db.read(|db| Ok(McpApprovalStore::load_from_db(db)))
            .await
            .expect("load approvals"),
    ));

    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let record = ChatRecord {
        chat_id: ChatId::from("chat-mcp-perm"),
        workspace_id: WorkspaceId::from("ws-mcp-perm"),
        provider_id: Some(ProviderId::from("antigravity")),
        provider_type: ProviderType::Antigravity,
        cwd: dir.path().to_string_lossy().to_string(),
        external_chat_id: ExternalChatId::from("ext-mcp-perm"),
        title: "MCP Review".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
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
        last_activity_at_ms: None,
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
        db: db.clone(),
        blobs,
        thought_level_memory: None,
        mcp_approvals: Some(Arc::clone(&mcp_approvals)),
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    let make_mcp_prompt = |req_id: &str, server: &str, tool: &str| PermissionPrompt {
        permission_request_id: req_id.to_string(),
        tool_call_id: ToolCallId::from(format!("tc-{req_id}")),
        title: format!("MCP Tool {tool}"),
        tool_type: ToolCallType::Execute,
        is_question: false,
        raw_input_preview: None,
        options: vec![
            PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            },
            PermissionOption {
                option_id: "driver_always".to_string(),
                name: "Driver Always".to_string(),
                option_type: PermissionOptionType::AllowAlways,
                warning: None,
            },
            PermissionOption {
                option_id: "deny".to_string(),
                name: "Deny".to_string(),
                option_type: PermissionOptionType::RejectOnce,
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
                tool_type: ToolCallType::Execute,
                is_question: false,
                raw_input_preview: None,
                options: vec![
                    PermissionOption {
                        option_id: "allow".to_string(),
                        name: "Allow".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "deny".to_string(),
                        name: "Deny".to_string(),
                        option_type: PermissionOptionType::RejectOnce,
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
        db.read(|db| db.get_mcp_approvals())
            .await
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

    db.flush().await.expect("flush coalesced approvals");

    let persisted = db
        .read(|db| db.get_mcp_approvals())
        .await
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
    use nmd_base::id::ToolCallId;
    use nmd_protocol::chat::{
        ConfigSelectOption, McpPermissionTarget, PermissionOption, ToolCallType,
    };

    let dir = tempfile::tempdir().expect("tempdir");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let record = ChatRecord {
        chat_id: ChatId::from("chat-agy-auto-mcp"),
        workspace_id: WorkspaceId::from("ws-agy-auto-mcp"),
        provider_id: Some(ProviderId::from("antigravity")),
        provider_type: ProviderType::Antigravity,
        cwd: dir.path().to_string_lossy().to_string(),
        external_chat_id: ExternalChatId::from("ext-agy-auto-mcp"),
        title: "Antigravity Auto MCP".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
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
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let initial_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            vec![
                ConfigSelectOption::new("auto", "Auto"),
                ConfigSelectOption::new("ask", "Ask"),
            ],
        )],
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
        prompt_injector: None,
    })
    .await;

    let make_mcp = |req_id: &str, server: &str| PermissionPrompt {
        permission_request_id: req_id.to_string(),
        tool_call_id: ToolCallId::from(format!("tc-{req_id}")),
        title: format!("MCP Tool {server}"),
        tool_type: ToolCallType::Execute,
        is_question: false,
        raw_input_preview: None,
        options: vec![
            PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            },
            PermissionOption {
                option_id: "deny".to_string(),
                name: "Deny".to_string(),
                option_type: PermissionOptionType::RejectOnce,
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
        tool_type: ToolCallType::Execute,
        is_question: false,
        raw_input_preview: None,
        options: vec![
            PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            },
            PermissionOption {
                option_id: "deny".to_string(),
                name: "Deny".to_string(),
                option_type: PermissionOptionType::RejectOnce,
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
    use nmd_protocol::chat::{QuestionFieldType, QuestionOption, QuestionPromptSource};

    let q1_prompt = "How should gpui_tokio be handled?";
    let q2_prompt = "Switch CI workflows to the standalone repo?";

    let prompt = QuestionPrompt {
        question_request_id: "req-1".to_string(),
        source: QuestionPromptSource::ElicitationForm,
        delivery_mode: Default::default(),
        source_message_id: None,
        tool_call_id: None,
        message: Some("The agent has 2 questions.".to_string()),
        questions: vec![
            QuestionField {
                id: "q1".to_string(),
                header: None,
                prompt: q1_prompt.to_string(),
                input_type: QuestionFieldType::SingleSelect,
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
                input_type: QuestionFieldType::Text,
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
                input_type: QuestionFieldType::MultiSelect,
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
                input_type: QuestionFieldType::Text,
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
    use nmd_chat_core::fold_optional_freeform_fields;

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
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let chat_id = ChatId::from("chat-compacted");

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: WorkspaceId::from("ws-cmp"),
        provider_id: None,
        provider_type: ProviderType::Claude,
        external_chat_id: ExternalChatId::from("ext-cmp"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Compacted test".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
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
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-cmp"),
        name: "WS".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;

        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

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
        db: db.clone(),
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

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
                    if notice.notice_type == NoticeType::ContextCompacted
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
            if notice.notice_type == NoticeType::ContextCompacted
                && notice.message == "Conversation compacted"
    ));
    assert!(matches!(
        &snapshot.items[2],
        TranscriptItem::AssistantMessage(msg) if msg.text == "After compaction" && !msg.streaming
    ));
    assert!(matches!(
        &snapshot.items[3],
        TranscriptItem::Notice(notice)
            if notice.notice_type == NoticeType::ContextCompacted
    ));
}

#[tokio::test]
async fn continuing_conversation_dismisses_pending_artifact_review_while_explicit_approval_is_preserved()
 {
    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let record = ChatRecord {
        chat_id: ChatId::from("chat-art-review"),
        workspace_id: WorkspaceId::from("ws-art"),
        provider_id: None,
        provider_type: ProviderType::Antigravity,
        external_chat_id: ExternalChatId::from("ext-art"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Plan review test".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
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
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-art"),
        name: "WS".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;

        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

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
        db: db.clone(),
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    let _ = events_tx.send(ClientEvent::ArtifactUpserted(ArtifactUpsertData {
        artifact_id: "plan-1".to_string(),
        artifact_type: ArtifactType::Plan,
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
        artifact_type: ArtifactType::Plan,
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
            artifact_type: ArtifactType::Plan,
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
            artifact_type: ArtifactType::Plan,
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

    impl TestAgentClient for PlanOnFirstTurnClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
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
    }

    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));

    let record = ChatRecord {
        chat_id: ChatId::from("chat-plan-turn"),
        workspace_id: WorkspaceId::from("ws-plan"),
        provider_id: None,
        provider_type: ProviderType::Antigravity,
        external_chat_id: ExternalChatId::from("ext-plan-turn"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Plan persistence test".to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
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
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-plan"),
        name: "WS".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;

        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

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
        db: db.clone(),
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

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

    impl TestAgentClient for TrailingInProgressPlanClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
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
    }

    let dir = TempDir::new().expect("temp dir");

    let db = Database::open_in_memory().expect("open db");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let chat_id = ChatId::from("chat-plan-trailing-settle");

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: WorkspaceId::from("ws-plan-trailing"),
        provider_id: None,
        provider_type: ProviderType::Antigravity,
        external_chat_id: ExternalChatId::from("ext-plan-trailing"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Trailing Plan".to_string(),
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
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-plan-trailing"),
        name: "WS".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;

        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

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
        db: db.clone(),
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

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

    impl TestAgentClient for DelayedModelClient {
        fn send_prompt(
            &self,
            _id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let model_now = self.active_model.lock().clone();

            self.prompt_models_seen.lock().push(model_now);

            Box::pin(async {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn set_config_option(
            &self,
            _id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            let active_model = Arc::clone(&self.active_model);
            let release = Arc::clone(&self.model_switch_release);
            let entered = Arc::clone(&self.model_switch_entered);

            Box::pin(async move {
                if config_id == "model" {
                    entered.notify_one();
                    release.notified().await;

                    *active_model.lock() = value.clone();
                }

                Ok(vec![ChatConfigOption::select(
                    "model",
                    "Model",
                    active_model.lock().clone(),
                    vec![
                        ConfigSelectOption::new("old-model", "Old Model"),
                        ConfigSelectOption::new("new-model", "New Model"),
                    ],
                )])
            })
        }
    }

    let dir = tempfile::tempdir().expect("temp dir");
    let db = Database::open_in_memory().expect("db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let memory = Arc::new(Mutex::new(ModelThoughtLevelMemory::new()));

    let ws_id = WorkspaceId::from("ws-sync-test");
    let chat_id = ChatId::from("chat-sync-test");

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: ws_id.clone(),
        external_chat_id: ExternalChatId::from("local-1"),
        provider_id: None,
        provider_type: ProviderType::Antigravity,
        title: String::new(),
        custom_title: None,
        cwd: dir.path().to_string_lossy().to_string(),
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
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
        archived_at_ms: None,
    };

    let ws_seed = WorkspaceConfig {
        id: ws_id.clone(),
        name: "Test".to_string(),
        root_path: dir.path().to_string_lossy().to_string(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    let rec_seed = record.clone();

    db.write(move |db| {
        db.upsert_workspace(&ws_seed, None)?;

        db.upsert_chat(&rec_seed)
    })
    .await
    .expect("seed");

    // Open dormant ActiveChat initially associated with antigravity.
    let active = ActiveChat::open(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots::default(),
        capabilities: ClientCapabilities::default(),
        client: None,
        events_rx: None,
        publisher_config: ViewPublisherConfig::default(),
        db: db.clone(),
        blobs,
        thought_level_memory: Some(Arc::clone(&memory)),
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    })
    .await;

    // Switch provider on dormant chat before attaching Codex client.
    active.sync_provider(
        ProviderId::from("codex-custom"),
        ProviderType::Codex,
        Some(Arc::clone(&memory)),
    );

    assert_eq!(active.core.lock().provider_id.as_str(), "codex-custom");
    assert_eq!(active.core.lock().provider_kind, ProviderType::Codex);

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
    use nmd_protocol::workspace::{ChatLifecycle, ChatType};
    use tokio::sync::Notify;

    use crate::agent_client::LoadedSubagentHistory;

    struct CancellableHistoryClient {
        load_calls: Arc<AtomicUsize>,
        first_call_entered: Arc<Notify>,
        prompts_received: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for CancellableHistoryClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            self.prompts_received.lock().push(submission.text);

            Box::pin(async {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn load_subagent_history(
            &self,
            _external_chat_id: ExternalChatId,
            _subagent_id: SubagentId,
        ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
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
    }

    let dir = TempDir::new().expect("temp dir");

    let db = Database::open_in_memory().expect("in-memory sqlite");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));

    let record = ChatRecord {
        chat_id: ChatId::from("chat-phase0-guards"),
        workspace_id: WorkspaceId::from("ws-phase0"),
        provider_id: Some(ProviderId::from("claude")),
        provider_type: ProviderType::Claude,
        external_chat_id: ExternalChatId::from("ext-guard"),
        cwd: dir.path().to_string_lossy().to_string(),
        title: "Phase 0 Guards".to_string(),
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
        plan: Vec::new(),
        usage: None,
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 1,
        updated_at_ms: 1,
        last_activity_at_ms: None,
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
        prompt_injector: None,
    })
    .await;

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_update_reorder_edit_lock_and_steer_edge_cases() {
    use nmd_base::error::DomainErrorCode;
    use nmd_protocol::chat::{FileReference, FileReferenceType};

    struct CapturingQueueClient {
        release_turn: Arc<Notify>,
        submissions: Arc<Mutex<Vec<PromptSubmission>>>,
    }

    impl TestAgentClient for CapturingQueueClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let release_turn = Arc::clone(&self.release_turn);
            let submissions = Arc::clone(&self.submissions);

            Box::pin(async move {
                let first = {
                    let mut guard = submissions.lock();

                    guard.push(submission);

                    guard.len() == 1
                };

                if first {
                    release_turn.notified().await;
                }

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("in-memory db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blobs"));
    let attachment = blobs.put(b"fake-png-bytes", "image/png").expect("put blob");

    let ws = test_workspace("ws-queue-edge", "Queue", dir.path().display().to_string());
    let ws_seed = ws.clone();

    db.write(move |db| db.upsert_workspace(&ws_seed, None))
        .await
        .expect("insert ws");

    let record = test_chat_record(
        "chat-queue-edge",
        &ws.id,
        ProviderType::Codex,
        "ext-queue-edge",
        ws.root_path.clone(),
        "Queue edge",
    );

    let rec_seed = record.clone();

    db.write(move |db| db.upsert_chat(&rec_seed))
        .await
        .expect("insert chat");

    let release_turn = Arc::new(Notify::new());
    let submissions = Arc::new(Mutex::new(Vec::new()));

    let client: SharedAgentClient = Arc::new(CapturingQueueClient {
        release_turn: Arc::clone(&release_turn),
        submissions: Arc::clone(&submissions),
    });

    let (_events_tx, events_rx) = mpsc::unbounded_channel();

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
        prompt_injector: None,
    })
    .await;

    // Start turn 1 (blocked until notified) and enqueue two items.
    active
        .submit_prompt("turn-1".into(), Vec::new(), Vec::new())
        .expect("start turn 1");

    active
        .submit_prompt("queued-1".into(), Vec::new(), Vec::new())
        .expect("enqueue 1");

    active
        .submit_prompt("queued-2".into(), Vec::new(), Vec::new())
        .expect("enqueue 2");

    let (snap, _) = active.attach(None);
    let rev_before = snap.cursor.revision;
    let items = snap.slots.queued_prompts.expect("queued");
    let id1 = items[0].id.clone();
    let id2 = items[1].id.clone();

    // 1. Invalid empty update returns InvalidRequest and publishes zero patches.
    let err = active
        .update_queued_prompt(&id1, "   ".into(), Vec::new(), Vec::new())
        .expect_err("empty update must fail");

    assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    assert_eq!(active.attach(None).0.cursor.revision, rev_before);

    // 2. Missing item update returns Ok(false) and publishes zero patches.
    assert!(
        !active
            .update_queued_prompt("missing", "ok".into(), Vec::new(), Vec::new())
            .expect("missing update")
    );
    assert_eq!(active.attach(None).0.cursor.revision, rev_before);

    // 3. No-op move (delta=0 / out-of-bounds / missing) returns false and publishes zero patches.
    assert!(!active.move_queued_prompt(&id1, 0));
    assert!(!active.move_queued_prompt(&id1, -1));
    assert!(!active.move_queued_prompt("missing", 1));
    assert_eq!(active.attach(None).0.cursor.revision, rev_before);

    // 4. Valid move reorders queue and lock blocks steering + auto-drain after turn 1 finishes.
    assert!(active.move_queued_prompt(&id2, -1));
    assert!(active.set_queued_prompt_editing(&id2, true).expect("lock"));

    let steer_err = active
        .steer_queued_prompt(&id2)
        .await
        .expect_err("steering locked item must fail");

    assert_eq!(steer_err.code(), DomainErrorCode::Busy);
    assert!(active.steer_queued_prompt("missing").await.is_ok());

    release_turn.notify_one();

    for _ in 0..50 {
        if active.phase() == ChatPhase::Ready {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(active.phase(), ChatPhase::Ready);
    assert_eq!(submissions.lock().len(), 1);

    // 5. Updating locked front item with attachment + reference unlocks and starts turn 2,
    //    then auto-drains turn 3 in reordered order.
    let reference = FileReference {
        relative_path: "src/lib.rs".into(),
        absolute_path: format!("{}/src/lib.rs", ws.root_path),
        reference_type: FileReferenceType::File,
    };

    assert!(
        active
            .update_queued_prompt(
                &id2,
                "updated-2".into(),
                vec![attachment],
                vec![reference.clone()],
            )
            .expect("update and drain")
    );

    for _ in 0..80 {
        if submissions.lock().len() >= 3 && active.phase() == ChatPhase::Ready {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    let sent = submissions.lock();

    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1].text, "updated-2");
    assert_eq!(sent[1].images.len(), 1);
    assert_eq!(sent[1].images[0].media_type, "image/png");
    assert_eq!(sent[1].references, vec![reference]);
    assert_eq!(sent[2].text, "queued-1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discarded_pending_steer_and_failed_queued_start_release_async_question_reservation() {
    use std::collections::BTreeMap;

    use nmd_protocol::chat::{
        QuestionFieldType, QuestionPrompt, QuestionPromptDeliveryMode, QuestionPromptSource,
    };
    use serde_json::json;

    struct BlockingSteerUnsupportedClient {
        release: Arc<Notify>,
    }

    impl TestAgentClient for BlockingSteerUnsupportedClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let release = Arc::clone(&self.release);

            Box::pin(async move {
                release.notified().await;

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn cancel_turn(
            &self,
            _external_chat_id: ExternalChatId,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("in-memory sqlite");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
    let ws = test_workspace("ws-async-res", "ws", dir.path().to_string_lossy().into());

    db.write({
        let ws = ws.clone();

        move |db| db.upsert_workspace(&ws, None)
    })
    .await
    .expect("workspace");

    let record = test_chat_record(
        "chat-async-res",
        "ws-async-res",
        ProviderType::Codex,
        "ext-async-res",
        ws.root_path.clone(),
        "Async reservation release",
    );

    db.write({
        let record = record.clone();

        move |db| db.upsert_chat(&record)
    })
    .await
    .expect("chat");

    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());

    let client: SharedAgentClient = Arc::new(BlockingSteerUnsupportedClient {
        release: Arc::clone(&release),
    });

    let active = ActiveChat::open_empty(ActiveChatInit {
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
        prompt_injector: None,
    });

    let field = QuestionField {
        id: "q_0".into(),
        header: None,
        prompt: "Proceed?".into(),
        input_type: QuestionFieldType::Text,
        options: Vec::new(),
        required: true,
        allow_other: true,
        other_field_id: None,
        other_placeholder: None,
        default_value: None,
        min_length: None,
        min_items: None,
        max_items: None,
    };

    let prompt = QuestionPrompt {
        question_request_id: "async-msg:msg-1".into(),
        source: QuestionPromptSource::AsyncMessage,
        delivery_mode: QuestionPromptDeliveryMode::Async,
        source_message_id: Some("msg-1".into()),
        tool_call_id: None,
        message: None,
        questions: vec![field],
        subagent_id: None,
        subagent_label: None,
    };

    active
        .submit_prompt("start turn".into(), vec![], vec![])
        .expect("start turn");

    events_tx
        .send(ClientEvent::AsyncQuestionMessage {
            message_id: "msg-1".into(),
            text: "Proceed?".into(),
            prompt,
        })
        .expect("emit async question");

    timeout(Duration::from_secs(2), async {
        while active
            .attach(None)
            .0
            .slots
            .pending_questions
            .as_deref()
            .unwrap_or_default()
            .is_empty()
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("pending question published");

    // 1. Answering while native steer is unsupported queues the reply and reserves `msg-1`.
    let answers = BTreeMap::from([("q_0".to_string(), json!("Yes"))]);

    active
        .respond_question("async-msg:msg-1", QuestionDecision::Accepted { answers })
        .await
        .expect("queue async reply");

    assert_eq!(
        active.reopen_async_question("msg-1").unwrap_err().code(),
        DomainErrorCode::AlreadyResolved
    );

    let queued_id = active
        .attach(None)
        .0
        .slots
        .queued_prompts
        .unwrap()
        .pop()
        .unwrap()
        .id;

    // 2. Steering moves the queued reply into `pending_steer`; reconnect teardown discards it
    //    and must release the reservation so `msg-1` can be reopened.
    active
        .steer_queued_prompt(&queued_id)
        .await
        .expect("begin cancel-and-steer");

    assert_eq!(
        active.reopen_async_question("msg-1").unwrap_err().code(),
        DomainErrorCode::AlreadyResolved
    );

    active.prepare_reconnect().await;

    active
        .reopen_async_question("msg-1")
        .expect("discarded pending steer must release reservation");

    // 3. A failed `start_queued_item` (hibernated client) must also release its reservation.
    let orphan = QueuedPromptItem {
        id: "queued-fail".into(),
        text: "Reply".into(),
        async_question_message_id: Some("msg-1".into()),
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1,
        editing: None,
    };

    {
        let mut core = active.core.lock();

        core.answered_async_questions.insert("msg-1".into());
    }

    assert!(active.start_queued_item(orphan).is_err());

    active
        .reopen_async_question("msg-1")
        .expect("failed queued start must release reservation");
}

#[test]
fn async_question_reply_validation_covers_all_field_kinds_and_skipped_optional_receipts() {
    use std::collections::{BTreeMap, HashSet};

    use nmd_chat_core::{
        async_question_replies_to_receipt_entries, format_async_question_reply_display,
        format_async_question_reply_message, is_async_question_message_answered,
        parse_async_question_reply_message, record_answered_async_question_replies,
    };
    use nmd_protocol::chat::{
        QuestionFieldType, QuestionOption, QuestionPrompt, QuestionPromptDeliveryMode,
        QuestionPromptSource,
    };
    use serde_json::json;

    use super::interactions::build_async_question_reply_entries;

    let make_field = |id: &str, ty: QuestionFieldType, required: bool| QuestionField {
        id: id.into(),
        header: None,
        prompt: format!("Prompt {id}"),
        input_type: ty,
        options: Vec::new(),
        required,
        allow_other: false,
        other_field_id: None,
        other_placeholder: None,
        default_value: None,
        min_length: None,
        min_items: None,
        max_items: None,
    };

    let make_prompt = |questions: Vec<QuestionField>| QuestionPrompt {
        question_request_id: "async-msg:batch-1".into(),
        source: QuestionPromptSource::AsyncMessage,
        delivery_mode: QuestionPromptDeliveryMode::Async,
        source_message_id: Some("batch-1".into()),
        tool_call_id: None,
        message: None,
        questions,
        subagent_id: None,
        subagent_label: None,
    };

    // 1. MultiSelect rejects non-array, non-string items, and all-blank string arrays.
    let multi = make_prompt(vec![make_field("m", QuestionFieldType::MultiSelect, true)]);

    for invalid in [
        json!("a"),
        json!(false),
        json!(1),
        json!({"k": "v"}),
        json!([null]),
        json!([1]),
        json!(["", "  "]),
    ] {
        let answers = BTreeMap::from([("m".into(), invalid)]);

        assert_eq!(
            build_async_question_reply_entries("batch-1", &multi, &answers)
                .unwrap_err()
                .code(),
            DomainErrorCode::InvalidRequest
        );
    }

    // 2. Boolean, Integer, and Number reject mismatched JSON types.
    let typed = make_prompt(vec![
        make_field("b", QuestionFieldType::Boolean, true),
        make_field("i", QuestionFieldType::Integer, true),
        make_field("n", QuestionFieldType::Number, true),
    ]);

    for (key, bad_val) in [
        ("b", json!("true")),
        ("b", json!([true])),
        ("i", json!(1.5)),
        ("i", json!("2")),
        ("n", json!("3.5")),
        ("n", json!({})),
    ] {
        let mut answers = BTreeMap::from([
            ("b".into(), json!(true)),
            ("i".into(), json!(42)),
            ("n".into(), json!(3.5)),
        ]);

        answers.insert(key.into(), bad_val);

        assert_eq!(
            build_async_question_reply_entries("batch-1", &typed, &answers)
                .unwrap_err()
                .code(),
            DomainErrorCode::InvalidRequest
        );
    }

    let valid_typed = BTreeMap::from([
        ("b".into(), json!(false)),
        ("i".into(), json!(42)),
        ("n".into(), json!(3.5)),
    ]);

    let typed_entries = build_async_question_reply_entries("batch-1", &typed, &valid_typed)
        .expect("valid typed answers");

    assert_eq!(typed_entries[0].answer, "false");
    assert_eq!(typed_entries[1].answer, "42");
    assert_eq!(typed_entries[2].answer, "3.5");

    // 3. Skipping an optional field still records its questionItemId so reload marks batch answered.
    let mut multi_opt = make_field("q_0", QuestionFieldType::MultiSelect, true);

    multi_opt.options = vec![
        QuestionOption {
            id: "a".into(),
            label: "Alpha".into(),
            description: None,
            recommended: None,
        },
        QuestionOption {
            id: "b".into(),
            label: "Beta".into(),
            description: None,
            recommended: None,
        },
    ];

    let optional_prompt = make_prompt(vec![
        multi_opt,
        make_field("q_1", QuestionFieldType::Text, false),
    ]);

    let answers = BTreeMap::from([("q_0".into(), json!(["a", " ", "b"]))]);

    let entries = build_async_question_reply_entries("batch-1", &optional_prompt, &answers)
        .expect("optional skipped field should succeed");

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].answer, "Alpha, Beta");
    assert_eq!(entries[1].answer, "");

    let reply_message = format_async_question_reply_message(&entries);
    let parsed = parse_async_question_reply_message(&reply_message).expect("round-trip");

    let mut answered = HashSet::new();

    record_answered_async_question_replies(&mut answered, &parsed);

    assert!(is_async_question_message_answered(&answered, "batch-1", 2));

    let receipts = async_question_replies_to_receipt_entries(&parsed);

    assert_eq!(receipts[0].answer, "Alpha, Beta");
    assert_eq!(receipts[0].skipped, None);
    assert_eq!(receipts[1].answer, "");
    assert_eq!(receipts[1].skipped, Some(true));
    assert_eq!(
        format_async_question_reply_display(&parsed),
        "> Prompt q_0\n\nAlpha, Beta"
    );

    // 4. All-optional prompt still rejects a completely empty submission.
    let all_optional = make_prompt(vec![make_field("opt", QuestionFieldType::Text, false)]);

    assert_eq!(
        build_async_question_reply_entries("batch-1", &all_optional, &BTreeMap::new())
            .unwrap_err()
            .code(),
        DomainErrorCode::InvalidRequest
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_question_submission_flushes_once_across_idle_queue_and_native_steer() {
    use std::collections::BTreeMap;

    use nmd_protocol::chat::{
        QuestionFieldType, QuestionPrompt, QuestionPromptDeliveryMode, QuestionPromptSource,
        ViewOp, ViewSlotPatch,
    };
    use serde_json::json;

    struct ConfigurableSteerClient {
        release: Arc<Notify>,
        native_steer: bool,
    }

    impl TestAgentClient for ConfigurableSteerClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let release = Arc::clone(&self.release);

            Box::pin(async move {
                release.notified().await;

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn steer_turn(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<SteerOutcome, ChatError>> {
            let outcome = if self.native_steer {
                SteerOutcome::Steered
            } else {
                SteerOutcome::Unsupported
            };

            Box::pin(async move { Ok(outcome) })
        }

        fn cancel_turn(
            &self,
            _external_chat_id: ExternalChatId,
        ) -> BoxFuture<'_, Result<(), ChatError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let make_prompt = |msg_id: &str| QuestionPrompt {
        question_request_id: format!("async-msg:{msg_id}"),
        source: QuestionPromptSource::AsyncMessage,
        delivery_mode: QuestionPromptDeliveryMode::Async,
        source_message_id: Some(msg_id.into()),
        tool_call_id: None,
        message: None,
        questions: vec![QuestionField {
            id: "q_0".into(),
            header: None,
            prompt: "Proceed?".into(),
            input_type: QuestionFieldType::Text,
            options: Vec::new(),
            required: true,
            allow_other: true,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        }],
        subagent_id: None,
        subagent_label: None,
    };

    for (label, start_busy, native_steer) in [
        ("idle", false, false),
        ("queue", true, false),
        ("native_steer", true, true),
    ] {
        let dir = TempDir::new().expect("temp dir");
        let db = Database::open_in_memory().expect("in-memory sqlite");
        let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
        let ws = test_workspace("ws-flush", "ws", dir.path().to_string_lossy().into());

        db.write({
            let ws = ws.clone();

            move |db| db.upsert_workspace(&ws, None)
        })
        .await
        .expect("workspace");

        let record = test_chat_record(
            &format!("chat-flush-{label}"),
            "ws-flush",
            ProviderType::Codex,
            &format!("ext-flush-{label}"),
            ws.root_path.clone(),
            "Async flush check",
        );

        db.write({
            let record = record.clone();

            move |db| db.upsert_chat(&record)
        })
        .await
        .expect("chat");

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());

        let client: SharedAgentClient = Arc::new(ConfigurableSteerClient {
            release: Arc::clone(&release),
            native_steer,
        });

        let active = ActiveChat::open_empty(ActiveChatInit {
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
            prompt_injector: None,
        });

        if start_busy {
            active
                .submit_prompt("busy turn".into(), vec![], vec![])
                .expect("start busy turn");
        }

        events_tx
            .send(ClientEvent::AsyncQuestionMessage {
                message_id: "msg-1".into(),
                text: "Proceed?".into(),
                prompt: make_prompt("msg-1"),
            })
            .expect("emit async question");

        timeout(Duration::from_secs(2), async {
            while active
                .attach(None)
                .0
                .slots
                .pending_questions
                .as_deref()
                .unwrap_or_default()
                .is_empty()
            {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("pending question published");

        let (_snap, mut rx) = active.attach(None);

        let answers = BTreeMap::from([("q_0".to_string(), json!("Yes"))]);

        active
            .respond_question("async-msg:msg-1", QuestionDecision::Accepted { answers })
            .await
            .expect("submit async question");

        let first_patch = rx
            .try_recv()
            .expect("submission should emit one immediate patch");

        assert!(
            rx.try_recv().is_err(),
            "{label}: async question submission must emit a single patch without a second flush"
        );

        assert!(
            first_patch.ops.iter().any(|op| matches!(
                op,
                ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::PendingQuestions(qs)
                } if qs.is_empty()
            )),
            "{label}: single patch must clear pending_questions"
        );

        release.notify_waiters();
    }
}

#[tokio::test]
async fn is_live_and_set_coalesce_ms_are_lock_free_and_track_client_lifecycle() {
    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("in-memory sqlite");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));

    let record = test_chat_record(
        "chat-atomic-flags",
        "ws-atomic",
        ProviderType::Claude,
        "ext-atomic",
        dir.path().to_string_lossy().into(),
        "Atomic flags",
    );

    let active = ActiveChat::open_empty(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots::default(),
        capabilities: ClientCapabilities::default(),
        client: None,
        events_rx: None,
        publisher_config: ViewPublisherConfig::default(),
        db,
        blobs,
        thought_level_memory: None,
        mcp_approvals: None,
        auto_allow_mcp_in_auto_mode: false,
        prompt_injector: None,
    });

    assert!(!active.is_live());

    // Both `is_live` and `set_coalesce_ms` must succeed without acquiring `core.lock()`.
    {
        let _guard = active.core.lock();

        assert!(!active.is_live());

        active.set_coalesce_ms(33);

        assert_eq!(active.coalesce_ms.load(Ordering::Relaxed), 33);
    }

    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let client: SharedAgentClient = Arc::new(ImmediateReplyClient {
        events_tx: events_tx.clone(),
    });

    active.attach_client(
        ExternalChatId::from("ext-atomic"),
        ClientCapabilities::default(),
        client,
        events_rx,
    );

    assert!(active.is_live());

    // Disconnect clears both `core.client` and the atomic `is_live` flag.
    events_tx
        .send(ClientEvent::Disconnected {
            reason: "eof".to_string(),
        })
        .expect("send disconnect");

    timeout(Duration::from_secs(2), async {
        while active.is_live() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("disconnect should clear is_live");

    assert!(active.core.lock().client.is_none());
}

struct RecordingPromptClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    submissions: Arc<Mutex<Vec<PromptSubmission>>>,
    fail_next: Arc<AtomicBool>,
}

impl TestAgentClient for RecordingPromptClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let events_tx = self.events_tx.clone();
        let submissions = Arc::clone(&self.submissions);
        let should_fail = self.fail_next.swap(false, Ordering::AcqRel);

        Box::pin(async move {
            submissions.lock().push(submission);

            if should_fail {
                return Err(ChatError::internal("simulated prompt failure"));
            }

            let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                delta: "Ack".to_string(),
            });

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

struct SequencePromptInjector {
    prefixes: Mutex<Vec<Option<String>>>,
    settled_outcomes: Arc<Mutex<Vec<TurnOutcome>>>,
    settled_notify: Arc<Notify>,
}

impl PromptInjector for SequencePromptInjector {
    fn prepare_prompt_prefix<'a>(
        &'a self,
        _chat_id: &'a ChatId,
        _workspace_id: &'a WorkspaceId,
        _user_text: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        let next = {
            let mut queue = self.prefixes.lock();

            if queue.is_empty() {
                None
            } else {
                queue.remove(0)
            }
        };

        Box::pin(async move { next })
    }

    fn on_turn_finished<'a>(
        &'a self,
        _chat_id: &'a ChatId,
        _workspace_id: &'a WorkspaceId,
        outcome: TurnOutcome,
    ) -> BoxFuture<'a, ()> {
        let settled_outcomes = Arc::clone(&self.settled_outcomes);
        let settled_notify = Arc::clone(&self.settled_notify);

        Box::pin(async move {
            settled_outcomes.lock().push(outcome);
            settled_notify.notify_one();
        })
    }
}

#[tokio::test]
async fn prompt_injector_prepends_invisible_prefix_and_reports_outcomes() {
    let dir = TempDir::new().expect("temp dir");
    let db = Database::open_in_memory().expect("in-memory sqlite");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("blob store"));
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let submissions = Arc::new(Mutex::new(Vec::new()));
    let fail_next = Arc::new(AtomicBool::new(false));

    let client: SharedAgentClient = Arc::new(RecordingPromptClient {
        events_tx,
        submissions: Arc::clone(&submissions),
        fail_next: Arc::clone(&fail_next),
    });

    let settled_outcomes = Arc::new(Mutex::new(Vec::new()));
    let settled_notify = Arc::new(Notify::new());

    let prompt_injector: Arc<dyn PromptInjector> = Arc::new(SequencePromptInjector {
        prefixes: Mutex::new(vec![
            Some("[BOT PREAMBLE]".to_string()),
            None,
            Some("[RETRY PREFIX]".to_string()),
        ]),
        settled_outcomes: Arc::clone(&settled_outcomes),
        settled_notify: Arc::clone(&settled_notify),
    });

    let record = test_chat_record(
        "chat-prefix",
        "ws-bot",
        ProviderType::Codex,
        "ext-prefix",
        dir.path().to_string_lossy().to_string(),
        "",
    );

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
        prompt_injector: Some(prompt_injector),
    })
    .await;

    // Turn 1: invisible prefix prepended to PromptSubmission while transcript & title_prompt stay clean.
    active
        .submit_prompt("Hello bot".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 1");

    timeout(Duration::from_secs(2), settled_notify.notified())
        .await
        .expect("turn 1 settled");

    {
        let sent = submissions.lock();

        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, "[BOT PREAMBLE]\n\nHello bot");
        assert_eq!(sent[0].title_prompt.as_deref(), Some("Hello bot"));
    }

    let (snapshot, _) = active.attach(None);

    let user_texts: Vec<&str> = snapshot
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::UserMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();

    assert_eq!(user_texts, vec!["Hello bot"]);
    assert_eq!(*settled_outcomes.lock(), vec![TurnOutcome::Completed]);

    // Turn 2: None prefix leaves user text unchanged.
    active
        .submit_prompt("Second message".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 2");

    timeout(Duration::from_secs(2), settled_notify.notified())
        .await
        .expect("turn 2 settled");

    {
        let sent = submissions.lock();

        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].text, "Second message");
    }

    assert_eq!(
        *settled_outcomes.lock(),
        vec![TurnOutcome::Completed, TurnOutcome::Completed]
    );

    // Turn 3: Failed turn reports TurnOutcome::Error to on_turn_finished.
    fail_next.store(true, Ordering::Release);

    active
        .submit_prompt("Will fail".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 3");

    timeout(Duration::from_secs(2), settled_notify.notified())
        .await
        .expect("turn 3 settled");

    assert_eq!(
        *settled_outcomes.lock(),
        vec![
            TurnOutcome::Completed,
            TurnOutcome::Completed,
            TurnOutcome::Error
        ]
    );
}
