use std::collections::BTreeMap;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::QuestionDecision;
use nmd_chat::error::ChatError;
use nmd_chat_core::parse_async_question_reply_message;
use nmd_protocol::chat::{
    ChatPhase, QuestionPromptDeliveryMode, QuestionPromptSource, RewindScope, TranscriptItem,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::fake_server::FakeCodexState;
use super::setup_codex_harness;
use crate::common::{
    DEFAULT_WAIT, snapshot, wait_for_assistant_contains, wait_for_question, wait_for_turn_count,
    wait_until, wait_until_phase,
};

#[tokio::test]
async fn async_question_rejects_incomplete_and_duplicate_answers_and_allows_retry() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(60),
        "",
    )
    .await;
    let fake = &harness.state.fake;

    let chat = harness.create_chat(Some("Question retry"), false).await;
    let chat_id = chat.chat_id();

    harness.submit(&chat_id, "async_question_mid_turn").await;
    let q_id = wait_for_question(&chat).await;

    let answer = |deadline: Option<Value>| {
        let mut answers = BTreeMap::from([("q_0".to_string(), json!("Staging"))]);

        if let Some(value) = deadline {
            answers.insert("q_1".into(), value);
        }

        harness
            .runtime
            .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
    };

    for incomplete in [
        None,
        Some(json!("  ")),
        Some(Value::Null),
        Some(json!([null])),
        Some(json!({"text":"Friday"})),
        Some(json!(false)),
        Some(json!(0)),
    ] {
        let err = answer(incomplete).await.unwrap_err();
        assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    }

    let answers = BTreeMap::from([
        ("q_0".into(), json!(["Staging"])),
        ("q_1".into(), json!("Friday")),
    ]);

    let err = harness
        .runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .unwrap_err();
    assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    assert_eq!(wait_for_question(&chat).await, q_id);
    assert!(fake.turn_steer_params.lock().is_empty());

    *fake.reject_next_steer_error.lock() = Some("Try again".into());
    assert!(answer(Some(json!("Friday"))).await.is_err());
    assert_eq!(wait_for_question(&chat).await, q_id);

    fake.delay_steer_ack.store(true, Ordering::Relaxed);
    harness.submit(&chat_id, "next").await;
    let (first, second) =
        tokio::join!(biased; answer(Some(json!("Friday"))), answer(Some(json!("Friday"))));
    first.unwrap();
    assert_eq!(second.unwrap_err().code(), DomainErrorCode::Busy);

    let steers = fake.turn_steer_params.lock().clone();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["expectedTurnId"], json!("turn-1"));
    let parsed_steer =
        parse_async_question_reply_message(steers[0]["input"][0]["text"].as_str().unwrap())
            .expect("codex steer markup");
    assert_eq!(parsed_steer.len(), 2);
    assert_eq!(parsed_steer[0].answer, "Staging");
    assert_eq!(parsed_steer[1].answer, "Friday");

    assert_steer_before_completion(
        &chat,
        "Which environment should I deploy to?\nStaging\n\nWhat deadline should I target?\nFriday",
    )
    .await;

    assert!(
        snapshot(&chat)
            .await
            .slots
            .pending_questions
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn queued_question_allows_retry_only_after_the_reply_is_discarded() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(60),
        "",
    )
    .await;
    let fake = &harness.state.fake;

    let chat = harness.create_chat(Some("Queued answers"), false).await;
    let id = chat.chat_id();

    harness.submit(&id, "async_question_mid_turn").await;
    let request = wait_for_question(&chat).await;
    let reopen = || harness.runtime.reopen_async_question(&id, "async-mid-1");

    let submit = || {
        harness.runtime.respond_question(
            &id,
            &request,
            QuestionDecision::Accepted {
                answers: BTreeMap::from([
                    ("q_0".into(), json!("Staging")),
                    ("q_1".into(), json!("Friday")),
                ]),
            },
        )
    };

    let queue_reply = || async {
        *fake.reject_next_steer_error.lock() = Some("cannot steer".into());
        submit().await.unwrap();

        let queued = snapshot(&chat).await.slots.queued_prompts.unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(
            queued[0].async_question_message_id.as_deref(),
            Some("async-mid-1")
        );

        assert_eq!(
            reopen().await.unwrap_err().code(),
            DomainErrorCode::AlreadyResolved
        );
        assert_eq!(
            submit().await.unwrap_err().code(),
            DomainErrorCode::AlreadyResolved
        );

        queued.into_iter().next().unwrap()
    };

    let item = queue_reply().await;

    assert!(
        harness
            .runtime
            .remove_queued_prompt(&id, &item.id)
            .await
            .unwrap()
    );

    reopen().await.unwrap();
    let item = queue_reply().await;

    harness
        .runtime
        .update_queued_prompt(&id, &item.id, item.text, vec![], vec![])
        .await
        .unwrap();

    assert_eq!(
        reopen().await.unwrap_err().code(),
        DomainErrorCode::AlreadyResolved
    );

    harness
        .runtime
        .update_queued_prompt(&id, &item.id, "replacement".into(), vec![], vec![])
        .await
        .unwrap();

    reopen().await.unwrap();
    harness.runtime.clear_queue(&id).unwrap();
    queue_reply().await;
    harness.runtime.clear_queue(&id).unwrap();
    reopen().await.unwrap();
    let item = queue_reply().await;

    harness
        .runtime
        .steer_prompt(&id, "continue".into(), vec![], vec![])
        .await
        .unwrap();

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert_eq!(
        reopen().await.unwrap_err().code(),
        DomainErrorCode::AlreadyResolved
    );

    let inputs = fake.turn_inputs.lock().clone();
    assert_eq!(inputs.len(), 2);
    assert!(!item.text.contains("<send_user_message_question_reply>"));

    let parsed_queued = parse_async_question_reply_message(
        inputs[1][0]["text"]
            .as_str()
            .expect("codex queued turn text"),
    )
    .expect("codex queued turn markup");
    assert_eq!(parsed_queued.len(), 2);
    assert_eq!(parsed_queued[0].answer, "Staging");
    assert_eq!(parsed_queued[1].answer, "Friday");

    // Rewinding past the queued answer turn restores the ability to reopen and re-answer.
    harness
        .rewind_chat(id.clone(), 2, RewindScope::ConversationOnly, false)
        .await
        .unwrap();

    reopen().await.unwrap();
    assert_eq!(wait_for_question(&chat).await, request);
    harness.shutdown().await;
}

async fn assert_steer_before_completion(chat: &Arc<ActiveChat>, text: &str) {
    wait_for_turn_count(chat, 2).await;
    let snap = snapshot(chat).await;

    let position = |predicate: &dyn Fn(&TranscriptItem) -> bool| {
        snap.items
            .iter()
            .position(predicate)
            .expect("missing turn item")
    };

    let steer = position(
        &|item| matches!(item, TranscriptItem::UserMessage(m) if m.turn == 1 && m.text == text),
    );
    let completed = position(&|item| matches!(item, TranscriptItem::TurnStatus(s) if s.turn == 1));
    let next = position(
        &|item| matches!(item, TranscriptItem::UserMessage(m) if m.turn == 2 && m.text == "next"),
    );
    assert!(steer < completed && completed < next);
}

#[tokio::test]
async fn delayed_direct_and_queued_steers_commit_before_the_next_turn() {
    for from_queue in [false, true] {
        let state = FakeCodexState::new(Duration::ZERO);
        state.delay_steer_ack.store(true, Ordering::Relaxed);
        let harness = setup_codex_harness(state, Duration::from_secs(60), "").await;

        let chat = harness.create_chat(Some("Steer ordering"), false).await;
        let id = chat.chat_id();

        harness.submit(&id, "steerable_turn").await;

        wait_until("turn-1 steer waiter", DEFAULT_WAIT, || {
            harness
                .state
                .fake
                .turn_steer_waiters
                .lock()
                .contains_key("turn-1")
        })
        .await;

        harness.submit(&id, "next").await;

        if from_queue {
            harness.submit(&id, "steer").await;
            let snap = snapshot(&chat).await;
            let item = snap.slots.queued_prompts.as_ref().unwrap().last().unwrap();

            harness
                .runtime
                .steer_queued_prompt(&id, &item.id)
                .await
                .unwrap();
        } else {
            harness
                .runtime
                .steer_prompt(&id, "steer".into(), vec![], vec![])
                .await
                .unwrap();
        }

        assert_steer_before_completion(&chat, "steer").await;
        harness.shutdown().await;
    }
}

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

#[tokio::test]
async fn codex_native_mid_turn_steer_and_optional_user_input() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(60),
        "",
    )
    .await;
    let fake = &harness.state.fake;

    let chat = harness.create_chat(Some("Steer & Optional"), false).await;
    let chat_id = chat.chat_id();

    // 1. Regular mid-turn steer uses native Codex `turn/steer` without cancelling the turn.
    harness.submit(&chat_id, "steerable_turn").await;
    wait_for_assistant_contains(&chat, "Running steerable work").await;

    harness
        .runtime
        .steer_prompt(
            &chat_id,
            "Prioritize tests first".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("native steer_prompt");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert!(
        fake.interrupts.lock().is_empty(),
        "Codex steer_prompt must use turn/steer instead of turn/interrupt"
    );
    let steers = fake.turn_steer_params.lock().clone();
    assert_eq!(steers.len(), 1);
    assert_eq!(
        steers[0]["input"][0]["text"],
        json!("Prioritize tests first")
    );

    // 2. `item/tool/requestUserInput` with `isBlocking: false` normalizes to Optional mode and
    // skipping sends empty `{ "answers": {} }` back to Codex.
    harness.submit(&chat_id, "optional_question_turn").await;
    let opt_id = wait_for_question(&chat).await;

    let opt_prompt = snapshot(&chat)
        .await
        .slots
        .pending_questions
        .as_deref()
        .and_then(|list| list.first())
        .cloned()
        .expect("optional question prompt");

    assert_eq!(
        opt_prompt.delivery_mode,
        QuestionPromptDeliveryMode::Optional
    );

    harness
        .runtime
        .respond_question(&chat_id, &opt_id, QuestionDecision::Declined)
        .await
        .expect("skip optional question");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    assert_eq!(
        fake.server_replies.lock().get("205"),
        Some(&json!({ "answers": {} }))
    );
    harness.shutdown().await;
}
