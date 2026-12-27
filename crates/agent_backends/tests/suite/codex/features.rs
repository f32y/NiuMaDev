use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_agent_backends::codex::{CodexClient, CodexProcessPool};
use nmd_base::error::DomainErrorCode;
use nmd_base::id::McpServerId;
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{AgentClient, OpenSessionRequest, PromptStopReason};
use nmd_protocol::chat::{RewindScope, SlashCommandType, TranscriptItem};
use nmd_storage::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::provider::ProviderModelSettings;
use serde_json::json;
use tokio::time::timeout;

use super::fake_server::{FakeCodexConnector, FakeCodexState};
use super::{make_codex_pool_key, setup_codex_harness, text_submission};
use crate::common::conformance::{
    TitleConformanceSpec, assert_additional_dirs_lifecycle_conformance,
    assert_session_title_lock_and_rename_conformance,
};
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
async fn codex_unauthenticated_fails_fast_recovers_after_login_and_settles_error_notification() {
    let state = FakeCodexState::new(Duration::ZERO);
    state.signed_in.store(false, Ordering::SeqCst);
    state.emit_auth_error_on_turn.store(true, Ordering::SeqCst);

    let pool = CodexProcessPool::new(Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    }));
    let key = make_codex_pool_key("codex", "", "");

    // 1. Unauthenticated initialize must fail fast with AuthRequired instead of hanging on turn/start.
    let (client_1, _events_1) = CodexClient::new(pool.acquire(key.clone()));
    let init_err = timeout(Duration::from_secs(3), client_1.initialize())
        .await
        .expect("unauthenticated initialize must not hang")
        .expect_err("unauthenticated initialize must return AuthRequired");
    assert_eq!(init_err.code(), DomainErrorCode::AuthRequired);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    client_1.close().await;

    // 2. After running `codex login`, the next initialize spawns a fresh server and succeeds.
    state.signed_in.store(true, Ordering::SeqCst);
    let (client_2, _events_2) = CodexClient::new(pool.acquire(key));
    timeout(Duration::from_secs(3), client_2.initialize())
        .await
        .expect("signed-in initialize must finish quickly")
        .expect("signed-in initialize must succeed");

    assert_eq!(
        state.spawn_count.load(Ordering::SeqCst),
        2,
        "unauthenticated server must not be cached stale across reconnect"
    );

    // 3. A fatal `error` notification without `turn/completed` must settle send_prompt immediately.
    let started = client_2
        .open_session(OpenSessionRequest::start(
            "/tmp".into(),
            Vec::new(),
            Vec::new(),
        ))
        .await
        .expect("start codex thread");

    let turn_err = timeout(
        Duration::from_secs(3),
        client_2.send_prompt(started.external_chat_id, text_submission("Hello")),
    )
    .await
    .expect("fatal error notification must settle turn instead of hanging")
    .expect_err("error notification must fail turn");
    assert_eq!(turn_err.code(), DomainErrorCode::AuthRequired);
    assert_eq!(turn_err.user_message(), "401 Unauthorized: token expired");

    client_2.close().await;
    pool.shutdown().await;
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
async fn codex_thread_start_nests_mcp_servers_inside_config() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (pool, client) = open_raw_codex_client(&state, "codex-mcp").await;

    let mcp_servers = vec![McpServerConfig {
        id: McpServerId::from("mcp-docs"),
        name: "docs_mcp".to_string(),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        transport: McpTransportConfig::Stdio {
            command: "node".to_string(),
            args: vec!["docs.js".to_string()],
            env: Vec::new(),
            share_via_http: false,
        },
        updated_at_ms: 1,
    }];

    client
        .open_session(OpenSessionRequest::start(
            "/repo".into(),
            Vec::new(),
            mcp_servers,
        ))
        .await
        .expect("start codex chat with MCP");

    let recorded = state.thread_start_params.lock().clone();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].get("mcpServers").is_none());
    assert_eq!(recorded[0]["config"]["thread_unload_delay_secs"], json!(0));
    assert_eq!(
        recorded[0]["config"]["mcp_servers"]["docs_mcp"]["command"],
        json!("node")
    );

    client.close().await;
    pool.shutdown().await;
}

#[tokio::test]
async fn codex_forwards_workspace_additional_dirs_to_thread_and_sandbox_policy() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(30),
        "",
    )
    .await;

    assert_additional_dirs_lifecycle_conformance(
        &harness,
        "Codex Additional Dirs",
        async |chat, _| {
            chat.set_mode("ask".to_string())
                .await
                .expect("switch codex mode");
        },
        async |ctx| {
            let extras = ctx.expected_strings();
            let expected_roots = json!([ctx.root, extras[0], extras[1]]);
            let fake = &harness.state.fake;

            assert_eq!(
                fake.thread_start_params.lock()[0]["runtimeWorkspaceRoots"],
                expected_roots
            );
            assert_eq!(
                fake.turn_start_params.lock()[0]["sandboxPolicy"]["writableRoots"],
                expected_roots
            );
            assert_eq!(
                fake.settings_updates.lock().last().unwrap()["sandboxPolicy"]["writableRoots"],
                expected_roots
            );
            assert_eq!(
                fake.thread_fork_params.lock()[0]["runtimeWorkspaceRoots"],
                expected_roots
            );
            assert_eq!(
                fake.thread_resume_params.lock()[0]["runtimeWorkspaceRoots"],
                expected_roots
            );
        },
    )
    .await;

    harness.shutdown().await;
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
async fn codex_generates_ephemeral_title_syncs_rename_and_handles_thread_name_updated() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(30),
        "/tmp/codex-title",
    )
    .await;

    assert_session_title_lock_and_rename_conformance(
        &harness,
        TitleConformanceSpec {
            slash_skip_prompt: Some("/review"),
            expected_initial_title: "Remote Updated Title",
            manual_title: "Pinned Codex Title",
            expected_later_title: Some("Late Harness Rename"),
            verify_unlock: false,
            expected_resumed_title: Some("Resumed Thread Name"),
        },
        async |chat| {
            let fake = &harness.state.fake;
            let primary_tid = chat.external_chat_id().as_str().to_string();
            assert!(fake.thread_name_sets.lock().is_empty());

            // First plain prompt spawns ephemeral thread_title turn, sets thread name, and unsubscribes.
            harness
                .submit_and_wait(
                    chat,
                    "Investigate why authentication crashes on cold startup",
                    2,
                )
                .await;

            wait_until("generated title and unsubscribe", DEFAULT_WAIT, || {
                chat.slots().title == "Investigate auth crash"
                    && !fake.unsubscribed_threads.lock().is_empty()
            })
            .await;

            let snap = snapshot(chat).await;

            assert_eq!(snap.slots.title, "Investigate auth crash");
            assert!(
                snap.slots
                    .subagents
                    .as_deref()
                    .unwrap_or_default()
                    .is_empty(),
                "ephemeral title thread must not appear as a subagent"
            );
            assert!(
                !snap.items.iter().any(|item| matches!(
                    item,
                    TranscriptItem::AssistantMessage(msg)
                        if msg.text.contains("Investigate auth crash")
                )),
                "ephemeral title JSON must not leak into main transcript"
            );

            assert_eq!(
                fake.thread_name_sets.lock().as_slice(),
                &[(primary_tid.clone(), "Investigate auth crash".to_string())]
            );
            assert_eq!(fake.unsubscribed_threads.lock().len(), 1);

            // Passive thread/name/updated notification on primary thread updates unlocked title.
            fake.send_latest_notification(
                "thread/name/updated",
                json!({ "threadId": primary_tid, "threadName": "Remote Updated Title" }),
            );
        },
        async |primary_tid| {
            let fake = &harness.state.fake;

            wait_until("manual rename sync", DEFAULT_WAIT, || {
                fake.thread_name_sets
                    .lock()
                    .iter()
                    .any(|(tid, name)| tid == primary_tid && name == "Pinned Codex Title")
            })
            .await;
        },
        async |chat| {
            harness.state.fake.send_latest_notification(
                "thread/name/updated",
                json!({
                    "threadId": chat.external_chat_id().as_str(),
                    "threadName": "Late Harness Rename"
                }),
            );
        },
        |chat2_tid| {
            harness
                .state
                .fake
                .resume_thread_names
                .lock()
                .insert(chat2_tid.to_string(), "Resumed Thread Name".to_string());
        },
    )
    .await;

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
