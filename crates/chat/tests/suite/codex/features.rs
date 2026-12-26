use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::McpServerId;
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{AgentClient, OpenSessionRequest, PromptStopReason, PromptSubmission};
use nmd_chat::codex::{CodexClient, CodexProcessPool};
use nmd_protocol::chat::{RewindScope, SlashCommandType, TranscriptItem};
use nmd_storage::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::provider::ProviderModelSettings;
use serde_json::json;
use tokio::time::{sleep, timeout};

use super::fake_server::{FakeCodexConnector, FakeCodexState};
use super::{make_codex_pool_key, make_codex_provider, setup_codex_runtime};
use crate::common::{
    DEFAULT_WAIT, config_value, create_chat_req, create_test_chat, fork_chat_req, resume_chat_req,
    rewind_chat_req, submit_and_wait, upsert_workspace_additional_dirs, wait_for_title, wait_until,
};

#[tokio::test]
async fn codex_native_rewind_uses_thread_revert_and_falls_back_to_rollback() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_codex_provider("codex", "/tmp/codex-home", true, Vec::new());

    let chat = create_test_chat(
        &runtime,
        workspace_id,
        provider.clone(),
        cwd,
        Some("Codex Rewind"),
    )
    .await;
    let chat_id = chat.chat_id();
    let thread_id = chat.external_chat_id();

    let caps = chat
        .attach(None)
        .await
        .0
        .slots
        .rewind_capabilities
        .expect("Codex rewind capabilities exposed");
    assert!(caps.conversation);
    assert!(!caps.files);

    for (prompt, turns) in [("codex_turn_one", 1), ("codex_turn_two", 2)] {
        submit_and_wait(&runtime, &chat, prompt, turns).await;
    }

    // Codex rejects file rewind cleanly.
    let files_err = runtime
        .rewind_chat(rewind_chat_req(
            chat_id.clone(),
            provider.clone(),
            2,
            RewindScope::FilesOnly,
        ))
        .await;
    assert!(files_err.is_err());

    // Modern Codex server uses thread/revert with beforeTurnId.
    let outcome = runtime
        .rewind_chat(rewind_chat_req(
            chat_id.clone(),
            provider.clone(),
            2,
            RewindScope::ConversationOnly,
        ))
        .await
        .expect("codex thread/revert");

    assert_eq!(
        outcome.restored_prompt.as_ref().map(|d| d.text.as_str()),
        Some("codex_turn_two")
    );
    assert_eq!(
        *state.revert_requests.lock(),
        vec![(thread_id.as_str().to_string(), "turn-2".to_string())]
    );
    assert!(state.rollback_requests.lock().is_empty());
    assert!(
        chat.attach(None)
            .await
            .0
            .items
            .iter()
            .all(|item| item.turn() < 2)
    );

    // Send a replacement Turn 2, then simulate an older Codex server lacking thread/revert.
    submit_and_wait(&runtime, &chat, "codex_turn_two_retry", 2).await;
    *state.reject_thread_revert.lock() = true;

    let fallback = runtime
        .rewind_chat(rewind_chat_req(
            chat_id,
            provider,
            2,
            RewindScope::ConversationOnly,
        ))
        .await
        .expect("codex thread/rollback fallback");

    assert_eq!(
        fallback.restored_prompt.as_ref().map(|d| d.text.as_str()),
        Some("codex_turn_two_retry")
    );
    assert_eq!(
        *state.rollback_requests.lock(),
        vec![(thread_id.as_str().to_string(), 1)]
    );
    assert!(
        chat.attach(None)
            .await
            .0
            .items
            .iter()
            .all(|item| item.turn() < 2)
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_unauthenticated_fails_fast_recovers_after_login_and_settles_error_notification() {
    let state = FakeCodexState::new(Duration::ZERO);
    state.signed_in.store(false, Ordering::SeqCst);
    state.emit_auth_error_on_turn.store(true, Ordering::SeqCst);

    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });
    let pool = CodexProcessPool::new(connector);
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
            "/tmp".to_string(),
            Vec::new(),
            Vec::new(),
        ))
        .await
        .expect("start codex thread");

    let turn_err = timeout(
        Duration::from_secs(3),
        client_2.send_prompt(
            started.external_chat_id,
            PromptSubmission {
                text: "Hello".to_string(),
                images: Vec::new(),
                references: Vec::new(),
                title_prompt: None,
            },
        ),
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

    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });
    let pool = CodexProcessPool::new(connector);
    let (client, _events) =
        CodexClient::new(pool.acquire(make_codex_pool_key("codex-skills", "", "")));
    client.initialize().await.expect("initialize codex");

    let started = client
        .open_session(OpenSessionRequest::start(
            "/repo".to_string(),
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
            PromptSubmission {
                text: "Please run $review-pr on this diff".to_string(),
                images: Vec::new(),
                references: Vec::new(),
                title_prompt: None,
            },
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
    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });
    let pool = CodexProcessPool::new(connector);
    let (client, _events) =
        CodexClient::new(pool.acquire(make_codex_pool_key("codex-mcp", "", "")));
    client.initialize().await.expect("initialize codex");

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
            "/repo".to_string(),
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
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, root, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let extra_a = Path::new(&root)
        .join("shared-a")
        .to_string_lossy()
        .to_string();
    let extra_b = Path::new(&root)
        .join("shared-b")
        .to_string_lossy()
        .to_string();

    upsert_workspace_additional_dirs(
        &runtime,
        &workspace_id,
        "Codex Dirs",
        &root,
        vec![
            extra_a.clone(),
            "  ".to_string(),
            root.clone(),
            extra_b.clone(),
            extra_a.clone(),
        ],
    )
    .await;

    let provider = make_codex_provider("codex-dirs", "", true, Vec::new());
    runtime
        .upsert_provider(&provider)
        .await
        .expect("seed provider");
    let expected_roots = json!([root, extra_a, extra_b]);

    let mut create_req = create_chat_req(
        workspace_id,
        provider.clone(),
        root,
        Some("Codex Additional Dirs"),
    );
    create_req.allow_html_file_read = true;
    let chat = runtime
        .create_chat(create_req)
        .await
        .expect("create codex chat");

    assert_eq!(
        state.thread_start_params.lock()[0]["runtimeWorkspaceRoots"],
        expected_roots
    );
    submit_and_wait(&runtime, &chat, "hello", 1).await;
    assert_eq!(
        state.turn_start_params.lock()[0]["sandboxPolicy"]["writableRoots"],
        expected_roots
    );

    chat.set_mode("ask".to_string())
        .await
        .expect("switch codex mode");
    assert_eq!(
        state.settings_updates.lock().last().unwrap()["sandboxPolicy"]["writableRoots"],
        expected_roots
    );

    let mut fork_req = fork_chat_req(chat.chat_id(), provider.clone(), None);
    fork_req.allow_html_file_read = true;
    let _forked = runtime.fork_chat(fork_req).await.expect("fork codex chat");
    assert_eq!(
        state.thread_fork_params.lock()[0]["runtimeWorkspaceRoots"],
        expected_roots
    );

    let chat_id = chat.chat_id();
    runtime.hibernate_chat(&chat_id).await;
    let mut resume_req = resume_chat_req(chat_id, provider);
    resume_req.allow_html_file_read = true;
    let _resumed = runtime
        .resume_chat(resume_req)
        .await
        .expect("resume codex chat");

    assert_eq!(
        state.thread_resume_params.lock()[0]["runtimeWorkspaceRoots"],
        expected_roots
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_sticky_thought_level_persists_across_switches_chats_and_invalidates_on_save() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, root, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let mut provider = make_codex_provider("codex-sticky", "", true, Vec::new());
    runtime
        .save_provider(&provider)
        .await
        .expect("save initial provider");

    let read_thought = |chat: &Arc<ActiveChat>| -> String {
        config_value(&chat.config_options(), "thought_level")
            .expect("thought_level option")
            .to_string()
    };

    // 1. Chat A: set xhigh on gpt-5.4-codex, switch to gpt-5.3-mini (high), switch back to gpt-5.4-codex.
    let chat_a = create_test_chat(
        &runtime,
        workspace_id.clone(),
        provider.clone(),
        root.clone(),
        Some("Chat A"),
    )
    .await;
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
    let chat_b = create_test_chat(
        &runtime,
        workspace_id,
        provider.clone(),
        root,
        Some("Chat B"),
    )
    .await;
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
    runtime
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

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_generates_ephemeral_title_syncs_rename_and_handles_thread_name_updated() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_codex_provider("codex", "/tmp/codex-title", true, Vec::new());

    let chat = create_test_chat(
        &runtime,
        workspace_id.clone(),
        provider.clone(),
        cwd.clone(),
        None,
    )
    .await;
    let chat_id = chat.chat_id();

    let primary_tid = runtime
        .get_chat(&chat_id)
        .await
        .expect("read record")
        .expect("record")
        .external_chat_id
        .as_str()
        .to_string();

    assert_eq!(chat.attach(None).await.0.slots.title, "");

    // 1. Slash prompt must not spawn an ephemeral title thread.
    submit_and_wait(&runtime, &chat, "/review", 1).await;
    assert!(state.thread_name_sets.lock().is_empty());
    assert_eq!(chat.attach(None).await.0.slots.title, "");

    // 2. First plain prompt spawns ephemeral thread_title turn, sets thread name, and unsubscribes.
    submit_and_wait(
        &runtime,
        &chat,
        "Investigate why authentication crashes on cold startup",
        2,
    )
    .await;

    wait_until("generated title and unsubscribe", DEFAULT_WAIT, || {
        chat.slots().title == "Investigate auth crash"
            && !state.unsubscribed_threads.lock().is_empty()
    })
    .await;

    let (snap, _) = chat.attach(None).await;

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
        !snap.items.iter().any(|item| match item {
            TranscriptItem::AssistantMessage(msg) => msg.text.contains("Investigate auth crash"),
            _ => false,
        }),
        "ephemeral title JSON must not leak into main transcript"
    );

    assert_eq!(
        state.thread_name_sets.lock().as_slice(),
        &[(primary_tid.clone(), "Investigate auth crash".to_string())]
    );
    assert_eq!(state.unsubscribed_threads.lock().len(), 1);

    // 3. Passive thread/name/updated notification on primary thread updates unlocked title.
    state.send_latest_notification(
        "thread/name/updated",
        json!({ "threadId": primary_tid, "threadName": "Remote Updated Title" }),
    );
    wait_for_title(&chat, "Remote Updated Title").await;
    assert_eq!(
        chat.attach(None).await.0.slots.title,
        "Remote Updated Title"
    );

    // 4. Manual rename syncs thread/name/set and locks against subsequent thread/name/updated.
    runtime
        .rename_chat(&chat_id, Some("Pinned Codex Title"))
        .await
        .expect("manual Codex rename");

    wait_until("manual rename sync", DEFAULT_WAIT, || {
        state
            .thread_name_sets
            .lock()
            .iter()
            .any(|(tid, name)| tid == &primary_tid && name == "Pinned Codex Title")
    })
    .await;

    assert!(
        state
            .thread_name_sets
            .lock()
            .iter()
            .any(|(tid, name)| tid == &primary_tid && name == "Pinned Codex Title")
    );

    state.send_latest_notification(
        "thread/name/updated",
        json!({ "threadId": primary_tid, "threadName": "Late Harness Rename" }),
    );
    sleep(Duration::from_millis(80)).await;
    assert_eq!(chat.attach(None).await.0.slots.title, "Pinned Codex Title");

    // 5. Resuming a chat with thread.name in thread/resume response applies the restored name.
    let chat2 = create_test_chat(&runtime, workspace_id, provider.clone(), cwd, None).await;
    let chat2_id = chat2.chat_id();

    let chat2_tid = runtime
        .get_chat(&chat2_id)
        .await
        .expect("read chat2")
        .expect("chat2 record")
        .external_chat_id
        .as_str()
        .to_string();

    runtime.hibernate_chat(&chat2_id).await;
    state
        .resume_thread_names
        .lock()
        .insert(chat2_tid, "Resumed Thread Name".to_string());

    let resumed = runtime
        .resume_chat(resume_chat_req(chat2_id, provider))
        .await
        .expect("resume chat2");
    wait_for_title(&resumed, "Resumed Thread Name").await;
    assert_eq!(
        resumed.attach(None).await.0.slots.title,
        "Resumed Thread Name"
    );
    runtime.shutdown().await;
}
