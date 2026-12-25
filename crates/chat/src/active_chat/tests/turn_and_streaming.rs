use std::fs;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{ChatBackendMeta, ToolCallStatus, ToolCallType, ViewOp};
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::records::WorkspaceConfig;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use super::super::*;
use super::{ImmediateReplyClient, test_chat_record, test_workspace};
use crate::agent_client::{BoxFuture, InlineImageSource, ToolCallUpdateData, TranscriptEvent};
use crate::test_support::TestAgentClient;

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

#[tokio::test]
async fn status_snapshot_reads_are_lock_free_and_supervisor_exits_on_drop() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::open(dir.path().join("db.sqlite")).expect("open db");
    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("open blobs"));

    let record = test_chat_record(
        "chat-lockfree-status",
        "ws-lockfree",
        ProviderType::Claude,
        "ext-lockfree-1",
        dir.path().to_string_lossy().to_string(),
        "Lock-free status",
    );

    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let client: SharedAgentClient = Arc::new(ImmediateReplyClient {
        events_tx: events_tx.clone(),
    });

    let active = ActiveChat::open_empty(ActiveChatInit {
        record,
        initial_items: Vec::new(),
        initial_slots: ViewSlots::default(),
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

    {
        let _guard = active.core.lock();

        assert!(active.is_live());
        assert_eq!(active.phase(), ChatPhase::Idle);
        assert_eq!(active.provider_id(), ProviderId::from("claude"));
        assert_eq!(active.provider_kind(), ProviderType::Claude);
        assert_eq!(
            active.external_chat_id(),
            ExternalChatId::from("ext-lockfree-1")
        );
        assert!(!active.is_queue_paused_by_error());
        assert_eq!(active.transcript_item_count(), 0);
        assert_eq!(active.last_item_id(), None);
        assert_eq!(active.pending_handoff_text(), None);
        assert!(active.process_trees().is_empty());
        assert!(!active.is_likely_local_external_write(now_ms()));
    }

    assert!(!events_tx.is_closed());
    drop(active);

    timeout(Duration::from_secs(2), async {
        while !events_tx.is_closed() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("supervisor actor should exit and drop client_rx when ActiveChat drops");
}
