use std::collections::BTreeMap;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::QuestionDecision;
use nmd_chat::error::ChatError;
use nmd_protocol::chat::{
    ChatPhase, QuestionPromptDeliveryMode, QuestionPromptSource, RewindScope, TranscriptItem,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::fake_server::FakeCodexState;
use super::{make_codex_provider, setup_codex_runtime};
use crate::common::{
    DEFAULT_WAIT, create_test_chat, rewind_chat_req, wait_for_assistant_contains,
    wait_for_question, wait_for_turn_count, wait_until, wait_until_phase,
};

#[tokio::test]
async fn async_question_rejects_incomplete_and_duplicate_answers_and_allows_retry() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_temp, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

    let chat = create_test_chat(
        &runtime,
        workspace_id,
        make_codex_provider("codex", "", true, Vec::new()),
        cwd,
        Some("Question retry"),
    )
    .await;
    let chat_id = chat.chat_id();

    runtime
        .submit_prompt(&chat_id, "async_question_mid_turn".into(), vec![], vec![])
        .await
        .unwrap();
    let q_id = wait_for_question(&chat).await;

    let answer = |deadline: Option<Value>| {
        let mut answers = BTreeMap::from([("q_0".to_string(), json!("Staging"))]);
        if let Some(value) = deadline {
            answers.insert("q_1".into(), value);
        }
        runtime.respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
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
    let err = runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .unwrap_err();
    assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    assert_eq!(wait_for_question(&chat).await, q_id);
    assert!(state.turn_steer_params.lock().is_empty());

    *state.reject_next_steer_error.lock() = Some("Try again".into());
    assert!(answer(Some(json!("Friday"))).await.is_err());
    assert_eq!(wait_for_question(&chat).await, q_id);

    state.delay_steer_ack.store(true, Ordering::Relaxed);
    runtime
        .submit_prompt(&chat_id, "next".into(), vec![], vec![])
        .await
        .unwrap();
    let (first, second) =
        tokio::join!(biased; answer(Some(json!("Friday"))), answer(Some(json!("Friday"))));
    first.unwrap();
    assert_eq!(second.unwrap_err().code(), DomainErrorCode::Busy);

    let steers = state.turn_steer_params.lock().clone();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["expectedTurnId"], json!("turn-1"));
    assert_steer_before_completion(&chat, steers[0]["input"][0]["text"].as_str().unwrap()).await;

    assert!(
        chat.attach(None)
            .await
            .0
            .slots
            .pending_questions
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn queued_question_allows_retry_only_after_the_reply_is_discarded() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_temp, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

    let chat = create_test_chat(
        &runtime,
        workspace_id,
        make_codex_provider("codex", "", true, Vec::new()),
        cwd,
        Some("Queued answers"),
    )
    .await;
    let id = chat.chat_id();

    runtime
        .submit_prompt(&id, "async_question_mid_turn".into(), vec![], vec![])
        .await
        .unwrap();
    let request = wait_for_question(&chat).await;
    let reopen = || runtime.reopen_async_question(&id, "async-mid-1");

    let submit = || {
        runtime.respond_question(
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
        *state.reject_next_steer_error.lock() = Some("cannot steer".into());
        submit().await.unwrap();

        let queued = chat.attach(None).await.0.slots.queued_prompts.unwrap();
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
    assert!(runtime.remove_queued_prompt(&id, &item.id).await.unwrap());

    reopen().await.unwrap();
    let item = queue_reply().await;
    runtime
        .update_queued_prompt(&id, &item.id, item.text, vec![], vec![])
        .await
        .unwrap();
    assert_eq!(
        reopen().await.unwrap_err().code(),
        DomainErrorCode::AlreadyResolved
    );

    runtime
        .update_queued_prompt(&id, &item.id, "replacement".into(), vec![], vec![])
        .await
        .unwrap();
    reopen().await.unwrap();
    runtime.clear_queue(&id).unwrap();
    queue_reply().await;
    runtime.clear_queue(&id).unwrap();
    reopen().await.unwrap();
    let item = queue_reply().await;

    runtime
        .steer_prompt(&id, "continue".into(), vec![], vec![])
        .await
        .unwrap();
    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert_eq!(
        reopen().await.unwrap_err().code(),
        DomainErrorCode::AlreadyResolved
    );

    let inputs = state.turn_inputs.lock().clone();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1][0]["text"], item.text);

    // Rewinding past the queued answer turn restores the ability to reopen and re-answer.
    runtime
        .rewind_chat(rewind_chat_req(
            id.clone(),
            make_codex_provider("codex", "", true, Vec::new()),
            2,
            RewindScope::ConversationOnly,
        ))
        .await
        .unwrap();

    reopen().await.unwrap();
    assert_eq!(wait_for_question(&chat).await, request);
    runtime.shutdown().await;
}

async fn assert_steer_before_completion(chat: &Arc<ActiveChat>, text: &str) {
    wait_for_turn_count(chat, 2).await;
    let snapshot = chat.attach(None).await.0;

    let position = |predicate: &dyn Fn(&TranscriptItem) -> bool| {
        snapshot
            .items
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
        let (_temp, workspace_id, cwd, _pool, runtime) =
            setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

        let chat = create_test_chat(
            &runtime,
            workspace_id,
            make_codex_provider("codex", "", true, Vec::new()),
            cwd,
            Some("Steer ordering"),
        )
        .await;
        let id = chat.chat_id();

        runtime
            .submit_prompt(&id, "steerable_turn".into(), vec![], vec![])
            .await
            .unwrap();
        wait_until("turn-1 steer waiter", DEFAULT_WAIT, || {
            state.turn_steer_waiters.lock().contains_key("turn-1")
        })
        .await;
        runtime
            .submit_prompt(&id, "next".into(), vec![], vec![])
            .await
            .unwrap();

        if from_queue {
            runtime
                .submit_prompt(&id, "steer".into(), vec![], vec![])
                .await
                .unwrap();
            let snapshot = chat.attach(None).await.0;

            let item = snapshot
                .slots
                .queued_prompts
                .as_ref()
                .unwrap()
                .last()
                .unwrap();
            runtime.steer_queued_prompt(&id, &item.id).await.unwrap();
        } else {
            runtime
                .steer_prompt(&id, "steer".into(), vec![], vec![])
                .await
                .unwrap();
        }

        assert_steer_before_completion(&chat, "steer").await;
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn codex_async_questions_mid_turn_steer_and_answer_later_lifecycle() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_temp, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

    let chat = create_test_chat(
        &runtime,
        workspace_id,
        make_codex_provider("codex", "", true, Vec::new()),
        cwd,
        Some("Async Q"),
    )
    .await;
    let chat_id = chat.chat_id();

    // 1. Mid-turn async question arrives without blocking the turn or switching to AwaitingPermission.
    runtime
        .submit_prompt(
            &chat_id,
            "async_question_mid_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit mid-turn async question");

    let q_id = wait_for_question(&chat).await;
    let (snap, _) = chat.attach(None).await;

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
    runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .expect("submit mid-turn async answers");
    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert!(
        state.interrupts.lock().is_empty(),
        "mid-turn async question answer must use turn/steer without interrupting turn"
    );

    let steers = state.turn_steer_params.lock().clone();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["expectedTurnId"], json!("turn-1"));
    assert_eq!(
        runtime
            .reopen_async_question(&chat_id, "async-mid-1")
            .await
            .unwrap_err()
            .code(),
        DomainErrorCode::AlreadyResolved
    );

    let steer_text = steers[0]["input"][0]["text"]
        .as_str()
        .expect("steer text payload");
    let parsed = nmd_chat_core::parse_async_question_reply_message(steer_text)
        .expect("valid <send_user_message_question_reply> block");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].answer, "Staging");
    assert_eq!(parsed[1].answer, "Friday");

    // 3. Async question emitted right before turn completion survives turn end and supports
    // dismiss ("Answer later") + reopen + answering after turn end via `turn/start`.
    runtime
        .submit_prompt(
            &chat_id,
            "async_question_after_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit after-turn async question");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (after_snap, _) = chat.attach(None).await;

    let after_q = after_snap
        .slots
        .pending_questions
        .as_deref()
        .and_then(|list| list.first())
        .expect("async question must survive turn completion");
    assert_eq!(after_q.question_request_id, "async-msg:async-after-1");

    runtime
        .respond_question(
            &chat_id,
            &after_q.question_request_id,
            QuestionDecision::Cancelled,
        )
        .await
        .expect("dismiss async question");

    let (dismissed_snap, _) = chat.attach(None).await;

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
    runtime.hibernate_chat(&chat_id).await;
    runtime.attach_chat(&chat_id, None).await.unwrap();
    let chat = runtime.get_active_chat(&chat_id).unwrap();
    runtime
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

    let failure = runtime
        .respond_question_with_resume(&chat_id, &reopened_id, reply(), |_, _| async {
            Err(ChatError::not_ready("Unable to resume"))
        })
        .await
        .unwrap_err();
    assert_eq!(failure.code(), DomainErrorCode::NotReady);
    assert_eq!(wait_for_question(&chat).await, reopened_id);

    let (started, waiting) = oneshot::channel();

    let interrupted =
        runtime.respond_question_with_resume(&chat_id, &reopened_id, reply(), |_, _| async move {
            started.send(()).unwrap();
            pending().await
        });

    tokio::select! {
        result = interrupted => panic!("unexpected resume result: {result:?}"),
        ready = waiting => ready.unwrap(),
    }
    assert!(!chat.is_live());
    assert_eq!(wait_for_question(&chat).await, reopened_id);

    runtime
        .respond_question(&chat_id, &reopened_id, reply())
        .await
        .expect("answer reopened async question");
    assert!(chat.is_live());
    wait_for_turn_count(&chat, 3).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let turn_inputs = state.turn_inputs.lock().clone();
    let last_turn_text = turn_inputs
        .last()
        .and_then(|input| input[0]["text"].as_str())
        .expect("turn/start text");
    let late_parsed = nmd_chat_core::parse_async_question_reply_message(last_turn_text)
        .expect("turn/start reply block");
    assert_eq!(late_parsed.len(), 1);
    assert_eq!(late_parsed[0].answer, "Yes");
    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_native_mid_turn_steer_and_optional_user_input() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_temp, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

    let chat = create_test_chat(
        &runtime,
        workspace_id,
        make_codex_provider("codex", "", true, Vec::new()),
        cwd,
        Some("Steer & Optional"),
    )
    .await;
    let chat_id = chat.chat_id();

    // 1. Regular mid-turn steer uses native Codex `turn/steer` without cancelling the turn.
    runtime
        .submit_prompt(
            &chat_id,
            "steerable_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("start steerable turn");

    wait_for_assistant_contains(&chat, "Running steerable work").await;

    runtime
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
        state.interrupts.lock().is_empty(),
        "Codex steer_prompt must use turn/steer instead of turn/interrupt"
    );
    let steers = state.turn_steer_params.lock().clone();
    assert_eq!(steers.len(), 1);
    assert_eq!(
        steers[0]["input"][0]["text"],
        json!("Prioritize tests first")
    );

    // 2. `item/tool/requestUserInput` with `isBlocking: false` normalizes to Optional mode and
    // skipping sends empty `{ "answers": {} }` back to Codex.
    runtime
        .submit_prompt(
            &chat_id,
            "optional_question_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("start optional question turn");

    let opt_id = wait_for_question(&chat).await;

    let opt_prompt = chat
        .attach(None)
        .await
        .0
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

    runtime
        .respond_question(&chat_id, &opt_id, QuestionDecision::Declined)
        .await
        .expect("skip optional question");
    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    assert_eq!(
        state.server_replies.lock().get("205"),
        Some(&json!({ "answers": {} }))
    );
    runtime.shutdown().await;
}
