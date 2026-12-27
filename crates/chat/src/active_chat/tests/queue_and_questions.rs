use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_chat_core::{
    async_question_replies_to_receipt_entries, fold_optional_freeform_fields,
    format_async_question_reply_display, format_async_question_reply_message,
    is_async_question_message_answered, parse_async_question_reply_message,
    record_answered_async_question_replies,
};
use nmd_protocol::chat::{
    FileReference, FileReferenceType, QuestionAnswerOutcome, QuestionFieldType, QuestionOption,
    QuestionPrompt, QuestionPromptSource, QueuedPromptItem, ViewOp, ViewSlotPatch,
};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use super::super::interactions::{build_async_question_reply_entries, build_question_receipt};
use super::super::*;
use super::{ActiveChatHarness, async_question_prompt, question_field, wait_phase};
use crate::agent_client::{QuestionDecision, SteerOutcome};
use crate::test_support::{ScriptedAgentClient, TurnScript};

fn q_option(id: &str, label: &str, recommended: Option<bool>) -> QuestionOption {
    QuestionOption {
        id: id.into(),
        label: label.into(),
        description: None,
        recommended,
    }
}

async fn wait_pending_question(active: &ActiveChat) {
    timeout(Duration::from_secs(2), async {
        while active
            .attach(None)
            .await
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
}

#[test]
fn build_question_receipt_resolves_option_labels_and_folds_optional_freeform() {
    let q1_prompt = "How should gpui_tokio be handled?";
    let q2_prompt = "Switch CI workflows to the standalone repo?";

    let mut q1 = question_field("q1", q1_prompt, QuestionFieldType::SingleSelect, true);
    q1.options = vec![
        q_option("1", "Keep local third_party/gpui_tokio", Some(true)),
        q_option("2", "Move into gpui repo", None),
    ];
    let mut q2 = question_field("q2", q2_prompt, QuestionFieldType::MultiSelect, false);
    q2.options = vec![
        q_option("ci", "Update CI", None),
        q_option("release", "Update release workflows", None),
    ];

    let prompt = QuestionPrompt {
        question_request_id: "req-1".to_string(),
        source: QuestionPromptSource::ElicitationForm,
        delivery_mode: Default::default(),
        source_message_id: None,
        tool_call_id: None,
        message: Some("The agent has 2 questions.".to_string()),
        questions: vec![
            q1,
            question_field(
                "q1_freeform",
                &format!("Optional free-form answer to: {q1_prompt}"),
                QuestionFieldType::Text,
                false,
            ),
            q2,
            question_field(
                "q2_freeform",
                &format!("Optional free-form answer to: {q2_prompt}"),
                QuestionFieldType::Text,
                false,
            ),
        ],
        subagent_id: None,
        subagent_label: None,
    };

    let answers = BTreeMap::from([
        ("q1".into(), Value::String("1".into())),
        ("q2".into(), json!(["ci", "release"])),
        (
            "q2_freeform".into(),
            Value::String("Also update docs".into()),
        ),
    ]);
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

    // Receipts also resolve write-in answers when fields are already folded via `other_field_id`.
    let folded_prompt = QuestionPrompt {
        questions: fold_optional_freeform_fields(prompt.questions),
        ..prompt
    };
    assert_eq!(folded_prompt.questions.len(), 2);

    let folded_answers = BTreeMap::from([
        ("q1_freeform".into(), json!("Use a workspace crate")),
        ("q2".into(), json!(["ci"])),
        ("q2_freeform".into(), json!("Also update docs")),
    ]);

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
    let (scripted, events_rx, handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: Vec::new(),
        })
        .build();

    let opened = ActiveChatHarness::new("chat-queue-edge", "ws-queue-edge", ProviderType::Codex)
        .with_client(Arc::new(scripted), events_rx)
        .with_coalesce_ms(0)
        .open()
        .await;

    let attachment = opened
        .blobs
        .put(b"fake-png-bytes", "image/png")
        .expect("put blob");
    let active = opened.active;

    active
        .submit_prompt("turn-1".into(), Vec::new(), Vec::new())
        .await
        .expect("start turn 1");
    active
        .submit_prompt("queued-1".into(), Vec::new(), Vec::new())
        .await
        .expect("enqueue 1");
    active
        .submit_prompt("queued-2".into(), Vec::new(), Vec::new())
        .await
        .expect("enqueue 2");

    let (snap, _) = active.attach(None).await;
    let rev_before = snap.cursor.revision;
    let items = snap.slots.queued_prompts.expect("queued");
    let (id1, id2) = (items[0].id.clone(), items[1].id.clone());

    // 1. Invalid empty update returns InvalidRequest and publishes zero patches.
    let err = active
        .update_queued_prompt(&id1, "   ".into(), Vec::new(), Vec::new())
        .await
        .expect_err("empty update must fail");
    assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    assert_eq!(active.attach(None).await.0.cursor.revision, rev_before);

    // 2. Missing item update returns Ok(false) and publishes zero patches.
    assert!(
        !active
            .update_queued_prompt("missing", "ok".into(), Vec::new(), Vec::new())
            .await
            .expect("missing update")
    );
    assert_eq!(active.attach(None).await.0.cursor.revision, rev_before);

    // 3. No-op move (delta=0 / out-of-bounds / missing) returns false and publishes zero patches.
    assert!(!active.move_queued_prompt(&id1, 0).await);
    assert!(!active.move_queued_prompt(&id1, -1).await);
    assert!(!active.move_queued_prompt("missing", 1).await);
    assert_eq!(active.attach(None).await.0.cursor.revision, rev_before);

    // 4. Valid move reorders queue and lock blocks steering + auto-drain after turn 1 finishes.
    assert!(active.move_queued_prompt(&id2, -1).await);
    assert!(
        active
            .set_queued_prompt_editing(&id2, true)
            .await
            .expect("lock")
    );

    let steer_err = active
        .steer_queued_prompt(&id2)
        .await
        .expect_err("steering locked item must fail");
    assert_eq!(steer_err.code(), DomainErrorCode::Busy);
    assert!(active.steer_queued_prompt("missing").await.is_ok());

    let latch = timeout(Duration::from_secs(2), handle.next_latch())
        .await
        .expect("turn 1 started");
    latch.end_turn();
    wait_phase(&active, ChatPhase::Ready).await;
    assert_eq!(handle.recorded_prompts().len(), 1);

    // 5. Updating locked front item unlocks and starts turn 2, then auto-drains turn 3.
    let reference = FileReference {
        relative_path: "src/lib.rs".into(),
        absolute_path: format!("{}/src/lib.rs", opened.workspace.root_path),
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
            .await
            .expect("update and drain")
    );

    for _ in 0..80 {
        if handle.recorded_prompts().len() >= 3 && active.phase() == ChatPhase::Ready {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    let sent = handle.recorded_prompts();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1].text, "updated-2");
    assert_eq!(sent[1].images.len(), 1);
    assert_eq!(sent[1].images[0].media_type, "image/png");
    assert_eq!(sent[1].references, vec![reference]);
    assert_eq!(sent[2].text, "queued-1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discarded_pending_steer_and_failed_queued_start_release_async_question_reservation() {
    let (scripted, events_rx, handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: Vec::new(),
        })
        .build();

    let opened = ActiveChatHarness::new("chat-async-res", "ws-async-res", ProviderType::Codex)
        .with_client(Arc::new(scripted), events_rx)
        .open_empty()
        .await;
    let active = opened.active;

    let mut field = question_field("q_0", "Proceed?", QuestionFieldType::Text, true);
    field.allow_other = true;
    let prompt = async_question_prompt("msg-1", vec![field]);

    active
        .submit_prompt("start turn".into(), vec![], vec![])
        .await
        .expect("start turn");

    handle.emit(ClientEvent::AsyncQuestionMessage {
        message_id: "msg-1".into(),
        text: "Proceed?".into(),
        prompt,
    });

    wait_pending_question(&active).await;

    // 1. Answering while native steer is unsupported queues the reply and reserves `msg-1`.
    let answers = BTreeMap::from([("q_0".to_string(), json!("Yes"))]);
    active
        .respond_question("async-msg:msg-1", QuestionDecision::Accepted { answers })
        .await
        .expect("queue async reply");

    assert_eq!(
        active
            .reopen_async_question("msg-1")
            .await
            .unwrap_err()
            .code(),
        DomainErrorCode::AlreadyResolved
    );

    let queued_id = active
        .attach(None)
        .await
        .0
        .slots
        .queued_prompts
        .unwrap()
        .pop()
        .unwrap()
        .id;

    // 2. Steering moves the queued reply into `pending_steer`; reconnect teardown releases it.
    active
        .steer_queued_prompt(&queued_id)
        .await
        .expect("begin cancel-and-steer");

    assert_eq!(
        active
            .reopen_async_question("msg-1")
            .await
            .unwrap_err()
            .code(),
        DomainErrorCode::AlreadyResolved
    );

    active.prepare_reconnect().await;
    active
        .reopen_async_question("msg-1")
        .await
        .expect("discarded pending steer must release reservation");

    // 3. A failed `start_queued_item` (hibernated client) must also release its reservation.
    let orphan = QueuedPromptItem {
        id: "queued-fail".into(),
        text: "Reply".into(),
        async_question_message_id: Some("msg-1".into()),
        async_question_replies: None,
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1,
        editing: None,
    };

    let start_failed = active
        .with_supervisor_for_test(move |sup| {
            sup.interaction
                .answered_async_questions
                .insert("msg-1".into());
            sup.start_queued_item(orphan).is_err()
        })
        .await;

    assert!(start_failed);
    active
        .reopen_async_question("msg-1")
        .await
        .expect("failed queued start must release reservation");
}

#[test]
fn async_question_reply_validation_covers_all_field_kinds_and_skipped_optional_receipts() {
    let field = |id: &str, ty: QuestionFieldType, req: bool| {
        question_field(id, &format!("Prompt {id}"), ty, req)
    };

    // 1. MultiSelect rejects non-array, non-string items, and all-blank string arrays.
    let multi = async_question_prompt(
        "batch-1",
        vec![field("m", QuestionFieldType::MultiSelect, true)],
    );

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
    let typed = async_question_prompt(
        "batch-1",
        vec![
            field("b", QuestionFieldType::Boolean, true),
            field("i", QuestionFieldType::Integer, true),
            field("n", QuestionFieldType::Number, true),
        ],
    );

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

    // 3. Skipping an optional field records its questionItemId so reload marks batch answered.
    let mut multi_opt = field("q_0", QuestionFieldType::MultiSelect, true);
    multi_opt.options = vec![q_option("a", "Alpha", None), q_option("b", "Beta", None)];
    let optional_prompt = async_question_prompt(
        "batch-1",
        vec![multi_opt, field("q_1", QuestionFieldType::Text, false)],
    );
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
    let all_optional = async_question_prompt(
        "batch-1",
        vec![field("opt", QuestionFieldType::Text, false)],
    );

    assert_eq!(
        build_async_question_reply_entries("batch-1", &all_optional, &BTreeMap::new())
            .unwrap_err()
            .code(),
        DomainErrorCode::InvalidRequest
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_question_submission_flushes_once_across_idle_queue_and_native_steer() {
    for (label, start_busy, native_steer) in [
        ("idle", false, false),
        ("queue", true, false),
        ("native_steer", true, true),
    ] {
        let (scripted, events_rx, handle) = ScriptedAgentClient::builder()
            .on_next_turn(TurnScript::HoldUntilLatch {
                on_start: Vec::new(),
            })
            .on_steer(move |_| {
                if native_steer {
                    SteerOutcome::Steered
                } else {
                    SteerOutcome::Unsupported
                }
            })
            .build();

        let opened = ActiveChatHarness::new(
            &format!("chat-flush-{label}"),
            "ws-flush",
            ProviderType::Codex,
        )
        .with_client(Arc::new(scripted), events_rx)
        .open_empty()
        .await;
        let active = opened.active;

        if start_busy {
            active
                .submit_prompt("busy turn".into(), vec![], vec![])
                .await
                .expect("start busy turn");
        }

        let mut field = question_field("q_0", "Proceed?", QuestionFieldType::Text, true);
        field.allow_other = true;

        handle.emit(ClientEvent::AsyncQuestionMessage {
            message_id: "msg-1".into(),
            text: "Proceed?".into(),
            prompt: async_question_prompt("msg-1", vec![field]),
        });

        wait_pending_question(&active).await;

        let (_snap, mut rx) = active.attach(None).await;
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

        active.close().await;
    }
}
