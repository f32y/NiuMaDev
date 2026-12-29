use std::sync::Arc;
use std::time::Duration;

use nmd_agent_backends::codex::{CodexClient, CodexProcessPool};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{AgentClient, OpenSessionRequest, PromptStopReason};
use nmd_protocol::chat::{RewindScope, SlashCommandType};
use nmd_storage::provider::ProviderModelSettings;
use serde_json::json;

use super::fake_server::{FakeCodexConnector, FakeCodexState};
use super::{make_codex_pool_key, setup_codex_harness, text_submission};
use crate::common::{DEFAULT_WAIT, config_value, snapshot, wait_until};

async fn open_raw_codex_client(
    state: &Arc<FakeCodexState>,
    provider_id: &str,
) -> (Arc<CodexProcessPool>, Arc<CodexClient>) {
    let pool = CodexProcessPool::new(Arc::new(FakeCodexConnector {
        state: Arc::clone(state),
    }));
    let (client, _events) =
        CodexClient::new(pool.acquire(make_codex_pool_key(provider_id, "", "")));
    client.initialize().await.expect("initialize codex");

    (pool, client)
}

#[tokio::test]
async fn codex_native_rewind_uses_thread_revert_and_falls_back_to_rollback() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(30),
        "/tmp/codex-home",
    )
    .await;

    let chat = harness.create_chat(Some("Codex Rewind"), false).await;
    let chat_id = chat.chat_id();
    let thread_id = chat.external_chat_id();

    let caps = snapshot(&chat)
        .await
        .slots
        .rewind_capabilities
        .expect("Codex rewind capabilities exposed");
    assert!(caps.conversation && !caps.files);

    for (prompt, turns) in [("codex_turn_one", 1), ("codex_turn_two", 2)] {
        harness.submit_and_wait(&chat, prompt, turns).await;
    }

    // Codex rejects file rewind cleanly.
    assert!(
        harness
            .rewind_chat(chat_id.clone(), 2, RewindScope::FilesOnly, false)
            .await
            .is_err()
    );

    // Modern Codex server uses thread/revert with beforeTurnId.
    let outcome = harness
        .rewind_chat(chat_id.clone(), 2, RewindScope::ConversationOnly, false)
        .await
        .expect("codex thread/revert");

    assert_eq!(
        outcome.restored_prompt.as_ref().map(|d| d.text.as_str()),
        Some("codex_turn_two")
    );
    assert_eq!(
        *harness.state.fake.revert_requests.lock(),
        vec![(thread_id.as_str().to_string(), "turn-2".to_string())]
    );
    assert!(harness.state.fake.rollback_requests.lock().is_empty());
    assert!(
        snapshot(&chat)
            .await
            .items
            .iter()
            .all(|item| item.turn() < 2)
    );

    // Send a replacement Turn 2, then simulate an older Codex server lacking thread/revert.
    harness
        .submit_and_wait(&chat, "codex_turn_two_retry", 2)
        .await;
    *harness.state.fake.reject_thread_revert.lock() = true;

    let fallback = harness
        .rewind_chat(chat_id, 2, RewindScope::ConversationOnly, false)
        .await
        .expect("codex thread/rollback fallback");

    assert_eq!(
        fallback.restored_prompt.as_ref().map(|d| d.text.as_str()),
        Some("codex_turn_two_retry")
    );
    assert_eq!(
        *harness.state.fake.rollback_requests.lock(),
        vec![(thread_id.as_str().to_string(), 1)]
    );
    assert!(
        snapshot(&chat)
            .await
            .items
            .iter()
            .all(|item| item.turn() < 2)
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn codex_client_fetches_workspace_skills_and_attaches_skill_inputs() {
    let state = FakeCodexState::new(Duration::ZERO);

    *state.skills_response.lock() = Some(json!({
        "data": [{
            "cwd": "/repo",
            "skills": [
                {
                    "name": "review-pr",
                    "shortDescription": "Review pull request",
                    "path": "/repo/.codex/skills/review-pr/SKILL.md",
                    "enabled": true
                },
                {
                    "name": "disabled-skill",
                    "description": "Hidden",
                    "path": "/repo/.codex/skills/disabled/SKILL.md",
                    "enabled": false
                }
            ]
        }]
    }));

    let (pool, client) = open_raw_codex_client(&state, "codex-skills").await;

    let started = client
        .open_session(OpenSessionRequest::start(
            "/repo".into(),
            Vec::new(),
            Vec::new(),
        ))
        .await
        .expect("start codex chat");

    assert_eq!(started.commands.len(), 1);
    assert_eq!(started.commands[0].name, "review-pr");
    assert_eq!(started.commands[0].description, "Review pull request");
    assert_eq!(started.commands[0].command_type, SlashCommandType::Skill);
    assert_eq!(
        started.commands[0].path.as_deref(),
        Some("/repo/.codex/skills/review-pr/SKILL.md")
    );

    let outcome = client
        .send_prompt(
            started.external_chat_id,
            text_submission("Please run $review-pr on this diff"),
        )
        .await
        .expect("send codex prompt with skill");
    assert_eq!(outcome.stop_reason, PromptStopReason::EndTurn);

    let recorded = state.turn_inputs.lock().clone();
    assert_eq!(recorded.len(), 1);
    let items = recorded[0].as_array().expect("turn input array");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["type"], "text");
    assert_eq!(items[0]["text"], "Please run $review-pr on this diff");
    assert_eq!(items[1]["type"], "skill");
    assert_eq!(items[1]["name"], "review-pr");
    assert_eq!(items[1]["path"], "/repo/.codex/skills/review-pr/SKILL.md");
    client.close().await;
    pool.shutdown().await;
}

#[tokio::test]
async fn codex_sticky_thought_level_persists_across_switches_chats_and_invalidates_on_save() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(30),
        "",
    )
    .await;
    let mut provider = harness.provider.clone();

    harness
        .runtime
        .save_provider(&provider)
        .await
        .expect("save initial provider");

    let read_thought = |chat: &Arc<ActiveChat>| -> String {
        config_value(&chat.config_options(), "thought_level")
            .expect("thought_level option")
            .to_string()
    };

    // 1. Chat A: set xhigh on gpt-5.4-codex, switch to gpt-5.3-mini (high), switch back to gpt-5.4-codex.
    let chat_a = harness.create_chat(Some("Chat A"), false).await;
    assert_eq!(read_thought(&chat_a), "medium");

    for (opt_id, val, expected_thought) in [
        ("thought_level", "xhigh", "xhigh"),
        ("model", "gpt-5.3-mini", "low"),
        ("thought_level", "high", "high"),
        ("model", "gpt-5.4-codex", "xhigh"),
    ] {
        chat_a
            .set_config_option(opt_id.to_string(), val.to_string())
            .await
            .expect("update chat A option");
        assert_eq!(read_thought(&chat_a), expected_thought);
    }

    // 2. Chat B: fresh session seeds gpt-5.4-codex -> medium locally, while switching to
    // gpt-5.3-mini picks up cross-chat sticky "high" from Chat A.
    let chat_b = harness.create_chat(Some("Chat B"), false).await;
    assert_eq!(read_thought(&chat_b), "medium");

    for (model, expected, reason) in [
        (
            "gpt-5.3-mini",
            "high",
            "cross-chat sticky memory must restore manual choice for gpt-5.3-mini",
        ),
        (
            "gpt-5.4-codex",
            "medium",
            "chat-local seeded entry must take precedence over cross-chat sticky memory",
        ),
    ] {
        chat_b
            .set_config_option("model".to_string(), model.to_string())
            .await
            .expect("switch chat B model");
        assert_eq!(read_thought(&chat_b), expected, "{reason}");
    }

    // 3. Updating provider default_thought_level invalidates both runtime and session sticky memory.
    provider.models = Some(ProviderModelSettings {
        default_thought_level: Some("low".to_string()),
        ..ProviderModelSettings::default()
    });

    harness
        .runtime
        .save_provider(&provider)
        .await
        .expect("save updated provider default effort");

    for model in ["gpt-5.3-mini", "gpt-5.4-codex"] {
        chat_b
            .set_config_option("model".to_string(), model.to_string())
            .await
            .expect("switch chat B model after invalidation");
        assert_eq!(read_thought(&chat_b), "low");
    }

    harness.shutdown().await;
}

#[tokio::test]
async fn codex_subagent_reconciles_after_turn_and_stop_discovers_active_turn_via_thread_read() {
    use nmd_base::id::SubagentId;
    use nmd_protocol::chat::{SubagentStatus, SubagentStopOutcome};

    let fake_state = FakeCodexState::new(Duration::ZERO);

    fake_state.thread_read_responses.lock().insert(
        "sub-finished-1".to_string(),
        json!({
            "thread": {
                "id": "sub-finished-1",
                "name": "Auditor",
                "status": { "type": "idle" },
                "turns": [{
                    "id": "sub-turn-1",
                    "status": "completed",
                    "items": [
                        { "type": "agentMessage", "text": "Audit completed with zero issues." }
                    ]
                }]
            }
        }),
    );

    fake_state.thread_read_responses.lock().insert(
        "sub-running-1".to_string(),
        json!({
            "thread": {
                "id": "sub-running-1",
                "name": "Background Worker",
                "status": { "type": "active" },
                "turns": [{
                    "id": "sub-turn-live-9",
                    "status": "inProgress",
                    "items": []
                }]
            }
        }),
    );

    let harness = setup_codex_harness(fake_state, Duration::from_secs(30), "/tmp/codex-sub").await;
    let chat = harness.create_chat(Some("Codex Subagents"), false).await;

    // 1. Subagent finishes without child-thread notifications: main turn completion reconciles it.
    harness
        .submit_and_wait(&chat, "spawn_finished_subagent", 1)
        .await;

    let snap = snapshot(&chat).await;

    let finished = snap
        .slots
        .subagents
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|s| s.subagent_id.as_str() == "sub-finished-1")
        .expect("sub-finished-1 present");

    assert_eq!(finished.status, SubagentStatus::Completed);
    assert!(!finished.can_stop);
    assert_eq!(
        finished.last_message.as_deref(),
        Some("Audit completed with zero issues.")
    );

    // 2. Subagent is genuinely still running without turn/started notification: Stop discovers turnId via thread/read and interrupts it.
    harness
        .submit_and_wait(&chat, "spawn_running_subagent", 2)
        .await;

    let snap_live = snapshot(&chat).await;

    let live = snap_live
        .slots
        .subagents
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|s| s.subagent_id.as_str() == "sub-running-1")
        .expect("sub-running-1 present");
    assert_eq!(live.status, SubagentStatus::Running);
    assert!(live.can_stop);

    let stop_outcome = chat
        .stop_subagent(SubagentId::from("sub-running-1"))
        .await
        .expect("stop_subagent succeeds");
    assert_eq!(stop_outcome, SubagentStopOutcome::Stopped);
    assert!(
        harness
            .state
            .fake
            .interrupts
            .lock()
            .iter()
            .any(|(tid, turn)| tid == "sub-running-1" && turn == "sub-turn-live-9"),
        "stop_subagent must discover active turnId via thread/read and send turn/interrupt"
    );

    let snap_stopped = snapshot(&chat).await;

    let stopped = snap_stopped
        .slots
        .subagents
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|s| s.subagent_id.as_str() == "sub-running-1")
        .expect("sub-running-1 present after stop");
    assert_eq!(stopped.status, SubagentStatus::Stopped);
    assert!(!stopped.can_stop);

    // 3. Child thread emitting thread/status/changed -> idle (without turn/completed) reconciles cleanly.
    let parent_tid = chat.external_chat_id().as_str().to_string();

    harness.state.fake.thread_read_responses.lock().insert(
        "sub-status-1".to_string(),
        json!({
            "thread": {
                "id": "sub-status-1",
                "status": { "type": "idle" },
                "turns": [{
                    "id": "sub-status-turn-1",
                    "status": "completed",
                    "items": [
                        { "type": "agentMessage", "text": "Status changed done." }
                    ]
                }]
            }
        }),
    );

    harness.state.fake.send_latest_notification(
        "thread/started",
        json!({
            "thread": {
                "id": "sub-status-1",
                "name": "Watcher",
                "source": {
                    "subAgent": {
                        "threadSpawn": { "parentThreadId": parent_tid }
                    }
                }
            }
        }),
    );

    harness.state.fake.send_latest_notification(
        "item/agentMessage/delta",
        json!({
            "threadId": "sub-status-1",
            "itemId": "sub-msg-1",
            "delta": "Status changed done."
        }),
    );

    harness.state.fake.send_latest_notification(
        "thread/status/changed",
        json!({
            "threadId": "sub-status-1",
            "status": { "type": "idle" }
        }),
    );

    wait_until(
        "sub-status-1 reconciled on idle status",
        DEFAULT_WAIT,
        || {
            chat.slots()
                .subagents
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|s| {
                    s.subagent_id.as_str() == "sub-status-1"
                        && s.status == SubagentStatus::Completed
                })
        },
    )
    .await;

    harness.shutdown().await;
}
