use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use nmd_agent_core::harness::{HarnessRegistry, MockHarness};
use nmd_base::error::DomainErrorCode;
use nmd_chat_core::{
    ASYNC_QUESTION_REPLY_CLOSE_TAG, ASYNC_QUESTION_REPLY_OPEN_TAG,
    async_question_replies_to_receipt_entries, fold_optional_freeform_fields,
    format_async_question_reply_display, is_async_question_message_answered,
    parse_async_question_reply_message, record_answered_async_question_replies,
};
use nmd_protocol::chat::{
    AsyncQuestionAnswer, ConfigSelectOption, FileReference, FileReferenceType,
    QuestionAnswerOutcome, QuestionFieldType, QuestionOption, QuestionPrompt, QuestionPromptSource,
    QueuedPromptItem, ViewOp, ViewSlotPatch,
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

    let reply_json = serde_json::to_string(&entries).expect("serialize legacy xml fixture");
    let reply_message =
        format!("{ASYNC_QUESTION_REPLY_OPEN_TAG}\n{reply_json}\n{ASYNC_QUESTION_REPLY_CLOSE_TAG}");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_question_replies_persist_structured_data_and_use_harness_encoder() {
    let expected_replies = vec![AsyncQuestionAnswer {
        source_message_id: "msg-struct".to_string(),
        question_index: 0,
        question: "Deploy target?".to_string(),
        answer: "Staging".to_string(),
    }];

    // 1. Non-Codex harness encodes plain text while storing structured replies across
    //    idle submit, busy queue -> drain, and native steer.
    for (label, start_busy, native_steer) in [
        ("idle", false, false),
        ("queue", true, false),
        ("native_steer", true, true),
    ] {
        let mut builder = ScriptedAgentClient::builder();

        if start_busy {
            builder = builder.on_next_turn(TurnScript::HoldUntilLatch {
                on_start: Vec::new(),
            });
        }

        let (scripted, events_rx, handle) = builder
            .on_steer(move |_| {
                if native_steer {
                    SteerOutcome::Steered
                } else {
                    SteerOutcome::Unsupported
                }
            })
            .build();

        let opened = ActiveChatHarness::new(
            &format!("chat-struct-{label}"),
            "ws-struct",
            ProviderType::Antigravity,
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
            wait_phase(&active, ChatPhase::Prompting).await;
        }

        handle.emit(ClientEvent::AsyncQuestionMessage {
            message_id: "msg-struct".into(),
            text: "Deploy target?".into(),
            prompt: async_question_prompt(
                "msg-struct",
                vec![question_field(
                    "q_0",
                    "Deploy target?",
                    QuestionFieldType::Text,
                    true,
                )],
            ),
        });

        wait_pending_question(&active).await;

        let answers = BTreeMap::from([("q_0".to_string(), json!("Staging"))]);

        active
            .respond_question(
                "async-msg:msg-struct",
                QuestionDecision::Accepted { answers },
            )
            .await
            .expect("submit async question");

        if start_busy && !native_steer {
            let queued = active.slots().queued_prompts.expect("queued prompt");
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0].text, "Deploy target?\nStaging");
            assert_eq!(
                queued[0].async_question_replies.as_ref(),
                Some(&expected_replies)
            );

            let latch = timeout(Duration::from_secs(2), handle.next_latch())
                .await
                .expect("busy turn started");
            latch.end_turn();
            wait_phase(&active, ChatPhase::Ready).await;
        }

        let snap = active.snapshot(None).await;

        let reply_user = snap
            .items
            .iter()
            .rev()
            .find_map(|item| match item {
                TranscriptItem::UserMessage(user) => Some(user),
                _ => None,
            })
            .expect("user reply item");

        assert_eq!(
            reply_user.text, "Deploy target?\nStaging",
            "{label}: non-Codex harness must encode plain text"
        );
        assert_eq!(
            reply_user.async_question_replies.as_ref(),
            Some(&expected_replies),
            "{label}: UserMessageItem must store structured async_question_replies"
        );

        // Reload recovery must recognize pure structured replies without XML tags.
        let answered = collect_answered_async_questions(&snap.items);
        assert!(
            is_async_question_message_answered(&answered, "msg-struct", 1),
            "{label}: reload answered index must recognize structured replies"
        );

        active.close().await;
    }

    // 2. Even for Codex chats, ActiveChat keeps queue and transcript text markup-free
    //    and passes structured replies on PromptSubmission so CodexClient encodes at send time.
    let (scripted, events_rx, handle) = ScriptedAgentClient::builder().build();

    let opened = ActiveChatHarness::new("chat-struct-codex", "ws-struct", ProviderType::Codex)
        .with_client(Arc::new(scripted), events_rx)
        .open_empty()
        .await;
    let active = opened.active;

    handle.emit(ClientEvent::AsyncQuestionMessage {
        message_id: "msg-struct".into(),
        text: "Deploy target?".into(),
        prompt: async_question_prompt(
            "msg-struct",
            vec![question_field(
                "q_0",
                "Deploy target?",
                QuestionFieldType::Text,
                true,
            )],
        ),
    });

    wait_pending_question(&active).await;

    active
        .respond_question(
            "async-msg:msg-struct",
            QuestionDecision::Accepted {
                answers: BTreeMap::from([("q_0".to_string(), json!("Staging"))]),
            },
        )
        .await
        .expect("submit codex async question");

    wait_phase(&active, ChatPhase::Ready).await;

    let snap = active.snapshot(None).await;

    let reply_user = snap
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            TranscriptItem::UserMessage(user) => Some(user),
            _ => None,
        })
        .expect("codex reply user");

    assert_eq!(reply_user.text, "Deploy target?\nStaging");
    assert!(parse_async_question_reply_message(&reply_user.text).is_none());
    assert_eq!(
        reply_user.async_question_replies.as_ref(),
        Some(&expected_replies)
    );

    let sent = handle.recorded_prompts();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "Deploy target?\nStaging");
    assert_eq!(sent[0].title_prompt, None);
    assert_eq!(
        sent[0].async_question_replies.as_ref(),
        Some(&expected_replies)
    );

    active.close().await;

    // 3. Editing a queued async-question reply clears structured answers so the old answer
    //    never attaches to the edited prompt or marks the question answered after reload.
    let (scripted, events_rx, handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: Vec::new(),
        })
        .on_steer(|_| SteerOutcome::Unsupported)
        .build();

    let opened = ActiveChatHarness::new("chat-edit-queued-q", "ws-struct", ProviderType::Codex)
        .with_client(Arc::new(scripted), events_rx)
        .open_empty()
        .await;
    let active = opened.active;

    active
        .submit_prompt("busy turn".into(), vec![], vec![])
        .await
        .expect("start busy turn");
    wait_phase(&active, ChatPhase::Prompting).await;

    handle.emit(ClientEvent::AsyncQuestionMessage {
        message_id: "msg-edit".into(),
        text: "Deploy target?".into(),
        prompt: async_question_prompt(
            "msg-edit",
            vec![question_field(
                "q_0",
                "Deploy target?",
                QuestionFieldType::Text,
                true,
            )],
        ),
    });

    wait_pending_question(&active).await;

    active
        .respond_question(
            "async-msg:msg-edit",
            QuestionDecision::Accepted {
                answers: BTreeMap::from([("q_0".to_string(), json!("Staging"))]),
            },
        )
        .await
        .expect("enqueue async reply");

    let queued = active.slots().queued_prompts.expect("queued prompt");
    let queued_id = queued[0].id.clone();
    assert!(queued[0].async_question_replies.is_some());

    assert!(
        active
            .update_queued_prompt(
                &queued_id,
                "Cancel deployment".to_string(),
                Vec::new(),
                Vec::new(),
            )
            .await
            .expect("edit queued prompt")
    );

    let latch = timeout(Duration::from_secs(2), handle.next_latch())
        .await
        .expect("busy turn latch");
    latch.end_turn();
    wait_phase(&active, ChatPhase::Ready).await;

    let snap = active.snapshot(None).await;

    let last_user = snap
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            TranscriptItem::UserMessage(user) => Some(user),
            _ => None,
        })
        .expect("drained edited prompt");

    assert_eq!(last_user.text, "Cancel deployment");
    assert_eq!(last_user.async_question_replies, None);

    let answered = collect_answered_async_questions(&snap.items);
    assert!(!is_async_question_message_answered(
        &answered, "msg-edit", 1
    ));

    let sent = handle.recorded_prompts();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].text, "Cancel deployment");
    assert_eq!(sent[1].async_question_replies, None);

    active.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_switch_thought_sync_normalizes_prefixed_model_slug() {
    use nmd_agent_core::agent_client::BoxFuture;
    use nmd_agent_core::test_support::TestAgentClient;
    use nmd_protocol::provider::DiscoveredProviderModel;
    use nmd_storage::provider::{
        HarnessOptions, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy, ProviderConfig,
        ProviderModelSettings, ThoughtLevelOption,
    };
    use parking_lot::Mutex;

    struct RecordingConfigClient {
        calls: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl TestAgentClient for RecordingConfigClient {
        fn set_config_option(
            &self,
            _id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            self.calls.lock().push((config_id.clone(), value.clone()));

            let current_model = if config_id == "model" {
                value.clone()
            } else {
                "niumadev-custom/deepseek-reasoner".to_string()
            };

            let current_thought = if config_id == "thought_level" {
                value
            } else {
                "low".to_string()
            };

            Box::pin(async move {
                Ok(vec![
                    ChatConfigOption::select(
                        "model",
                        "Model",
                        current_model,
                        vec![ConfigSelectOption::new(
                            "niumadev-custom/deepseek-reasoner",
                            "DeepSeek Reasoner",
                        )],
                    ),
                    ChatConfigOption::select(
                        "thought_level",
                        "Thought",
                        current_thought,
                        vec![
                            ConfigSelectOption::new("low", "Low"),
                            ConfigSelectOption::new("high", "High"),
                        ],
                    ),
                ])
            })
        }
    }

    let dsh_mock = MockHarness::new(ProviderType::Dsh).with_normalize_current_model_slug(|slug| {
        slug.strip_prefix("niumadev-custom/")
            .unwrap_or(slug)
            .to_string()
    });
    let harnesses = Arc::new(HarnessRegistry::from_harnesses(vec![Arc::new(dsh_mock)]));

    let calls = Arc::new(Mutex::new(Vec::new()));
    let client: SharedAgentClient = Arc::new(RecordingConfigClient {
        calls: Arc::clone(&calls),
    });
    let (_tx, events_rx) = mpsc::unbounded_channel();

    let harness = ActiveChatHarness::new("chat-norm-slug", "ws-norm-slug", ProviderType::Dsh)
        .with_provider_id("dsh-custom")
        .with_harnesses(harnesses)
        .with_client(client, events_rx);

    let mut model_thought_specs = BTreeMap::new();

    model_thought_specs.insert(
        "deepseek-reasoner".to_string(),
        ModelThoughtLevelSpec {
            supported: ModelThoughtLevelsPolicy::Custom {
                levels: vec![ThoughtLevelOption {
                    value: "high".to_string(),
                    label: Some("High".to_string()),
                    description: None,
                }],
            },
            default_level: Some("high".to_string()),
        },
    );

    let provider = ProviderConfig {
        id: ProviderId::from("dsh-custom"),
        name: "DSH Custom".to_string(),
        icon: "dsh".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: false,
        options: HarnessOptions::default_for(ProviderType::Dsh),
        env: Vec::new(),
        models: Some(ProviderModelSettings {
            model_thought_specs,
            ..ProviderModelSettings::default()
        }),
        prompt_cache_ttl: None,
        sort_order: 0,
    };

    harness
        .db
        .write(move |db| {
            db.upsert_provider(&provider, 1)?;

            db.set_provider_model_cache(
                &ProviderId::from("dsh-custom"),
                &[DiscoveredProviderModel {
                    slug: "deepseek-reasoner".to_string(),
                    name: "DeepSeek Reasoner".to_string(),
                    description: None,
                    is_default: None,
                    options: None,
                }],
                1,
            )?;

            Ok(())
        })
        .await
        .expect("seed provider and model cache");

    let opened = harness.open_empty().await;
    let active = opened.active;

    active
        .set_config_option(
            "model".to_string(),
            "niumadev-custom/deepseek-reasoner".to_string(),
        )
        .await
        .expect("switch model");

    let recorded = calls.lock().clone();

    assert_eq!(
        recorded,
        vec![
            (
                "model".to_string(),
                "niumadev-custom/deepseek-reasoner".to_string(),
            ),
            ("thought_level".to_string(), "high".to_string()),
        ]
    );

    active.close().await;
}
