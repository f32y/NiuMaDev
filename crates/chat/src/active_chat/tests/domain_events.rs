use std::thread;
use std::time::Duration;

use nmd_protocol::chat::{
    ArtifactType, BackgroundTaskStatus, QuestionFieldType, QuestionPrompt,
    QuestionPromptDeliveryMode, QuestionPromptSource, TurnOutcome, UrlPrompt,
};
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout};

use super::super::*;
use super::{
    ActiveChatHarness, async_question_prompt, bg_task, perm_prompt, question_field, wait_phase,
};
use crate::agent_client::{
    ArtifactUpsertData, ClientSessionPolicy, PromptOutcome, PromptStopReason, QuestionDecision,
    TranscriptEvent,
};
use crate::host_events::{HostAttentionEvent, HostAttentionType, HostEvent, HostEventBus};
use crate::test_support::{ScriptedAgentClient, TurnScript};

fn drain_events(rx: &mut broadcast::Receiver<HostEvent>) -> Vec<HostEvent> {
    let mut out = Vec::new();

    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }

    out
}

fn collect_settled(events: &[HostEvent]) -> Vec<(TurnOutcome, String)> {
    events
        .iter()
        .filter_map(|ev| match ev {
            HostEvent::TurnSettled {
                outcome,
                assistant_text,
                ..
            } => Some((*outcome, assistant_text.clone())),
            _ => None,
        })
        .collect()
}

fn collect_attentions(events: &[HostEvent]) -> Vec<HostAttentionEvent> {
    events
        .iter()
        .filter_map(|ev| match ev {
            HostEvent::Attention(att) => Some((**att).clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn direct_turn_settled_extracts_assistant_text_ignores_thoughts_and_auth_required() {
    let bus = HostEventBus::new();
    let mut rx = bus.subscribe();

    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    "Hello".to_string(),
                )),
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    " world".to_string(),
                )),
                ClientEvent::main_transcript(TranscriptEvent::ThoughtTextDelta(
                    "secret reasoning".to_string(),
                )),
                ClientEvent::main_transcript(TranscriptEvent::ThoughtTextDelta(
                    " ignored".to_string(),
                )),
            ],
            PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            },
        ))
        .on_next_turn(TurnScript::Fail(ChatError::internal("upstream timeout")))
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![ClientEvent::main_transcript(
                TranscriptEvent::AssistantTextDelta("partial".to_string()),
            )],
            PromptOutcome {
                stop_reason: PromptStopReason::Cancelled,
                usage: None,
            },
        ))
        .on_next_turn(TurnScript::Fail(ChatError::auth_required(
            "401 unauthorized",
        )))
        .build();

    let opened = ActiveChatHarness::new("chat-domain", "ws-bot", ProviderType::Claude)
        .without_seed()
        .with_title("Scout")
        .with_initial_slots(ViewSlots {
            phase: ChatPhase::Idle,
            ..ViewSlots::default()
        })
        .with_host_events(bus)
        .open()
        .await;
    let active = opened.active;

    // Idle -> Ready on attach_client must emit summary change with zero TurnSettled or Attention.
    active
        .attach_client(
            ExternalChatId::from("ext-domain"),
            ClientCapabilities::default(),
            Arc::new(scripted),
            events_rx,
        )
        .await;

    let attach_events = drain_events(&mut rx);
    assert!(collect_settled(&attach_events).is_empty());
    assert!(collect_attentions(&attach_events).is_empty());
    assert!(
        attach_events
            .iter()
            .any(|ev| matches!(ev, HostEvent::ChatSummaryChanged { chat_id } if chat_id.as_str() == "chat-domain"))
    );

    // Turn 1: Assistant text merged and thoughts excluded.
    active
        .submit_prompt("Hi".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 1");
    wait_phase(&active, ChatPhase::Ready).await;

    let turn1_events = drain_events(&mut rx);
    assert_eq!(
        collect_settled(&turn1_events),
        vec![(TurnOutcome::Completed, "Hello world".to_string())]
    );
    let turn1_att = collect_attentions(&turn1_events);
    assert_eq!(turn1_att.len(), 1);
    assert_eq!(turn1_att[0].ty, HostAttentionType::TurnFinished);
    assert_eq!(turn1_att[0].chat_title, "Scout");
    assert_eq!(turn1_att[0].body, "Hello world");

    // Turn 2: Error turn clears prior assistant text and emits TurnFailed.
    active
        .submit_prompt("Run".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 2");
    wait_phase(&active, ChatPhase::Error).await;

    let turn2_events = drain_events(&mut rx);
    assert_eq!(
        collect_settled(&turn2_events),
        vec![(TurnOutcome::Error, String::new())]
    );
    let turn2_att = collect_attentions(&turn2_events);
    assert_eq!(turn2_att.len(), 1);
    assert_eq!(turn2_att[0].ty, HostAttentionType::TurnFailed);
    assert_eq!(turn2_att[0].body, "upstream timeout");

    // Turn 3: Cancelled turn emits TurnSettled(Cancelled) with zero attention.
    active
        .submit_prompt("Cancel me".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 3");
    wait_phase(&active, ChatPhase::Ready).await;

    let turn3_events = drain_events(&mut rx);
    assert_eq!(
        collect_settled(&turn3_events),
        vec![(TurnOutcome::Cancelled, "partial".to_string())]
    );
    assert!(collect_attentions(&turn3_events).is_empty());

    // Turn 4: AuthRequired emits TurnSettled(Error) with zero TurnFailed attention.
    active
        .submit_prompt("Auth fail".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit turn 4");
    wait_phase(&active, ChatPhase::AuthRequired).await;

    let turn4_events = drain_events(&mut rx);
    assert_eq!(
        collect_settled(&turn4_events),
        vec![(TurnOutcome::Error, String::new())]
    );
    assert!(collect_attentions(&turn4_events).is_empty());

    active.close().await;
}

#[tokio::test]
async fn cancelling_background_wait_emits_cancelled_without_turn_finished_attention() {
    let bus = HostEventBus::new();
    let mut rx = bus.subscribe();

    let (scripted, events_rx, _handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![
                ClientEvent::BackgroundTaskUpserted(bg_task(
                    "conv-bg/task-1",
                    "cargo test",
                    "cargo test",
                    BackgroundTaskStatus::Running,
                    false,
                )),
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    "Running in background...".to_string(),
                )),
            ],
            PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            },
        ))
        .build();

    let opened = ActiveChatHarness::new("chat-bg-domain", "ws-bg", ProviderType::Antigravity)
        .with_session_policy(ClientSessionPolicy {
            supports_reactive_background_activity: true,
            awaits_background_work_after_turn: true,
            ..ClientSessionPolicy::default()
        })
        .without_seed()
        .with_title("Build")
        .with_client(Arc::new(scripted), events_rx)
        .with_host_events(bus)
        .open()
        .await;
    let active = opened.active;

    active
        .submit_prompt("Run long job".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit prompt");
    sleep(Duration::from_millis(80)).await;
    assert_eq!(active.phase(), ChatPhase::Prompting);

    let while_waiting = drain_events(&mut rx);
    assert!(collect_settled(&while_waiting).is_empty());
    assert!(collect_attentions(&while_waiting).is_empty());

    active.cancel_turn().await.expect("cancel background wait");
    assert_eq!(active.phase(), ChatPhase::Ready);

    let cancel_events = drain_events(&mut rx);

    assert_eq!(
        collect_settled(&cancel_events),
        vec![(
            TurnOutcome::Cancelled,
            "Running in background...".to_string()
        )]
    );
    assert!(
        collect_attentions(&cancel_events).is_empty(),
        "cancelling background wait must never emit TurnFinished attention"
    );

    active.close().await;
}

#[tokio::test]
async fn disconnect_and_error_transitions_emit_expected_host_events_including_off_tokio_thread() {
    let bus = HostEventBus::new();
    let mut rx = bus.subscribe();

    let (scripted, events_rx, handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::HoldUntilLatch {
            on_start: vec![ClientEvent::main_transcript(
                TranscriptEvent::AssistantTextDelta("In flight".to_string()),
            )],
        })
        .build();

    let opened = ActiveChatHarness::new("chat-disc", "ws-disc", ProviderType::Claude)
        .without_seed()
        .with_title("Ops")
        .with_client(Arc::new(scripted), events_rx)
        .with_host_events(bus.clone())
        .open()
        .await;
    let active = opened.active;

    active
        .submit_prompt("Start".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit");
    let _latch = timeout(Duration::from_secs(2), handle.next_latch())
        .await
        .expect("latch acquired");
    active.drain_pending_events().await;
    let _ = drain_events(&mut rx);

    // Disconnect during an active turn emits TurnSettled(Error) and TurnFailed attention.
    handle.emit(ClientEvent::Disconnected {
        reason: "process crashed".to_string(),
    });
    wait_phase(&active, ChatPhase::Error).await;

    let disc_events = drain_events(&mut rx);
    assert_eq!(
        collect_settled(&disc_events),
        vec![(TurnOutcome::Error, "In flight".to_string())]
    );
    let disc_att = collect_attentions(&disc_events);
    assert_eq!(disc_att.len(), 1);
    assert_eq!(disc_att[0].ty, HostAttentionType::TurnFailed);
    assert_eq!(disc_att[0].body, "process crashed");

    // Repeated mark_error while already in Error must not duplicate TurnFailed attention.
    active.mark_error("still broken".to_string());
    active.drain_pending_events().await;
    assert!(collect_attentions(&drain_events(&mut rx)).is_empty());

    // Disconnect while Ready emits ErrorEntered attention with zero TurnSettled.
    let (scripted2, events_rx2, handle2) = ScriptedAgentClient::builder().build();

    active
        .attach_client(
            ExternalChatId::from("ext-disc-2"),
            ClientCapabilities::default(),
            Arc::new(scripted2),
            events_rx2,
        )
        .await;

    let _ = drain_events(&mut rx);

    handle2.emit(ClientEvent::Disconnected {
        reason: "idle socket closed".to_string(),
    });
    wait_phase(&active, ChatPhase::Error).await;

    let idle_disc_events = drain_events(&mut rx);
    assert!(collect_settled(&idle_disc_events).is_empty());
    let idle_disc_att = collect_attentions(&idle_disc_events);
    assert_eq!(idle_disc_att.len(), 1);
    assert_eq!(idle_disc_att[0].ty, HostAttentionType::TurnFailed);
    assert_eq!(idle_disc_att[0].body, "idle socket closed");

    active.close().await;

    // Direct emission from a non-Tokio OS thread requires no Tokio runtime or observer task.
    let opened_off_thread =
        ActiveChatHarness::new("chat-off-thread", "ws-off", ProviderType::Claude)
            .without_seed()
            .with_title("UI Thread")
            .with_host_events(bus)
            .open()
            .await;
    let active_off_thread = opened_off_thread.active;
    let _ = drain_events(&mut rx);

    let active_for_thread = Arc::clone(&active_off_thread);

    thread::spawn(move || {
        assert!(TokioHandle::try_current().is_err());
        active_for_thread.mark_error("spawn failed".to_string());
    })
    .join()
    .expect("join off-thread");

    wait_phase(&active_off_thread, ChatPhase::Error).await;
    active_off_thread.drain_pending_events().await;

    let off_thread_att = collect_attentions(&drain_events(&mut rx));
    assert_eq!(off_thread_att.len(), 1);
    assert_eq!(off_thread_att[0].ty, HostAttentionType::TurnFailed);
    assert_eq!(off_thread_att[0].chat_id.as_str(), "chat-off-thread");
    assert_eq!(off_thread_att[0].body, "spawn failed");

    active_off_thread.close().await;
}

#[tokio::test]
async fn interactions_artifact_review_and_reopen_async_question_emit_accurate_attentions() {
    let bus = HostEventBus::new();
    let mut rx = bus.subscribe();
    let (events_tx, events_rx) = mpsc::unbounded_channel();

    let opened = ActiveChatHarness::new("chat-interact", "ws-int", ProviderType::Antigravity)
        .without_seed()
        .with_title("Reviewer")
        .with_events_rx(events_rx)
        .with_host_events(bus)
        .open()
        .await;
    let active = opened.active;

    // 1. Auto-approved full-access permission must NOT emit ApprovalNeeded.
    active
        .with_supervisor_for_test(|sup| {
            sup.config.full_access_active = true;
        })
        .await;

    let (auto_tx, auto_rx) = oneshot::channel();
    let _ = events_tx.send(ClientEvent::PermissionRequested {
        prompt: perm_prompt("perm-auto", "Run ls", None, true),
        responder: auto_tx,
    });
    active.drain_pending_events().await;
    assert!(auto_rx.await.is_ok());
    assert!(collect_attentions(&drain_events(&mut rx)).is_empty());

    // 2. Queued permission emits ApprovalNeeded; question permission emits QuestionAsked.
    active
        .with_supervisor_for_test(|sup| {
            sup.config.full_access_active = false;
        })
        .await;

    let (perm_tx, _perm_rx) = oneshot::channel();
    let _ = events_tx.send(ClientEvent::PermissionRequested {
        prompt: perm_prompt("perm-1", "Run cargo build", None, false),
        responder: perm_tx,
    });

    let mut q_perm = perm_prompt("perm-2", "Confirm overwrite?", None, false);
    q_perm.is_question = true;
    let (q_perm_tx, _q_perm_rx) = oneshot::channel();
    let _ = events_tx.send(ClientEvent::PermissionRequested {
        prompt: q_perm,
        responder: q_perm_tx,
    });

    // 3. Blocking question and URL elicitation emit QuestionAsked.
    let (q_tx, _q_rx) = oneshot::channel();

    let _ = events_tx.send(ClientEvent::QuestionRequested {
        prompt: QuestionPrompt {
            question_request_id: "q-1".to_string(),
            source: QuestionPromptSource::ElicitationForm,
            delivery_mode: QuestionPromptDeliveryMode::Blocking,
            source_message_id: None,
            tool_call_id: None,
            message: Some("Fallback".to_string()),
            questions: vec![question_field(
                "env",
                "Pick target env",
                QuestionFieldType::Text,
                true,
            )],
            subagent_id: None,
            subagent_label: None,
        },
        responder: q_tx,
    });

    let (url_tx, _url_rx) = oneshot::channel();

    let _ = events_tx.send(ClientEvent::UrlRequested {
        prompt: UrlPrompt {
            elicitation_request_id: "url-1".to_string(),
            elicitation_id: "elicit-1".to_string(),
            url: "https://example.com/auth".to_string(),
            display_host: "example.com".to_string(),
            message: "Sign in to continue".to_string(),
            tool_call_id: None,
            subagent_id: None,
            subagent_label: None,
        },
        responder: url_tx,
    });

    active.drain_pending_events().await;

    let att = collect_attentions(&drain_events(&mut rx));

    assert_eq!(att.len(), 4);
    assert_eq!(att[0].ty, HostAttentionType::ApprovalNeeded);
    assert_eq!(att[0].title, "Reviewer · Approval needed");
    assert_eq!(att[0].body, "Run cargo build");
    assert_eq!(att[1].ty, HostAttentionType::QuestionAsked);
    assert_eq!(att[1].body, "Confirm overwrite?");
    assert_eq!(att[2].ty, HostAttentionType::QuestionAsked);
    assert_eq!(att[2].title, "Reviewer · Question");
    assert_eq!(att[2].body, "Pick target env");
    assert_eq!(att[3].ty, HostAttentionType::QuestionAsked);
    assert_eq!(att[3].title, "Reviewer · Action required");
    assert_eq!(att[3].body, "Sign in to continue");

    // 4. AsyncQuestionMessage emits QuestionAsked once; reopening emits ZERO QuestionAsked.
    let prompt = async_question_prompt(
        "msg-async-1",
        vec![question_field(
            "choice",
            "Which branch?",
            QuestionFieldType::Text,
            true,
        )],
    );

    let _ = events_tx.send(ClientEvent::AsyncQuestionMessage {
        message_id: "msg-async-1".to_string(),
        text: "Please pick a branch".to_string(),
        prompt,
    });

    active.drain_pending_events().await;

    let async_att = collect_attentions(&drain_events(&mut rx));
    assert_eq!(async_att.len(), 1);
    assert_eq!(async_att[0].ty, HostAttentionType::QuestionAsked);
    assert_eq!(async_att[0].body, "Which branch?");

    active
        .respond_question("async-msg:msg-async-1", QuestionDecision::Declined)
        .await
        .expect("dismiss async question");
    let _ = drain_events(&mut rx);

    active
        .reopen_async_question("msg-async-1")
        .await
        .expect("reopen async question");

    let reopen_events = drain_events(&mut rx);
    assert!(
        collect_attentions(&reopen_events).is_empty(),
        "reopen_async_question must emit zero QuestionAsked attention"
    );
    assert!(
        reopen_events
            .iter()
            .any(|ev| matches!(ev, HostEvent::ChatSummaryChanged { .. }))
    );

    // 5. Plan artifact review emits ArtifactReviewNeeded once per awaiting artifact ID.
    let plan_event = || {
        ClientEvent::ArtifactUpserted(ArtifactUpsertData {
            artifact_id: "plan-v1".to_string(),
            artifact_type: ArtifactType::Plan,
            title: "implementation_plan.md".to_string(),
            summary: None,
            path: Some("implementation_plan.md".to_string()),
            request_feedback: true,
            status: ArtifactStatus::AwaitingReview,
        })
    };
    let _ = events_tx.send(plan_event());
    let _ = events_tx.send(plan_event());

    active.drain_pending_events().await;

    let art_att = collect_attentions(&drain_events(&mut rx));
    assert_eq!(art_att.len(), 1);
    assert_eq!(art_att[0].ty, HostAttentionType::ArtifactReviewNeeded);
    assert_eq!(art_att[0].title, "Reviewer · Review ready");
    assert_eq!(art_att[0].body, "implementation_plan.md");

    active.close().await;
}
