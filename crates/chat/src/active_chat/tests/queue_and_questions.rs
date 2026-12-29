use std::collections::BTreeMap;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_chat_core::{is_async_question_message_answered, parse_async_question_reply_message};
use nmd_protocol::chat::{AsyncQuestionAnswer, QuestionFieldType, QueuedPromptItem};
use serde_json::json;
use tokio::time::{sleep, timeout};

use super::super::*;
use super::{ActiveChatHarness, async_question_prompt, question_field, wait_phase};
use crate::agent_client::{QuestionDecision, SteerOutcome};
use crate::test_support::{ScriptedAgentClient, TurnScript};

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
