use std::fs;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{
    BackgroundTaskStatus, NoticeItem, NoticeLevel, NoticeType, QueuePauseReason, ToolCallStatus,
    ToolCallType, TurnOutcome, TurnStatusItem,
};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use super::super::*;
use super::{
    ActiveChatHarness, bg_task, immediate_reply_client, recv_phase_patch, user_msg_item, wait_phase,
};
use crate::agent_client::{
    BoxFuture, InlineImageSource, PromptOutcome, PromptStopReason, ToolCallNormalizedMeta,
    ToolCallUpdateData, TranscriptEvent, TurnUsageMetricsSample, TurnUsageMetricsScope,
};
use crate::host_events::{HostEvent, HostEventBus};
use crate::test_support::{ScriptedAgentClient, TurnScript};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finish_turn_drains_enqueued_client_events_before_turn_status() {
    let (client, events_rx, _handle) = immediate_reply_client();

    let opened = ActiveChatHarness::new("chat-drain", "ws-drain", ProviderType::Codex)
        .without_seed()
        .with_client(client, events_rx)
        .with_coalesce_ms(50)
        .open()
        .await;
    let active = opened.active;
    let (_, mut patches) = active.attach(None).await;

    for turn in 1..=50u32 {
        let prompt = format!("turn-{turn}");
        active
            .submit_prompt(prompt.clone(), Vec::new(), Vec::new())
            .await
            .expect("submit prompt");
        recv_phase_patch(&mut patches, ChatPhase::Ready).await;

        let (snapshot, _) = active.attach(Some(256)).await;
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
            .with_supervisor_for_test(move |sup| {
                sup.checkpoint
                    .turn_checkpoints
                    .get(&turn)
                    .and_then(|record| record.assistant_message_id.clone())
            })
            .await;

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
        "source": { "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo=" }
    });

    assert!(matches!(
        extract_inline_image_from_block(Some(&anthropic_block)),
        Some(InlineImageSource::Base64 { media_type: Some(mime), base64_data })
            if mime == "image/png" && base64_data == "iVBORw0KGgo="
    ));

    let data_url_block = json!({
        "type": "image_url",
        "image_url": { "url": "data:image/webp;base64,UklGRh4AAABXRUJQ" }
    });

    assert!(matches!(
        extract_inline_image_from_block(Some(&data_url_block)),
        Some(InlineImageSource::Base64 { media_type: Some(mime), base64_data })
            if mime == "image/webp" && base64_data == "UklGRh4AAABXRUJQ"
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
            "content": [{ "type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo=" }]
        }
    });

    assert!(matches!(
        normalize_codex_item_completed_event(codex_mcp.as_object().unwrap(), None),
        Some(TranscriptEvent::ToolCallUpdated(update)) if update.images.len() == 1
    ));

    let codex_view = json!({ "id": "view-1", "type": "imageView", "path": "shot.png" });

    assert!(matches!(
        normalize_codex_item_completed_event(codex_view.as_object().unwrap(), None),
        Some(TranscriptEvent::ToolCallUpdated(update))
            if matches!(update.images.as_slice(), [InlineImageSource::LocalFile { path }] if path == "shot.png")
    ));

    let dsh_result = json!({
        "message": {
            "content": [{
                "type": "tool-result",
                "toolCallId": "dsh-tc-1",
                "content": [
                    { "type": "text", "text": "ok" },
                    { "type": "image", "mediaType": "image/png", "data": "iVBORw0KGgo=" }
                ]
            }]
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

    let tool_id = ToolCallId::from("tc-shot-1");
    let png_src = || InlineImageSource::Base64 {
        media_type: Some("image/png".to_string()),
        base64_data: TINY_PNG_B64.to_string(),
    };

    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![
                ClientEvent::main_transcript(TranscriptEvent::ToolCallStarted {
                    tool_call_id: tool_id.clone(),
                    name: "screenshot".to_string(),
                    title: "Take screenshot".to_string(),
                    tool_kind: ToolCallType::Read,
                    status: ToolCallStatus::InProgress,
                    locations: Vec::new(),
                    input_text: None,
                    normalized: ToolCallNormalizedMeta::default(),
                }),
                ClientEvent::main_transcript(TranscriptEvent::ToolCallUpdated(
                    ToolCallUpdateData {
                        tool_call_id: tool_id,
                        name: Some("screenshot".to_string()),
                        status: Some(ToolCallStatus::Completed),
                        images: vec![
                            png_src(),
                            png_src(),
                            InlineImageSource::LocalFile {
                                path: "local_shot.gif".to_string(),
                            },
                            InlineImageSource::Base64 {
                                media_type: Some("image/png".to_string()),
                                base64_data: BASE64_STANDARD
                                    .encode(b"<svg><script>x</script></svg>"),
                            },
                        ],
                        ..ToolCallUpdateData::default()
                    },
                )),
                ClientEvent::main_transcript(TranscriptEvent::AssistantImage(png_src())),
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    "Here is the rendered screenshot.".to_string(),
                )),
                ClientEvent::main_transcript(TranscriptEvent::AssistantImage(png_src())),
            ],
            PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            },
        ))
        .build();

    let harness = ActiveChatHarness::new("chat-inline-images", "ws-img", ProviderType::Claude)
        .with_client(Arc::new(scripted), events_rx)
        .with_coalesce_ms(10);
    let gif_bytes = BASE64_STANDARD.decode(TINY_GIF_B64).expect("decode gif");
    fs::write(harness.dir.path().join("local_shot.gif"), &gif_bytes).expect("write local gif");
    let opened = harness.open().await;
    let active = opened.active;
    let (_, mut patches) = active.attach(None).await;

    active
        .submit_prompt("Capture a screenshot".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit prompt");
    recv_phase_patch(&mut patches, ChatPhase::Ready).await;

    let (snapshot, _) = active.attach(Some(32)).await;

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
    assert!(opened.blobs.has(&tool_images[0].blob_id));
    assert!(opened.blobs.has(&tool_images[1].blob_id));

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
    assert!(opened.blobs.has(&assistant_images[0].blob_id));

    let chat_id = ChatId::from("chat-inline-images");

    let reloaded = opened
        .db
        .read(move |db| db.get_transcript_tail(&chat_id, 32))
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
    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::Fail(ChatError::internal("network unreachable")))
        .build();
    let prior_ended_at_ms = 1_700_000_123_456u64;

    let initial_items = vec![
        user_msg_item("item-u1", 1, "Hello", prior_ended_at_ms - 5_000),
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

    let opened = ActiveChatHarness::new("chat-activity", "ws-activity", ProviderType::Claude)
        .without_seed()
        .with_initial_items(initial_items)
        .with_client(Arc::new(scripted), events_rx)
        .open()
        .await;
    let active = opened.active;
    let (initial_snap, mut patches) = active.attach(None).await;

    assert_eq!(
        initial_snap.slots.last_model_activity_at_ms,
        Some(prior_ended_at_ms),
        "ActiveChat::open must derive last_model_activity_at_ms from hydrated items"
    );

    active
        .submit_prompt("Will fail".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit prompt");
    recv_phase_patch(&mut patches, ChatPhase::Error).await;

    assert_eq!(
        active.attach(None).await.0.slots.last_model_activity_at_ms,
        Some(prior_ended_at_ms),
        "an error turn with no model output must not reset last_model_activity_at_ms"
    );

    active.close().await;
}

#[tokio::test]
async fn active_chat_multi_step_tool_turn_tracks_step_decode_time_excluding_ttft_and_tool_wait() {
    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::Custom(Arc::new(|_sub, tx| {
            let events_tx = tx.clone();

            Box::pin(async move {
                // Step 1: pre-TTFT (~80ms), then decode (~50ms) before tool handoff.
                sleep(Duration::from_millis(80)).await;
                let _ = events_tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::AssistantTextDelta("Reading Cargo.toml".to_string()),
                ));
                sleep(Duration::from_millis(50)).await;

                let _ = events_tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::ToolCallStarted {
                        tool_call_id: ToolCallId::from("call-1"),
                        name: "read_file".to_string(),
                        title: "Read Cargo.toml".to_string(),
                        tool_kind: ToolCallType::Read,
                        status: ToolCallStatus::InProgress,
                        locations: Vec::new(),
                        input_text: None,
                        normalized: ToolCallNormalizedMeta::default(),
                    },
                ));

                // Tool execution wait (~120ms) must be excluded from decode time.
                sleep(Duration::from_millis(120)).await;

                let _ = events_tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from("call-1"),
                        status: Some(ToolCallStatus::Completed),
                        output_text: Some("ok".to_string()),
                        exit_code: Some(0),
                        ..ToolCallUpdateData::default()
                    }),
                ));

                // Step 2: pre-first-token (~80ms), then reply decode (~50ms).
                sleep(Duration::from_millis(80)).await;
                let _ = events_tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::AssistantTextDelta("Done.".to_string()),
                ));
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
        })))
        .build();

    let opened = ActiveChatHarness::new(
        "chat-multi-step",
        "ws-multi-step",
        ProviderType::Antigravity,
    )
    .with_client(Arc::new(scripted), events_rx)
    .open()
    .await;
    let active = opened.active;

    active
        .submit_prompt("Read Cargo.toml".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit");

    for _ in 0..80 {
        let slots = active.attach(None).await.0.slots;

        if slots.phase == ChatPhase::Ready
            && slots.turn_metrics.as_ref().is_some_and(|m| !m.streaming)
        {
            break;
        }

        sleep(Duration::from_millis(15)).await;
    }

    let settled = active
        .attach(None)
        .await
        .0
        .slots
        .turn_metrics
        .expect("settled turn metrics");
    assert!(!settled.streaming);
    assert!(!settled.tokens_per_sec_estimated);
    assert_eq!(settled.output_tokens, Some(309));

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
    let seed_items = vec![
        user_msg_item("u1", 1, "historical turn 1", 100),
        TranscriptItem::Notice(Box::new(NoticeItem {
            id: TranscriptItemId::from("n1"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_type: NoticeType::General,
            message: "historical note".to_string(),
            created_at_ms: 101,
        })),
    ];

    let (scripted, events_rx, handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: Vec::new(),
        })
        .build();

    let opened = ActiveChatHarness::new("chat-incremental", "ws-inc", ProviderType::Claude)
        .with_initial_items(seed_items)
        .with_client(Arc::new(scripted), events_rx)
        .open()
        .await;
    let active = opened.active;
    let db = opened.db;
    let chat_id = ChatId::from("chat-incremental");

    // Stamp a sentinel onto seq 0 AFTER open to verify incremental checkpoints keep it intact.
    let sentinel_row = user_msg_item("u1-sentinel", 1, "untouched historical row", 100);
    let chat_sentinel = chat_id.clone();
    db.write(move |db| db.upsert_transcript_item(&chat_sentinel, 0, &sentinel_row))
        .await
        .expect("write sentinel");

    // Hold DB writer thread busy while calling `submit_prompt` to prove non-blocking dispatch.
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
        .await
        .expect("submit prompt while db writer is busy");
    let turn_latch = timeout(Duration::from_secs(2), handle.next_latch())
        .await
        .expect("send_prompt must start even while db writer is busy");
    let _ = release_db_tx.send(());
    db_blocker.await.expect("join db blocker");

    handle.emit(ClientEvent::main_transcript(
        TranscriptEvent::AssistantTextDelta("second reply".to_string()),
    ));
    turn_latch.end_turn();

    let mut settled = false;

    for _ in 0..50 {
        if active.attach(None).await.0.slots.phase == ChatPhase::Ready {
            settled = true;
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }

    assert!(settled, "turn 2 must complete cleanly");

    let persisted = db
        .read(move |db| db.get_transcript_tail(&chat_id, 20))
        .await
        .expect("read persisted tail");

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
    let opened = ActiveChatHarness::new("chat-atomic-flags", "ws-atomic", ProviderType::Claude)
        .without_seed()
        .with_initial_slots(ViewSlots::default())
        .open_empty()
        .await;
    let active = opened.active;
    assert!(!active.is_live());

    active.set_coalesce_ms(33);
    active.drain_pending_events().await;
    assert_eq!(active.status_snapshot().coalesce_ms, 33);

    let (client, events_rx, handle) = immediate_reply_client();

    active
        .attach_client(
            ExternalChatId::from("ext-atomic"),
            ClientCapabilities::default(),
            client,
            events_rx,
        )
        .await;

    assert!(active.is_live());

    handle.emit(ClientEvent::Disconnected {
        reason: "eof".to_string(),
    });

    timeout(Duration::from_secs(2), async {
        while active.is_live() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("disconnect should clear is_live");

    assert!(active.status_snapshot().client.is_none());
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
    let (scripted, events_rx, handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::Reply("Ack".to_string()))
        .on_next_turn(TurnScript::Reply("Ack".to_string()))
        .on_next_turn(TurnScript::Fail(ChatError::internal(
            "simulated prompt failure",
        )))
        .build();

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

    let opened = ActiveChatHarness::new("chat-prefix", "ws-bot", ProviderType::Codex)
        .without_seed()
        .with_title("")
        .with_client(Arc::new(scripted), events_rx)
        .with_coalesce_ms(0)
        .with_prompt_injector(prompt_injector)
        .open()
        .await;
    let active = opened.active;

    // Turn 1: invisible prefix prepended to PromptSubmission while transcript stays clean.
    active
        .submit_prompt("Hello bot".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 1");
    timeout(Duration::from_secs(2), settled_notify.notified())
        .await
        .expect("turn 1 settled");

    {
        let sent = handle.recorded_prompts();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, "[BOT PREAMBLE]\n\nHello bot");
        assert_eq!(sent[0].title_prompt.as_deref(), Some("Hello bot"));
    }

    let (snapshot, _) = active.attach(None).await;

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
        .await
        .expect("submit turn 2");
    timeout(Duration::from_secs(2), settled_notify.notified())
        .await
        .expect("turn 2 settled");
    assert_eq!(handle.recorded_prompts()[1].text, "Second message");
    assert_eq!(
        *settled_outcomes.lock(),
        vec![TurnOutcome::Completed, TurnOutcome::Completed]
    );

    // Turn 3: Failed turn reports TurnOutcome::Error to on_turn_finished.
    active
        .submit_prompt("Will fail".to_string(), Vec::new(), Vec::new())
        .await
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
    let (client, events_rx, handle) = immediate_reply_client();

    let opened =
        ActiveChatHarness::new("chat-lockfree-status", "ws-lockfree", ProviderType::Claude)
            .with_disk_db()
            .without_seed()
            .with_initial_slots(ViewSlots::default())
            .with_client(client, events_rx)
            .open_empty()
            .await;
    let active = opened.active;

    assert!(active.is_live());
    assert_eq!(active.phase(), ChatPhase::Idle);
    assert_eq!(active.provider_id(), ProviderId::from("claude"));
    assert_eq!(active.provider_kind(), ProviderType::Claude);
    assert_eq!(
        active.external_chat_id(),
        ExternalChatId::from("ext-chat-lockfree-status")
    );
    assert!(!active.is_queue_paused_by_error());
    assert_eq!(active.transcript_item_count(), 0);
    assert_eq!(active.last_item_id(), None);
    assert_eq!(active.pending_handoff_text(), None);
    assert!(active.process_trees().is_empty());
    assert!(!active.is_likely_local_external_write(now_ms()));
    assert_eq!(active.slots().phase, ChatPhase::Idle);
    assert!(active.config_options().is_empty());
    assert!(!active.capabilities().supports_rewind_conversation);

    let _ = active.estimate_memory_bytes();
    let _sub_rx = active.subscribe_subagent_events();

    assert!(!handle.is_event_channel_closed());
    drop(active);

    timeout(Duration::from_secs(2), async {
        while !handle.is_event_channel_closed() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("supervisor actor should exit and drop client_rx when ActiveChat drops");
}

#[tokio::test]
async fn partial_window_checkpoint_and_failure_preserve_older_rows_and_status_count() {
    use nmd_chat_core::PersistencePlan;
    use nmd_protocol::chat::AssistantMessageItem;
    use nmd_storage::TranscriptStorageTarget;

    let mut all_items = Vec::new();

    for turn in 1..=5u32 {
        all_items.push(user_msg_item(
            &format!("u-{turn}"),
            turn,
            &format!("turn {turn}"),
            u64::from(turn) * 100,
        ));

        all_items.push(TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: TranscriptItemId::from(format!("a-{turn}")),
                turn,
                text: format!("reply {turn}"),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: u64::from(turn) * 100 + 1,
            },
        )));
    }

    let (client, events_rx, _handle) = immediate_reply_client();

    let opened = ActiveChatHarness::new("chat-partial-ckpt", "ws-partial", ProviderType::Claude)
        .with_persisted_tail(all_items, 6)
        .with_client(client, events_rx)
        .with_coalesce_ms(0)
        .open()
        .await;
    let active = opened.active;
    let db = opened.db;
    let chat_id = ChatId::from("chat-partial-ckpt");

    assert_eq!(active.transcript_item_count(), 10);
    assert!(active.full_items_if_complete().await.is_none());

    let (_, mut patches) = active.attach(None).await;
    active
        .submit_prompt("turn 6".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 6");
    recv_phase_patch(&mut patches, ChatPhase::Ready).await;

    assert_eq!(active.transcript_item_count(), 13);

    // Simulate a failed incremental checkpoint plan followed by retry: must stay incremental
    // and never wipe rows 0..6 in SQLite.
    let retry_plan = PersistencePlan::Incremental {
        truncate_from_seq: None,
        upserts: vec![(10, user_msg_item("u-6-retry", 6, "turn 6", 600))],
    };

    let extracted_plan = active
        .with_supervisor_for_test(move |sup| {
            sup.publisher.restore_failed_persistence_plan(retry_plan);
            sup.publisher.take_persistence_plan()
        })
        .await;

    assert!(matches!(
        extracted_plan,
        PersistencePlan::Incremental {
            truncate_from_seq: None,
            ref upserts,
        } if upserts.len() == 1 && upserts[0].0 == 10
    ));

    active
        .with_supervisor_for_test(move |sup| {
            sup.publisher
                .restore_failed_persistence_plan(extracted_plan);
        })
        .await;

    active.checkpoint_to_storage().await;

    let stored = db
        .read(move |db| db.load_transcript_page(TranscriptStorageTarget::Main(&chat_id), None, 20))
        .await
        .expect("read persisted rows");

    assert_eq!(stored.total_items, 13);
    assert_eq!(stored.items[0].id().as_str(), "u-1");
    assert_eq!(stored.items[5].id().as_str(), "a-3");
    assert_eq!(stored.items[6].id().as_str(), "u-4");
    assert!(matches!(
        &stored.items[10],
        TranscriptItem::UserMessage(msg) if msg.text == "turn 6"
    ));

    active.close().await;
}

#[tokio::test]
async fn partial_window_rewind_handles_within_window_cross_boundary_and_empty_reset() {
    use nmd_protocol::chat::{AssistantMessageItem, RewindScope};
    use nmd_storage::TranscriptStorageTarget;

    use crate::agent_client::RewindChatOutcome as ClientRewindOutcome;

    let mut all_items = Vec::new();

    for turn in 1..=5u32 {
        all_items.push(user_msg_item(
            &format!("u-{turn}"),
            turn,
            &format!("turn {turn}"),
            u64::from(turn) * 100,
        ));

        all_items.push(TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: TranscriptItemId::from(format!("a-{turn}")),
                turn,
                text: format!("reply {turn}"),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: u64::from(turn) * 100 + 1,
            },
        )));
    }

    let recorded_rollbacks = Arc::new(Mutex::new(Vec::new()));
    let recorded_ref = Arc::clone(&recorded_rollbacks);

    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_rewind(move |req| {
            recorded_ref
                .lock()
                .push((req.target_turn, req.turns_to_rollback));
            Ok(ClientRewindOutcome::default())
        })
        .build();

    let caps = ClientCapabilities {
        supports_rewind_conversation: true,
        ..ClientCapabilities::default()
    };

    let opened = ActiveChatHarness::new("chat-partial-rewind", "ws-rw", ProviderType::Codex)
        .with_persisted_tail(all_items, 6)
        .with_capabilities(caps)
        .with_client(Arc::new(scripted), events_rx)
        .open()
        .await;
    let active = opened.active;
    let db = opened.db;
    let chat_id = ChatId::from("chat-partial-rewind");

    // 1. Rewind within loaded partial window (turn 5 -> seq 8).
    let out1 = active
        .rewind_to_turn(5, RewindScope::ConversationOnly, Vec::new(), Vec::new())
        .await
        .expect("within-window rewind");
    assert_eq!(
        out1.restored_prompt.as_ref().map(|p| p.text.as_str()),
        Some("turn 5")
    );
    assert_eq!(active.transcript_item_count(), 8);
    assert!(active.full_items_if_complete().await.is_none());

    let chat_read_1 = chat_id.clone();

    let stored1 = db
        .read(move |db| {
            db.load_transcript_page(TranscriptStorageTarget::Main(&chat_read_1), None, 20)
        })
        .await
        .expect("read after rewind 1");
    assert_eq!(stored1.total_items, 8);
    assert_eq!(stored1.items[0].id().as_str(), "u-1");
    assert_eq!(stored1.items[7].id().as_str(), "a-4");

    // 2. Cross-boundary rewind into 0..first_seq (turn 2 -> seq 2).
    let out2 = active
        .rewind_to_turn(2, RewindScope::ConversationOnly, Vec::new(), Vec::new())
        .await
        .expect("cross-boundary rewind");

    assert_eq!(
        out2.restored_prompt.as_ref().map(|p| p.text.as_str()),
        Some("turn 2")
    );
    assert_eq!(active.transcript_item_count(), 2);
    assert_eq!(
        active
            .full_items_if_complete()
            .await
            .map(|items| items.len()),
        Some(2)
    );

    let chat_read_2 = chat_id.clone();

    let stored2 = db
        .read(move |db| {
            db.load_transcript_page(TranscriptStorageTarget::Main(&chat_read_2), None, 20)
        })
        .await
        .expect("read after rewind 2");
    assert_eq!(stored2.total_items, 2);
    assert_eq!(stored2.items[0].id().as_str(), "u-1");
    assert_eq!(stored2.items[1].id().as_str(), "a-1");

    // 3. Rewind to turn 1 empties transcript completely (total_items == 0).
    let out3 = active
        .rewind_to_turn(1, RewindScope::ConversationOnly, Vec::new(), Vec::new())
        .await
        .expect("full rewind");
    assert_eq!(
        out3.restored_prompt.as_ref().map(|p| p.text.as_str()),
        Some("turn 1")
    );
    assert_eq!(active.transcript_item_count(), 0);

    let stored3 = db
        .read(move |db| db.load_transcript_page(TranscriptStorageTarget::Main(&chat_id), None, 20))
        .await
        .expect("read after rewind 3");
    assert_eq!(stored3.total_items, 0);

    assert_eq!(*recorded_rollbacks.lock(), vec![(5, 1), (2, 3), (1, 1)]);

    active.close().await;
}

#[tokio::test]
async fn disconnect_teardown_and_queued_correlation_follow_unified_settlement() {
    let bus = HostEventBus::new();
    let mut host_rx = bus.subscribe();

    let (scripted1, events_rx1, handle1) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: vec![ClientEvent::main_transcript(
                TranscriptEvent::AssistantTextDelta("partial reply".to_string()),
            )],
        })
        .build();

    let settled_outcomes = Arc::new(Mutex::new(Vec::new()));
    let settled_notify = Arc::new(Notify::new());

    let prompt_injector: Arc<dyn PromptInjector> = Arc::new(SequencePromptInjector {
        prefixes: Mutex::new(vec![Some("[INJECTED]".to_string())]),
        settled_outcomes: Arc::clone(&settled_outcomes),
        settled_notify: Arc::clone(&settled_notify),
    });

    let opened = ActiveChatHarness::new("chat-unified-settle", "ws-settle", ProviderType::Codex)
        .without_seed()
        .with_client(Arc::new(scripted1), events_rx1)
        .with_coalesce_ms(0)
        .with_prompt_injector(prompt_injector)
        .with_host_events(bus)
        .open()
        .await;
    let active = opened.active;

    // 1. Disconnect during an active turn restores handoff, clears active turn state, pauses queue
    //    with Error, releases pending_steer back to the queue, appends TurnStatus, and notifies
    //    prompt_injector with TurnOutcome::Error.
    active.set_pending_handoff(Some("handoff-context".to_string()));

    active
        .submit_prompt_with_correlation(
            "turn 1".to_string(),
            Vec::new(),
            Vec::new(),
            Some("corr-disconnect".to_string()),
        )
        .await
        .expect("submit turn 1");

    let _latch1 = timeout(Duration::from_secs(2), handle1.next_latch())
        .await
        .expect("turn 1 started");
    active.drain_pending_events().await;

    active
        .submit_prompt("queued-1".to_string(), Vec::new(), Vec::new())
        .await
        .expect("enqueue 1");
    active
        .submit_prompt("queued-2".to_string(), Vec::new(), Vec::new())
        .await
        .expect("enqueue 2");

    let first_queued_id = active
        .slots()
        .queued_prompts
        .expect("queued prompts")
        .first()
        .expect("first queued item")
        .id
        .clone();

    active
        .steer_queued_prompt(&first_queued_id)
        .await
        .expect("move first queued prompt into pending_steer");

    handle1.emit(ClientEvent::Disconnected {
        reason: "backend crashed".to_string(),
    });

    wait_phase(&active, ChatPhase::Error).await;
    timeout(Duration::from_secs(2), settled_notify.notified())
        .await
        .expect("disconnect must notify prompt_injector");

    assert_eq!(*settled_outcomes.lock(), vec![TurnOutcome::Error]);
    assert_eq!(
        active.pending_handoff_text().as_deref(),
        Some("handoff-context"),
        "disconnect must restore in-flight handoff text"
    );
    assert!(active.is_queue_paused_by_error());
    assert!(!active.status_snapshot().turn_active);

    let (snap_after_disc, _) = active.attach(None).await;
    assert_eq!(snap_after_disc.slots.active_turn_started_at_ms, None);
    assert_eq!(
        snap_after_disc.slots.queue_paused_reason,
        Some(QueuePauseReason::Error)
    );

    let queued_texts: Vec<&str> = snap_after_disc
        .slots
        .queued_prompts
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|item| item.text.as_str())
        .collect();
    assert_eq!(queued_texts, vec!["queued-1", "queued-2"]);

    assert!(
        matches!(
            snap_after_disc.items.last(),
            Some(TranscriptItem::TurnStatus(status)) if status.status == TurnOutcome::Error
        ),
        "disconnect during active turn must append TurnStatus(Error)"
    );

    let (pending_steer_empty, pending_dispatch_empty) = active
        .with_supervisor_for_test(|sup| {
            (
                sup.turn.pending_steer.is_none(),
                sup.config.pending_turn_dispatch.is_none(),
            )
        })
        .await;
    assert!(pending_steer_empty);
    assert!(pending_dispatch_empty);

    let mut disc_settled_corr = None;

    while let Ok(ev) = host_rx.try_recv() {
        if let HostEvent::TurnSettled {
            outcome: TurnOutcome::Error,
            correlation_id,
            ..
        } = ev
        {
            disc_settled_corr = correlation_id;
        }
    }

    assert_eq!(disc_settled_corr.as_deref(), Some("corr-disconnect"));

    // 2. Teardown (hibernate) during an active turn notifies prompt_injector with Cancelled and
    //    restores in-flight handoff text.
    active.clear_queue();

    let (scripted2, events_rx2, handle2) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: Vec::new(),
        })
        .build();

    active
        .attach_client(
            ExternalChatId::from("ext-settle-2"),
            ClientCapabilities::default(),
            Arc::new(scripted2),
            events_rx2,
        )
        .await;

    active
        .submit_prompt("turn before hibernate".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 2");
    let _latch2 = timeout(Duration::from_secs(2), handle2.next_latch())
        .await
        .expect("turn 2 started");

    active.hibernate().await;
    assert_eq!(active.phase(), ChatPhase::Idle);
    assert_eq!(
        *settled_outcomes.lock(),
        vec![TurnOutcome::Error, TurnOutcome::Cancelled],
        "teardown during in-flight turn must notify prompt_injector with Cancelled"
    );
    assert_eq!(
        active.pending_handoff_text().as_deref(),
        Some("handoff-context")
    );
    assert_eq!(active.slots().active_turn_started_at_ms, None);

    // 3. Queued correlated prompt preserves its correlation_id until its own turn settles.
    let (scripted3, events_rx3, handle3) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: vec![ClientEvent::main_transcript(
                TranscriptEvent::AssistantTextDelta("user reply".to_string()),
            )],
        })
        .on_next_turn(TurnScript::Reply("automation reply".to_string()))
        .build();

    active
        .attach_client(
            ExternalChatId::from("ext-settle-3"),
            ClientCapabilities::default(),
            Arc::new(scripted3),
            events_rx3,
        )
        .await;

    while host_rx.try_recv().is_ok() {}

    active
        .submit_prompt("user prompt".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit user prompt");
    let latch3 = timeout(Duration::from_secs(2), handle3.next_latch())
        .await
        .expect("user turn started");

    active
        .submit_prompt_with_correlation(
            "queued automation".to_string(),
            Vec::new(),
            Vec::new(),
            Some("corr-queued-auto".to_string()),
        )
        .await
        .expect("queue correlated prompt");

    latch3.end_turn();

    let mut settled_pairs = Vec::new();

    timeout(Duration::from_secs(3), async {
        while settled_pairs.len() < 2 {
            if let Ok(HostEvent::TurnSettled {
                assistant_text,
                correlation_id,
                ..
            }) = host_rx.recv().await
            {
                settled_pairs.push((assistant_text, correlation_id));
            }
        }
    })
    .await
    .expect("both user and queued correlated turns should settle");

    assert_eq!(
        settled_pairs,
        vec![
            ("user reply".to_string(), None),
            (
                "automation reply".to_string(),
                Some("corr-queued-auto".to_string())
            ),
        ]
    );

    active.close().await;
}

#[tokio::test]
async fn cancel_during_background_wait_restores_handoff_and_notifies_prompt_injector() {
    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![
                ClientEvent::BackgroundTaskUpserted(bg_task(
                    "conv-bg/task-handoff",
                    "cargo test",
                    "cargo test",
                    BackgroundTaskStatus::Running,
                    false,
                )),
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    "Running background task...".to_string(),
                )),
            ],
            PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            },
        ))
        .build();

    let settled_outcomes = Arc::new(Mutex::new(Vec::new()));
    let settled_notify = Arc::new(Notify::new());

    let prompt_injector: Arc<dyn PromptInjector> = Arc::new(SequencePromptInjector {
        prefixes: Mutex::new(vec![Some("[BG PREAMBLE]".to_string())]),
        settled_outcomes: Arc::clone(&settled_outcomes),
        settled_notify: Arc::clone(&settled_notify),
    });

    let opened = ActiveChatHarness::new("chat-bg-handoff", "ws-bg-h", ProviderType::Antigravity)
        .without_seed()
        .with_client(Arc::new(scripted), events_rx)
        .with_prompt_injector(prompt_injector)
        .open()
        .await;
    let active = opened.active;

    active.set_pending_handoff(Some("bg-handoff".to_string()));
    active
        .submit_prompt("Run job".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit");
    sleep(Duration::from_millis(80)).await;
    assert_eq!(active.phase(), ChatPhase::Prompting);

    active.cancel_turn().await.expect("cancel background wait");
    assert_eq!(active.phase(), ChatPhase::Ready);
    timeout(Duration::from_secs(2), settled_notify.notified())
        .await
        .expect("background-wait cancel must notify prompt_injector");

    assert_eq!(*settled_outcomes.lock(), vec![TurnOutcome::Cancelled]);
    assert_eq!(
        active.pending_handoff_text().as_deref(),
        Some("bg-handoff"),
        "cancelling during background wait must restore in-flight handoff"
    );

    active.close().await;
}

#[tokio::test]
async fn turn_focus_updated_populates_slot_and_clears_on_turn_settle() {
    let focus_emitted = Arc::new(Notify::new());
    let release_turn = Arc::new(Notify::new());
    let focus_emitted_tx = Arc::clone(&focus_emitted);
    let release_turn_rx = Arc::clone(&release_turn);

    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::custom(move |_sub, tx| {
            let focus_emitted_tx = Arc::clone(&focus_emitted_tx);
            let release_turn_rx = Arc::clone(&release_turn_rx);

            async move {
                let _ = tx.send(ClientEvent::TurnFocusUpdated {
                    label: Some("  Compiling workspace  ".to_string()),
                });
                focus_emitted_tx.notify_one();
                release_turn_rx.notified().await;

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            }
        }))
        .build();

    let opened = ActiveChatHarness::new("chat-focus", "ws-focus", ProviderType::Antigravity)
        .without_seed()
        .with_client(Arc::new(scripted), events_rx)
        .open()
        .await;
    let active = opened.active;
    let (_, mut patches_rx) = active.attach(None).await;

    active
        .submit_prompt("Build project".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit");
    timeout(Duration::from_secs(2), focus_emitted.notified())
        .await
        .expect("focus emitted");

    timeout(Duration::from_secs(2), async {
        loop {
            if active.slots().turn_focus.as_deref() == Some("Compiling workspace") {
                break;
            }
            let _ = patches_rx.recv().await;
        }
    })
    .await
    .expect("turn_focus slot updated");

    release_turn.notify_one();
    recv_phase_patch(&mut patches_rx, ChatPhase::Ready).await;
    assert_eq!(active.slots().turn_focus, None);

    active.close().await;
}
