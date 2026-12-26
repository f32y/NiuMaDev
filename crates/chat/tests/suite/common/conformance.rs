use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::WorkspaceId;
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::runtime::ChatRuntime;
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_protocol::chat::{ChatPhase, ChatSnapshot, QueuePauseReason, TranscriptItem, TurnOutcome};
use nmd_storage::provider::{ClaudeProviderOptions, ProviderConfig, ProviderOptions};

use super::{
    create_chat_req, create_test_chat, has_turn_outcome, make_provider, resume_chat_req,
    start_runtime_env, submit_and_wait, wait_for_assistant_contains, wait_for_turn_count,
    wait_until, wait_until_phase,
};

pub trait PooledServerProbe {
    fn spawn_count(&self) -> usize;

    fn active_subscriber_count(&self) -> usize;

    fn is_running(&self) -> bool;

    fn trigger_crash(&self);
}

/// Exercises the core session lifecycle (create, prompt, hibernate, resume, follow-up turn, close)
/// uniformly across every `AgentClient` driver harness.
pub async fn assert_driver_lifecycle_conformance(
    runtime: &Arc<ChatRuntime>,
    workspace_id: WorkspaceId,
    provider: ProviderConfig,
    cwd: String,
    driver_label: &str,
) {
    let first_prompt = format!("conformance-turn-1-{driver_label}");
    let second_prompt = format!("conformance-turn-2-{driver_label}");
    let title = format!("Conformance {driver_label}");

    let chat = runtime
        .create_chat(create_chat_req(
            workspace_id,
            provider.clone(),
            cwd,
            Some(&title),
        ))
        .await
        .unwrap_or_else(|err| panic!("{driver_label}: create_chat failed: {err}"));

    assert!(chat.is_live(), "{driver_label}: new chat should be live");
    assert_eq!(chat.phase(), ChatPhase::Ready);

    chat.submit_prompt(first_prompt.clone(), Vec::new(), Vec::new())
        .await
        .unwrap_or_else(|err| panic!("{driver_label}: submit turn 1 failed: {err}"));
    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap1, _) = chat.attach(None).await;

    assert!(
        snap1.items.iter().any(|item| matches!(
            item,
            TranscriptItem::AssistantMessage(msg) if msg.text.contains(&first_prompt)
        )),
        "{driver_label}: assistant reply should contain turn 1 prompt"
    );
    assert!(
        snap1.items.iter().any(|item| matches!(
            item,
            TranscriptItem::TurnStatus(status)
                if status.turn == 1 && status.status == TurnOutcome::Completed
        )),
        "{driver_label}: turn 1 should complete cleanly"
    );

    let chat_id = chat.chat_id();
    runtime.hibernate_chat(&chat_id).await;
    assert!(
        !chat.is_live(),
        "{driver_label}: hibernated chat should drop live client"
    );

    let resumed = runtime
        .resume_chat(resume_chat_req(chat_id.clone(), provider))
        .await
        .unwrap_or_else(|err| panic!("{driver_label}: resume_chat failed: {err}"));

    assert!(
        resumed.is_live(),
        "{driver_label}: resumed chat should be live"
    );
    wait_until_phase(&resumed, ChatPhase::Ready).await;

    let (snap_resumed, _) = resumed.attach(None).await;

    assert!(
        snap_resumed.items.iter().any(|item| matches!(
            item,
            TranscriptItem::UserMessage(msg) if msg.text == first_prompt
        )),
        "{driver_label}: resumed transcript should preserve turn 1 prompt"
    );

    resumed
        .submit_prompt(second_prompt.clone(), Vec::new(), Vec::new())
        .await
        .unwrap_or_else(|err| panic!("{driver_label}: submit turn 2 failed: {err}"));
    wait_for_turn_count(&resumed, 2).await;
    wait_until_phase(&resumed, ChatPhase::Ready).await;

    let (snap2, _) = resumed.attach(None).await;

    assert!(
        snap2.items.iter().any(|item| matches!(
            item,
            TranscriptItem::AssistantMessage(msg) if msg.text.contains(&second_prompt)
        )),
        "{driver_label}: turn 2 reply should contain turn 2 prompt"
    );

    runtime.close_chat(&chat_id).await;
    assert!(
        !resumed.is_live(),
        "{driver_label}: closed chat must not stay live"
    );
}

/// Exercises shared pooled server single-chat close isolation, idle teardown, and crash reconnect.
pub async fn assert_pooled_driver_isolation_idle_and_reconnect<P: PooledServerProbe>(
    runtime: &Arc<ChatRuntime>,
    workspace_id: WorkspaceId,
    provider: ProviderConfig,
    cwd: String,
    reconnect_prompt: &str,
    acquire_probe: impl FnOnce() -> P,
) {
    let chat_a = create_test_chat(
        runtime,
        workspace_id.clone(),
        provider.clone(),
        cwd.clone(),
        Some("A"),
    )
    .await;

    let chat_b = create_test_chat(
        runtime,
        workspace_id.clone(),
        provider.clone(),
        cwd.clone(),
        Some("B"),
    )
    .await;

    let probe = acquire_probe();

    assert_eq!(probe.spawn_count(), 1);
    assert_eq!(probe.active_subscriber_count(), 2);

    // Closing Chat A must not terminate the shared server or disrupt Chat B.
    runtime.close_chat(&chat_a.chat_id()).await;
    assert_eq!(probe.active_subscriber_count(), 1);
    assert!(probe.is_running());

    submit_and_wait(runtime, &chat_b, "still_alive", 1).await;
    assert_eq!(probe.spawn_count(), 1);

    // Closing the last subscriber triggers idle teardown.
    runtime.close_chat(&chat_b.chat_id()).await;
    assert_eq!(probe.active_subscriber_count(), 0);

    wait_until(
        "shared server idle teardown",
        Duration::from_secs(2),
        || !probe.is_running(),
    )
    .await;

    // Opening Chat C transparently spawns a fresh shared server.
    let chat_c = create_test_chat(
        runtime,
        workspace_id.clone(),
        provider.clone(),
        cwd.clone(),
        Some("C"),
    )
    .await;

    assert_eq!(probe.spawn_count(), 2);
    assert!(probe.is_running());

    // Simulating an unexpected disconnect transitions Chat C to Error and lets Chat D reconnect.
    probe.trigger_crash();
    wait_until_phase(&chat_c, ChatPhase::Error).await;

    let chat_d = create_test_chat(runtime, workspace_id, provider, cwd, Some("D")).await;
    assert_eq!(probe.spawn_count(), 3);
    submit_and_wait(runtime, &chat_d, reconnect_prompt, 1).await;

    runtime.shutdown().await;
    assert!(!probe.is_running());
}

/// Runs a slow turn, enqueues a follow-up while streaming, cancels the active turn, and verifies
/// that the queue pauses with `QueuePauseReason::Cancelled` and records `TurnOutcome::Cancelled`.
pub async fn assert_slow_cancel_pauses_queue(
    runtime: &ChatRuntime,
    chat: &Arc<ActiveChat>,
    slow_prompt: &str,
    stream_needle: &str,
    queued_prompt: &str,
    expected_turns: usize,
) -> ChatSnapshot {
    let chat_id = chat.chat_id();

    runtime
        .submit_prompt(&chat_id, slow_prompt.to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit slow turn");
    wait_for_assistant_contains(chat, stream_needle).await;

    runtime
        .submit_prompt(&chat_id, queued_prompt.to_string(), Vec::new(), Vec::new())
        .await
        .expect("queue follow-up");

    assert_eq!(
        chat.attach(None)
            .await
            .0
            .slots
            .queued_prompts
            .as_ref()
            .map(Vec::len),
        Some(1)
    );

    runtime.cancel_turn(&chat_id).await.expect("cancel turn");
    wait_for_turn_count(chat, expected_turns).await;
    wait_until_phase(chat, ChatPhase::Ready).await;

    let (snap, _) = chat.attach(None).await;
    assert_eq!(snap.slots.queued_prompts.as_ref().map(Vec::len), Some(1));
    assert_eq!(
        snap.slots.queue_paused_reason,
        Some(QueuePauseReason::Cancelled)
    );
    assert!(has_turn_outcome(&snap, TurnOutcome::Cancelled));

    snap
}

#[tokio::test]
async fn scripted_agent_lifecycle_conformance() {
    let (factory, _handle) = ScriptedAgentClient::builder()
        .default_turn(|sub| TurnScript::Reply(format!("echo:{}", sub.text)))
        .build_factory();

    let provider = make_provider(
        "scripted",
        "Scripted",
        "claude",
        false,
        0,
        ProviderOptions::Claude(ClaudeProviderOptions::default()),
        Vec::new(),
    );

    let env = start_runtime_env(
        "ws-conformance-scripted",
        "Scripted Conformance",
        None,
        Some(&provider),
        factory,
        0,
    )
    .await;

    assert_driver_lifecycle_conformance(
        &env.runtime,
        env.workspace_id,
        provider,
        env.workspace_dir.to_string_lossy().to_string(),
        "scripted",
    )
    .await;

    env.runtime.shutdown().await;
}
