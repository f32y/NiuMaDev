use std::collections::BTreeMap;
use std::future::pending;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_chat::agent_client::QuestionDecision;
use nmd_chat::error::ChatError;
use nmd_chat_core::parse_async_question_reply_message;
use nmd_protocol::chat::{
    ChatPhase, QuestionPromptDeliveryMode, QuestionPromptSource, TranscriptItem,
};
use serde_json::json;
use tokio::sync::oneshot;

use super::fake_server::FakeCodexState;
use super::setup_codex_harness;
use crate::common::{snapshot, wait_for_question, wait_for_turn_count, wait_until_phase};

#[tokio::test]
async fn codex_async_questions_mid_turn_steer_and_answer_later_lifecycle() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(60),
        "",
    )
    .await;
    let fake = &harness.state.fake;

    let chat = harness.create_chat(Some("Async Q"), false).await;
    let chat_id = chat.chat_id();

    // 1. Mid-turn async question arrives without blocking the turn or switching to AwaitingPermission.
    harness.submit(&chat_id, "async_question_mid_turn").await;
    let q_id = wait_for_question(&chat).await;
    let snap = snapshot(&chat).await;

    assert_eq!(
        snap.slots.phase,
        ChatPhase::Prompting,
        "async questions must not flip phase to AwaitingPermission"
    );

    let pending_q = snap
        .slots
        .pending_questions
        .as_deref()
        .and_then(|list| list.first())
        .expect("pending async question");

    assert_eq!(pending_q.question_request_id, "async-msg:async-mid-1");
    assert_eq!(pending_q.source, QuestionPromptSource::AsyncMessage);
    assert_eq!(pending_q.delivery_mode, QuestionPromptDeliveryMode::Async);
    assert_eq!(pending_q.source_message_id.as_deref(), Some("async-mid-1"));
    assert_eq!(pending_q.questions.len(), 2);
    assert!(snap.items.iter().any(|item| matches!(
        item,
        TranscriptItem::AssistantMessage(msg)
            if msg.async_questions.as_ref().is_some_and(|aq| aq.message_id == "async-mid-1")
    )));

    // 2. Submitting whole-batch answers mid-turn sends real JSON-RPC `turn/steer` (no interrupt).
    let answers = BTreeMap::from([
        ("q_0".to_string(), json!("Staging")),
        ("q_1".to_string(), json!("Friday")),
    ]);

    harness
        .runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .expect("submit mid-turn async answers");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert!(
        fake.interrupts.lock().is_empty(),
        "mid-turn async question answer must use turn/steer without interrupting turn"
    );

    let steers = fake.turn_steer_params.lock().clone();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["expectedTurnId"], json!("turn-1"));
    assert_eq!(
        harness
            .runtime
            .reopen_async_question(&chat_id, "async-mid-1")
            .await
            .unwrap_err()
            .code(),
        DomainErrorCode::AlreadyResolved
    );

    let steer_text = steers[0]["input"][0]["text"]
        .as_str()
        .expect("steer text payload");
    let parsed = parse_async_question_reply_message(steer_text)
        .expect("valid <send_user_message_question_reply> block");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].answer, "Staging");
    assert_eq!(parsed[1].answer, "Friday");

    // 3. Async question emitted right before turn completion survives turn end and supports
    // dismiss ("Answer later") + reopen + answering after turn end via `turn/start`.
    harness
        .submit_and_wait(&chat, "async_question_after_turn", 2)
        .await;

    let after_snap = snapshot(&chat).await;

    let after_q = after_snap
        .slots
        .pending_questions
        .as_deref()
        .and_then(|list| list.first())
        .expect("async question must survive turn completion");
    assert_eq!(after_q.question_request_id, "async-msg:async-after-1");

    harness
        .runtime
        .respond_question(
            &chat_id,
            &after_q.question_request_id,
            QuestionDecision::Cancelled,
        )
        .await
        .expect("dismiss async question");

    let dismissed_snap = snapshot(&chat).await;

    assert!(
        dismissed_snap
            .slots
            .pending_questions
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    );
    assert!(
        !dismissed_snap
            .items
            .iter()
            .any(|item| matches!(item, TranscriptItem::QuestionAnswer(_))),
        "deferring an async question must not emit a Cancelled Q&A receipt"
    );

    // A historical question can be reopened without launching a client.
    harness.runtime.hibernate_chat(&chat_id).await;
    harness.runtime.attach_chat(&chat_id, None).await.unwrap();
    let chat = harness.runtime.get_active_chat(&chat_id).unwrap();

    harness
        .runtime
        .reopen_async_question(&chat_id, "async-after-1")
        .await
        .expect("reopen async question");

    let reopened_id = wait_for_question(&chat).await;
    assert_eq!(reopened_id, "async-msg:async-after-1");
    assert!(!chat.is_live());

    let late_answers = BTreeMap::from([("q_0".to_string(), json!("Yes"))]);
    let reply = || QuestionDecision::Accepted {
        answers: late_answers.clone(),
    };

    let failure = harness
        .runtime
        .respond_question_with_resume(&chat_id, &reopened_id, reply(), |_, _| async {
            Err(ChatError::not_ready("Unable to resume"))
        })
        .await
        .unwrap_err();
    assert_eq!(failure.code(), DomainErrorCode::NotReady);
    assert_eq!(wait_for_question(&chat).await, reopened_id);

    let (started, waiting) = oneshot::channel();

    let interrupted = harness.runtime.respond_question_with_resume(
        &chat_id,
        &reopened_id,
        reply(),
        |_, _| async move {
            started.send(()).unwrap();
            pending().await
        },
    );

    tokio::select! {
        result = interrupted => panic!("unexpected resume result: {result:?}"),
        ready = waiting => ready.unwrap(),
    }
    assert!(!chat.is_live());
    assert_eq!(wait_for_question(&chat).await, reopened_id);

    harness
        .runtime
        .respond_question(&chat_id, &reopened_id, reply())
        .await
        .expect("answer reopened async question");

    assert!(chat.is_live());
    wait_for_turn_count(&chat, 3).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let turn_inputs = fake.turn_inputs.lock().clone();
    let last_turn_text = turn_inputs
        .last()
        .and_then(|input| input[0]["text"].as_str())
        .expect("turn/start text");
    let late_parsed =
        parse_async_question_reply_message(last_turn_text).expect("turn/start reply block");
    assert_eq!(late_parsed.len(), 1);
    assert_eq!(late_parsed[0].answer, "Yes");

    // Persisted transcript items stay markup-free while holding structured answers.
    let final_snap = snapshot(&chat).await;

    let last_user = final_snap
        .items
        .iter()
        .rev()
        .find_map(|item| match item {
            TranscriptItem::UserMessage(user) => Some(user),
            _ => None,
        })
        .expect("persisted user reply");

    assert!(
        !last_user
            .text
            .contains("<send_user_message_question_reply>"),
        "persisted UserMessageItem.text must stay plain text without Codex markup"
    );
    assert_eq!(
        last_user
            .async_question_replies
            .as_ref()
            .and_then(|list| list.first())
            .map(|a| a.answer.as_str()),
        Some("Yes")
    );

    harness.shutdown().await;
}
