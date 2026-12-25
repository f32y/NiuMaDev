use std::time::Duration;

use nmd_protocol::chat::{QuestionAnswerOutcome, QuestionField};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use super::super::interactions::build_question_receipt;
use super::super::*;
use super::{test_chat_record, test_workspace};
use crate::agent_client::{BoxFuture, QuestionDecision};
use crate::test_support::TestAgentClient;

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
