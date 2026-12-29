use std::thread;
use std::time::Duration;

use nmd_protocol::chat::TurnOutcome;
use tokio::sync::broadcast;
use tokio::time::timeout;

use super::super::*;
use super::{ActiveChatHarness, wait_phase};
use crate::agent_client::{PromptOutcome, PromptStopReason, TranscriptEvent};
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
