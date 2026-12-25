mod fake_server;
mod features;
mod steer_and_questions;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{ExternalChatId, ProviderId, WorkspaceId};
use nmd_chat::agent_client::{
    AgentClient, OpenSessionMode, OpenSessionRequest, PermissionDecision, PromptStopReason,
    PromptSubmission, QuestionDecision, UrlDecision,
};
use nmd_chat::codex::{CodexClient, CodexPoolKey, CodexProcessPool};
use nmd_chat::json_rpc::{DEFAULT_JSON_RPC_TIMEOUT, JsonRpcClient};
use nmd_chat::runtime::{
    ChatRuntime, CreateChatRequest, DefaultAgentClientFactory, ForkChatRequest, ResumeChatRequest,
};
use nmd_chat::stdio_transport::{StdioLineTransport, StdioTransportConfig, WriteCancelOutcome};
use nmd_protocol::chat::{
    ChatPhase, QueuePauseReason, ToolCallStatus, ToolDiffChangeType, TranscriptItem, TurnOutcome,
};
use nmd_storage::provider::{
    CodexProviderOptions, ProviderConfig, ProviderEnvVar, ProviderOptions,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex, split};
use tokio::time::{Instant, sleep};

use self::fake_server::{FakeCodexConnector, FakeCodexState};
use crate::common::conformance::assert_driver_lifecycle_conformance;
use crate::common::{
    start_runtime_env, wait_for_permission, wait_for_permission_ne, wait_for_phase,
    wait_for_question, wait_for_turns, wait_for_url,
};

fn make_codex_provider(
    id: &str,
    home_path: &str,
    allow_bypass_permissions: bool,
    env: Vec<ProviderEnvVar>,
) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: "Codex".to_string(),
        icon: "codex".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Codex(CodexProviderOptions {
            binary_path: "codex".to_string(),
            home_path: home_path.to_string(),
            allow_bypass_permissions,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env,
        models: None,
        prompt_cache_ttl: None,
        sort_order: 2,
    }
}

async fn setup_codex_runtime(
    state: Arc<FakeCodexState>,
    idle_shutdown: Duration,
) -> (
    TempDir,
    WorkspaceId,
    String,
    Arc<CodexProcessPool>,
    Arc<ChatRuntime>,
) {
    let connector = Arc::new(FakeCodexConnector { state });
    let pool =
        CodexProcessPool::with_options(connector, idle_shutdown, StdioTransportConfig::default());
    let factory = Arc::new(DefaultAgentClientFactory::with_codex_pool(Arc::clone(
        &pool,
    )));
    let provider = make_codex_provider("codex", "", true, Vec::new());

    let env = start_runtime_env(
        "ws-codex",
        "Codex Workspace",
        Some("codex"),
        Some(&provider),
        factory,
        5,
    )
    .await;
    let cwd = env.workspace_dir.to_string_lossy().to_string();
    (env.temp, env.workspace_id, cwd, pool, env.runtime)
}

#[tokio::test]
async fn codex_pool_multiplexes_sessions_dedups_cold_start_and_isolates_threads() {
    let state = FakeCodexState::new(Duration::from_millis(35));
    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_codex_provider("codex", "/tmp/codex-home", true, Vec::new());

    let (r1, r2, r3) = tokio::join!(
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("Chat A".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        }),
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("Chat B".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        }),
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("Chat C".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        }),
    );
    let chat_a = r1.expect("chat A");

    let chat_b = r2.expect("chat B");
    let chat_c = r3.expect("chat C");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(state.initialize_count.load(Ordering::SeqCst), 1);
    assert_eq!(pool.pool_size(), 1);
    let (snap_a, _) = chat_a.attach(None);

    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| opt.id == "mode")
    );
    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "model" && opt.current_value == "gpt-5.4-codex" })
    );
    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "thought_level" && opt.current_value == "medium" })
    );

    // Run full rich turn on Chat A and echo turn on Chat B simultaneously.
    runtime
        .submit_prompt(
            &chat_a.chat_id(),
            "run_full_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit A");

    runtime
        .submit_prompt(
            &chat_b.chat_id(),
            "only_for_b".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit B");

    wait_for_turns(&chat_a, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_a, ChatPhase::Ready, Duration::from_secs(5)).await;
    wait_for_turns(&chat_b, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_b, ChatPhase::Ready, Duration::from_secs(5)).await;
    let (final_a, _) = chat_a.attach(None);
    let (final_b, _) = chat_b.attach(None);

    let assistant_a: String = final_a
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_a, "Thread A complete.");

    let thought_a: String = final_a
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Thought(item) => Some(item.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thought_a, "Inspecting repository layout");

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "commandExecution"
                && tc.status == ToolCallStatus::Completed
                && tc.exit_code == Some(0)
                && tc
                    .output_text
                    .as_deref()
                    .is_some_and(|out| out.contains("test result: ok."))
        }
        _ => false,
    }));

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "fileChange"
                && tc.diffs.as_ref().is_some_and(|diffs| {
                    diffs.len() == 2
                        && diffs[0].change_type == Some(ToolDiffChangeType::Edited)
                        && diffs[0].old_text.is_none()
                        && diffs[0].new_text.is_empty()
                        && diffs[0]
                            .precomputed
                            .as_ref()
                            .is_some_and(|pre| pre.added == 1 && pre.deleted == 1)
                        && diffs[1].change_type == Some(ToolDiffChangeType::Added)
                        && diffs[1]
                            .precomputed
                            .as_ref()
                            .is_some_and(|pre| pre.added == 1 && pre.deleted == 0)
                })
        }
        _ => false,
    }));

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "niumadev__render_html"
                && tc
                    .output_text
                    .as_deref()
                    .is_some_and(|out| out.contains("r-123"))
        }
        _ => false,
    }));

    assert_eq!(final_a.slots.plan.len(), 2);
    assert_eq!(
        final_a
            .slots
            .usage
            .as_ref()
            .map(|u| (u.used_tokens, u.window_tokens)),
        Some((18_400, 200_000))
    );

    let assistant_b: String = final_b
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(assistant_b.contains("only_for_b"));
    assert!(!assistant_b.contains("Thread A"));
    assert!(final_b.slots.plan.is_empty());

    // Verify list_chats directly via CodexClient on the same shared server, plus fork & resume.
    let key = CodexPoolKey {
        provider_id: provider.id.clone(),
        binary_path: "codex".to_string(),
        home_path: "/tmp/codex-home".to_string(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    let shared = pool.acquire(key);
    let (probe_client, _probe_rx) = CodexClient::new(shared);
    probe_client.initialize().await.expect("probe init");

    let listed = probe_client
        .list_chats(Some(cwd.clone()))
        .await
        .expect("list threads");
    assert_eq!(listed.len(), 3);
    probe_client.close().await;

    let forked = runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat_a.chat_id(),
            provider: provider.clone(),
            max_seq_inclusive: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("fork chat");
    assert_ne!(forked.chat_id(), chat_a.chat_id());
    runtime.hibernate_chat(&chat_c.chat_id()).await;

    let resumed = runtime
        .resume_chat(ResumeChatRequest {
            chat_id: chat_c.chat_id(),
            provider,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume chat");
    assert_eq!(resumed.chat_id(), chat_c.chat_id());
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_single_chat_close_isolation_idle_teardown_and_crash_reconnect() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_millis(90)).await;
    let provider = make_codex_provider("codex", "/tmp/codex-idle", true, Vec::new());

    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("A".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create A");

    let chat_b = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("B".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create B");

    let key = CodexPoolKey {
        provider_id: provider.id.clone(),
        binary_path: "codex".to_string(),
        home_path: "/tmp/codex-idle".to_string(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };
    let shared_server = pool.acquire(key);

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(shared_server.active_subscriber_count(), 2);

    // Closing Chat A must NOT terminate the shared server or disrupt Chat B.
    runtime.close_chat(&chat_a.chat_id()).await;
    assert_eq!(shared_server.active_subscriber_count(), 1);
    assert!(shared_server.is_running());

    runtime
        .submit_prompt(
            &chat_b.chat_id(),
            "still_alive".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit B after closing A");

    wait_for_turns(&chat_b, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_b, ChatPhase::Ready, Duration::from_secs(5)).await;
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    // Closing the last subscriber triggers idle teardown after 90ms.
    runtime.close_chat(&chat_b.chat_id()).await;
    assert_eq!(shared_server.active_subscriber_count(), 0);
    let deadline = Instant::now() + Duration::from_secs(2);

    while shared_server.is_running() && Instant::now() < deadline {
        sleep(Duration::from_millis(15)).await;
    }

    assert!(
        !shared_server.is_running(),
        "expected shared server to tear down after idle timeout"
    );

    // Creating Chat C transparently spawns a fresh shared server.
    let chat_c = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("C".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create C");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);
    assert!(shared_server.is_running());

    // Simulating unexpected EOF disconnects attached chats and lets new chats reconnect cleanly.
    state.trigger_latest_crash();
    wait_for_phase(&chat_c, ChatPhase::Error, Duration::from_secs(5)).await;

    let chat_d = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("D".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create D after crash");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 3);

    runtime
        .submit_prompt(
            &chat_d.chat_id(),
            "reconnected_ok".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit D");

    wait_for_turns(&chat_d, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_d, ChatPhase::Ready, Duration::from_secs(5)).await;
    runtime.shutdown().await;
    assert!(!shared_server.is_running());
}

#[tokio::test]
async fn codex_approvals_user_input_elicitation_cancel_and_auth_error() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_codex_provider("codex", "/tmp/codex-interactive", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("Interactive".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");
    let chat_id = chat.chat_id();

    runtime
        .submit_prompt(
            &chat_id,
            "interactive_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit interactive");

    // 1. Command approval -> acceptForSession
    let perm_id_1 = wait_for_permission(&chat).await;

    runtime
        .respond_permission(
            &chat_id,
            &perm_id_1,
            PermissionDecision::Selected {
                option_id: "accept_session".to_string(),
            },
        )
        .expect("reply cmd approval");

    // 2. File change approval -> accept
    let perm_id_2 = wait_for_permission_ne(&chat, &perm_id_1).await;

    runtime
        .respond_permission(
            &chat_id,
            &perm_id_2,
            PermissionDecision::Selected {
                option_id: "accept".to_string(),
            },
        )
        .expect("reply file approval");

    // 3. Sandbox permissions approval -> allow_session
    let perm_id_3 = wait_for_permission_ne(&chat, &perm_id_2).await;

    runtime
        .respond_permission(
            &chat_id,
            &perm_id_3,
            PermissionDecision::Selected {
                option_id: "allow_session".to_string(),
            },
        )
        .expect("reply perm approval");

    // 4. Tool user input question
    let q_id = wait_for_question(&chat).await;
    let mut answers = BTreeMap::new();
    answers.insert("env".to_string(), json!("staging"));
    runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .expect("reply user input");

    // 5. MCP URL elicitation
    let url_id = wait_for_url(&chat).await;
    runtime
        .respond_url(&chat_id, &url_id, UrlDecision::Accepted)
        .expect("reply url elicitation");
    wait_for_turns(&chat, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    // Request 106 was auto-resolved via serverRequest/resolved, so no reply should exist for it.
    assert!(!state.server_replies.lock().contains_key("106"));

    // 6. Interrupt turn and verify queued prompt pauses cleanly.
    runtime
        .submit_prompt(&chat_id, "slow_turn".to_string(), Vec::new(), Vec::new())
        .expect("submit slow turn");
    let wait_deadline = Instant::now() + Duration::from_secs(3);

    while Instant::now() < wait_deadline {
        let (snap, _) = chat.attach(None);
        let has_delta = snap.items.iter().any(|item| match item {
            TranscriptItem::AssistantMessage(msg) => msg.text.contains("Working on long"),
            _ => false,
        });

        if has_delta {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    runtime
        .submit_prompt(
            &chat_id,
            "queued_followup".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("queue followup");

    runtime.cancel_turn(&chat_id).await.expect("cancel turn");
    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;
    assert_eq!(state.interrupts.lock().len(), 1);
    let (after_cancel, _) = chat.attach(None);

    assert_eq!(
        after_cancel
            .slots
            .queued_prompts
            .as_ref()
            .map_or(0, Vec::len),
        1
    );
    assert_eq!(
        after_cancel.slots.queue_paused_reason,
        Some(QueuePauseReason::Cancelled)
    );
    assert!(after_cancel.items.iter().any(|item| matches!(
        item,
        TranscriptItem::TurnStatus(status) if status.status == TurnOutcome::Cancelled
    )));

    // 7. Auth failure transitions to AuthRequired.
    runtime
        .submit_prompt(&chat_id, "auth_fail".to_string(), Vec::new(), Vec::new())
        .expect("submit auth fail");
    wait_for_phase(&chat, ChatPhase::AuthRequired, Duration::from_secs(5)).await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_config_mutations_serialized_and_pool_key_isolation() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider_restricted =
        make_codex_provider("codex-a", "/tmp/codex-home-a", false, Vec::new());

    let provider_other_home = make_codex_provider(
        "codex-b",
        "/tmp/codex-home-b",
        true,
        vec![ProviderEnvVar {
            id: "env-1".to_string(),
            name: "CUSTOM_CODEX_FLAG".to_string(),
            value: "1".to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        }],
    );

    runtime
        .upsert_provider(&provider_restricted)
        .await
        .expect("seed codex-a");
    runtime
        .upsert_provider(&provider_other_home)
        .await
        .expect("seed codex-b");

    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider_restricted,
            cwd: cwd.clone(),
            title: Some("Restricted".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create restricted chat");

    let chat_b = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider_other_home,
            cwd,
            title: Some("Other Home".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create second pool chat");

    assert_eq!(pool.pool_size(), 2);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);
    let chat_a_id = chat_a.chat_id();

    // Bypass mode is enabled by default even for legacy configs with allow_bypass_permissions = false.
    runtime
        .set_mode(&chat_a_id, "full-access".to_string())
        .await
        .expect("full-access should succeed by default");

    assert!(
        chat_a
            .config_options()
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "full-access")
    );

    // Valid mode, model, and effort changes update config options cleanly.
    runtime
        .set_mode(&chat_a_id, "plan".to_string())
        .await
        .expect("set plan mode");
    runtime
        .set_config_option(&chat_a_id, "model".to_string(), "gpt-5.3-mini".to_string())
        .await
        .expect("set model");
    runtime
        .set_config_option(&chat_a_id, "thought_level".to_string(), "high".to_string())
        .await
        .expect("set effort");

    // Failed server model update must not corrupt committed local model state.
    *state.reject_next_settings_model.lock() = Some("gpt-5.4-codex".to_string());
    let reject_err = runtime
        .set_config_option(&chat_a_id, "model".to_string(), "gpt-5.4-codex".to_string())
        .await
        .expect_err("rejected model must fail");
    assert_eq!(reject_err.code(), DomainErrorCode::InvalidRequest);
    let (snap, _) = chat_a.attach(None);

    assert!(
        snap.slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "model" && opt.current_value == "gpt-5.3-mini" })
    );
    assert!(
        snap.slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "thought_level" && opt.current_value == "high" })
    );
    assert_ne!(chat_a.chat_id(), chat_b.chat_id());

    runtime.shutdown().await;
    assert_eq!(pool.pool_size(), 0);
}

#[tokio::test]
async fn json_rpc_queued_cancel_timeout_and_error_codes() {
    let (client_stream, peer_stream) = duplex(1024);
    let (client_read, client_write) = split(client_stream);
    let (peer_read, mut peer_write) = split(peer_stream);

    let transport_config = StdioTransportConfig {
        max_frame_bytes: 2048,
        max_write_queue_items: 16,
        read_channel_capacity: 16,
    };
    let (transport, incoming_rx) =
        StdioLineTransport::start(client_read, client_write, transport_config);
    let (rpc, _events) = JsonRpcClient::start(transport, incoming_rx);

    // 1. Oversized single request fails locally without closing the shared JSON-RPC client.
    let huge = "x".repeat(4096);
    let oversized_err = rpc
        .request("echo", json!({ "data": huge }), DEFAULT_JSON_RPC_TIMEOUT)
        .await
        .expect_err("oversized payload must fail");
    assert_eq!(oversized_err.code(), DomainErrorCode::InvalidRequest);
    assert!(!rpc.is_closed());

    // 2. Fill the tiny duplex pipe buffer so a subsequent enqueue stays queued and can be cancelled.
    let filler = "a".repeat(800);
    let _fill_1 = rpc
        .enqueue_request("slow_fill", json!({ "p": filler }), Duration::from_secs(5))
        .expect("fill 1");
    let _fill_2 = rpc
        .enqueue_request("slow_fill", json!({ "p": filler }), Duration::from_secs(5))
        .expect("fill 2");
    let _fill_3 = rpc
        .enqueue_request("slow_fill", json!({ "p": filler }), Duration::from_secs(5))
        .expect("fill 3");

    let cancellable = rpc
        .enqueue_request(
            "never_sent",
            json!({ "marker": "CANCEL_ME" }),
            Duration::from_secs(5),
        )
        .expect("enqueue cancellable");
    let outcome = cancellable.cancel_token.cancel();
    assert_eq!(outcome, WriteCancelOutcome::RemovedFromQueue);

    let cancel_err = cancellable
        .response
        .await
        .expect_err("cancelled call must return error");
    assert_eq!(cancel_err.code(), DomainErrorCode::InvalidRequest);

    // Now start reading peer stream and respond selectively.
    let seen_methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_methods);

    let peer_task = tokio::spawn(async move {
        let mut reader = BufReader::new(peer_read);
        let mut line = String::new();

        loop {
            line.clear();

            let Ok(bytes) = reader.read_line(&mut line).await else {
                break;
            };
            if bytes == 0 {
                break;
            }
            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };

            let method = msg
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();

            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            seen_clone.lock().push(method.clone());

            let reply = match method.as_str() {
                "slow_fill" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                "hang_once" => continue,
                "missing_method" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "Method not found" }
                }),
                "bad_params" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": "Invalid params" }
                }),
                "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": { "pong": true } }),
                _ => continue,
            };

            let encoded = format!("{reply}\n");
            let _ = peer_write.write_all(encoded.as_bytes()).await;
            let _ = peer_write.flush().await;
        }
    });

    // 3. Per-request timeout fails only that call; client stays open for subsequent calls.
    let timeout_err = rpc
        .request("hang_once", json!({}), Duration::from_millis(50))
        .await
        .expect_err("hang_once must time out");
    assert_eq!(timeout_err.code(), DomainErrorCode::Internal);
    assert!(!rpc.is_closed());

    // 4. JSON-RPC error code mapping.
    let unsupported_err = rpc
        .request("missing_method", json!({}), DEFAULT_JSON_RPC_TIMEOUT)
        .await
        .expect_err("missing_method must fail");
    assert_eq!(unsupported_err.code(), DomainErrorCode::Unsupported);
    let invalid_err = rpc
        .request("bad_params", json!({}), DEFAULT_JSON_RPC_TIMEOUT)
        .await
        .expect_err("bad_params must fail");
    assert_eq!(invalid_err.code(), DomainErrorCode::InvalidRequest);

    // 5. Healthy request succeeds and cancelled method was never transmitted.
    let ok = rpc
        .request("ping", json!({}), DEFAULT_JSON_RPC_TIMEOUT)
        .await
        .expect("ping must succeed");
    assert_eq!(ok["pong"], json!(true));
    assert!(!seen_methods.lock().iter().any(|m| m == "never_sent"));
    rpc.close().await;
    peer_task.abort();
}

#[tokio::test]
async fn codex_oversized_prompt_and_missing_resume_isolate_shared_server() {
    let state = FakeCodexState::new(Duration::ZERO);
    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });

    let pool = CodexProcessPool::with_options(
        connector,
        Duration::from_secs(30),
        StdioTransportConfig {
            max_frame_bytes: 2048,
            max_write_queue_items: 16,
            read_channel_capacity: 64,
        },
    );

    let key = CodexPoolKey {
        provider_id: ProviderId::from("codex-iso"),
        binary_path: "codex".to_string(),
        home_path: "/tmp/codex-iso".to_string(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    let server = pool.acquire(key);
    let (client_a, _rx_a) = CodexClient::new(Arc::clone(&server));
    let (client_b, _rx_b) = CodexClient::new(Arc::clone(&server));

    client_a.initialize().await.expect("init A");
    client_b.initialize().await.expect("init B");

    let start_a = client_a
        .open_session(OpenSessionRequest::start(
            "/tmp/ws".to_string(),
            Vec::new(),
            Vec::new(),
        ))
        .await
        .expect("start A");

    let start_b = client_b
        .open_session(OpenSessionRequest::start(
            "/tmp/ws".to_string(),
            Vec::new(),
            Vec::new(),
        ))
        .await
        .expect("start B");

    // Oversized prompt on Client A must fail locally without tearing down shared server.
    let huge_prompt = PromptSubmission {
        text: "z".repeat(4096),
        images: Vec::new(),
        references: Vec::new(),
        title_prompt: None,
    };

    let err = client_a
        .send_prompt(start_a.external_chat_id.clone(), huge_prompt)
        .await
        .expect_err("oversized prompt should fail");
    assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    assert!(server.is_running());

    // Missing thread resume returns NotFound without breaking shared server.
    let missing_err = client_a
        .open_session(OpenSessionRequest::with_mode(
            OpenSessionMode::Resume(ExternalChatId::from("missing-thread")),
            "/tmp/ws".to_string(),
            Vec::new(),
            Vec::new(),
        ))
        .await
        .expect_err("missing thread should return not found");
    assert_eq!(missing_err.code(), DomainErrorCode::NotFound);
    assert!(server.is_running());

    // Client B on the same shared server continues operating with zero reconnects.
    let ok_prompt = PromptSubmission {
        text: "still_healthy".to_string(),
        images: Vec::new(),
        references: Vec::new(),
        title_prompt: None,
    };

    let outcome = client_b
        .send_prompt(start_b.external_chat_id.clone(), ok_prompt)
        .await
        .expect("client B turn must succeed");
    assert_eq!(outcome.stop_reason, PromptStopReason::EndTurn);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    // Concurrent config mutations serialize cleanly without clobbering each other.
    let (m_res, mod_res, eff_res) = tokio::join!(
        client_b.set_config_option(
            start_b.external_chat_id.clone(),
            "mode".to_string(),
            "plan".to_string(),
        ),
        client_b.set_config_option(
            start_b.external_chat_id.clone(),
            "model".to_string(),
            "gpt-5.3-mini".to_string(),
        ),
        client_b.set_config_option(
            start_b.external_chat_id.clone(),
            "thought_level".to_string(),
            "high".to_string(),
        ),
    );
    m_res.expect("mode ok");

    mod_res.expect("model ok");
    let final_opts = eff_res.expect("effort ok");

    assert!(
        final_opts
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "plan")
    );
    assert!(
        final_opts
            .iter()
            .any(|opt| opt.id == "model" && opt.current_value == "gpt-5.3-mini")
    );
    assert!(
        final_opts
            .iter()
            .any(|opt| opt.id == "thought_level" && opt.current_value == "high")
    );

    client_a.close().await;
    client_b.close().await;
    pool.shutdown().await;
}

#[tokio::test]
async fn codex_driver_lifecycle_conformance() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_codex_provider("codex", "", true, Vec::new());

    assert_driver_lifecycle_conformance(&runtime, workspace_id, provider, cwd, "codex").await;

    runtime.shutdown().await;
}
