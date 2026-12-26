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
    AgentClient, OpenSessionMode, OpenSessionRequest, PromptStopReason, PromptSubmission,
    QuestionDecision, UrlDecision,
};
use nmd_chat::codex::{CodexClient, CodexPoolKey, CodexProcessPool, CodexSharedServer};
use nmd_chat::json_rpc::{DEFAULT_JSON_RPC_TIMEOUT, JsonRpcClient};
use nmd_chat::runtime::{ChatRuntime, DefaultAgentClientFactory};
use nmd_chat::stdio_transport::{StdioTransportConfig, WriteCancelOutcome};
use nmd_protocol::chat::{ChatPhase, ToolCallStatus, ToolDiffChangeType, TranscriptItem};
use nmd_storage::provider::{
    CodexProviderOptions, ProviderConfig, ProviderEnvVar, ProviderOptions,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;

use self::fake_server::{FakeCodexConnector, FakeCodexState};
use crate::common::conformance::{
    PooledServerProbe, assert_driver_lifecycle_conformance,
    assert_pooled_driver_isolation_idle_and_reconnect, assert_slow_cancel_pauses_queue,
};
use crate::common::duplex::{spawn_json_line_peer, start_duplex_stdio_transport, str_field};
use crate::common::{
    assistant_text, config_value, create_chat_req, create_test_chat, fork_chat_req,
    has_config_value, make_provider, resume_chat_req, select_permission, start_runtime_env,
    thought_text, wait_for_permission, wait_for_permission_ne, wait_for_question,
    wait_for_turn_count, wait_for_url, wait_until_phase,
};

struct CodexServerProbe {
    state: Arc<FakeCodexState>,
    server: Arc<CodexSharedServer>,
}

impl PooledServerProbe for CodexServerProbe {
    fn spawn_count(&self) -> usize {
        self.state.spawn_count.load(Ordering::SeqCst)
    }

    fn active_subscriber_count(&self) -> usize {
        self.server.active_subscriber_count()
    }

    fn is_running(&self) -> bool {
        self.server.is_running()
    }

    fn trigger_crash(&self) {
        self.state.trigger_latest_crash();
    }
}

fn make_codex_provider(
    id: &str,
    home_path: &str,
    allow_bypass_permissions: bool,
    env: Vec<ProviderEnvVar>,
) -> ProviderConfig {
    make_provider(
        id,
        "Codex",
        "codex",
        true,
        2,
        ProviderOptions::Codex(CodexProviderOptions {
            binary_path: "codex".to_string(),
            home_path: home_path.to_string(),
            allow_bypass_permissions,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env,
    )
}

fn make_codex_pool_key(provider_id: &str, binary_path: &str, home_path: &str) -> CodexPoolKey {
    CodexPoolKey {
        provider_id: ProviderId::from(provider_id),
        binary_path: binary_path.to_string(),
        home_path: home_path.to_string(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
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
        runtime.create_chat(create_chat_req(
            workspace_id.clone(),
            provider.clone(),
            cwd.clone(),
            Some("Chat A"),
        )),
        runtime.create_chat(create_chat_req(
            workspace_id.clone(),
            provider.clone(),
            cwd.clone(),
            Some("Chat B"),
        )),
        runtime.create_chat(create_chat_req(
            workspace_id.clone(),
            provider.clone(),
            cwd.clone(),
            Some("Chat C"),
        )),
    );

    let (chat_a, chat_b, chat_c) = (
        r1.expect("chat A"),
        r2.expect("chat B"),
        r3.expect("chat C"),
    );

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(state.initialize_count.load(Ordering::SeqCst), 1);
    assert_eq!(pool.pool_size(), 1);

    let (snap_a, _) = chat_a.attach(None).await;
    assert!(config_value(&snap_a.slots.config_options, "mode").is_some());
    assert!(has_config_value(
        &snap_a.slots.config_options,
        "model",
        "gpt-5.4-codex"
    ));
    assert!(has_config_value(
        &snap_a.slots.config_options,
        "thought_level",
        "medium"
    ));

    // Run full rich turn on Chat A and echo turn on Chat B simultaneously.
    runtime
        .submit_prompt(
            &chat_a.chat_id(),
            "run_full_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit A");

    runtime
        .submit_prompt(
            &chat_b.chat_id(),
            "only_for_b".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit B");

    for chat in [&chat_a, &chat_b] {
        wait_for_turn_count(chat, 1).await;
        wait_until_phase(chat, ChatPhase::Ready).await;
    }

    let (final_a, _) = chat_a.attach(None).await;
    let (final_b, _) = chat_b.attach(None).await;
    assert_eq!(assistant_text(&final_a), "Thread A complete.");
    assert_eq!(thought_text(&final_a), "Inspecting repository layout");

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

    let assistant_b = assistant_text(&final_b);
    assert!(assistant_b.contains("only_for_b"));
    assert!(!assistant_b.contains("Thread A"));
    assert!(final_b.slots.plan.is_empty());

    // Verify list_chats directly via CodexClient on the same shared server, plus fork & resume.
    let shared = pool.acquire(make_codex_pool_key(
        provider.id.as_str(),
        "codex",
        "/tmp/codex-home",
    ));
    let (probe_client, _probe_rx) = CodexClient::new(shared);
    probe_client.initialize().await.expect("probe init");

    let listed = probe_client
        .list_chats(Some(cwd.clone()))
        .await
        .expect("list threads");
    assert_eq!(listed.len(), 3);
    probe_client.close().await;

    let forked = runtime
        .fork_chat(fork_chat_req(chat_a.chat_id(), provider.clone(), None))
        .await
        .expect("fork chat");
    assert_ne!(forked.chat_id(), chat_a.chat_id());
    runtime.hibernate_chat(&chat_c.chat_id()).await;

    let resumed = runtime
        .resume_chat(resume_chat_req(chat_c.chat_id(), provider))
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
    let key = make_codex_pool_key(provider.id.as_str(), "codex", "/tmp/codex-idle");

    assert_pooled_driver_isolation_idle_and_reconnect(
        &runtime,
        workspace_id,
        provider,
        cwd,
        "reconnected_ok",
        || CodexServerProbe {
            state: Arc::clone(&state),
            server: pool.acquire(key),
        },
    )
    .await;
}

#[tokio::test]
async fn codex_approvals_user_input_elicitation_cancel_and_auth_error() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_codex_provider("codex", "/tmp/codex-interactive", true, Vec::new());

    let chat = create_test_chat(&runtime, workspace_id, provider, cwd, Some("Interactive")).await;
    let chat_id = chat.chat_id();

    runtime
        .submit_prompt(
            &chat_id,
            "interactive_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit interactive");

    // 1-3. Command, file change, and sandbox permission approvals.
    let perm_id_1 = wait_for_permission(&chat).await;
    runtime
        .respond_permission(&chat_id, &perm_id_1, select_permission("accept_session"))
        .await
        .expect("reply cmd approval");

    let perm_id_2 = wait_for_permission_ne(&chat, &perm_id_1).await;
    runtime
        .respond_permission(&chat_id, &perm_id_2, select_permission("accept"))
        .await
        .expect("reply file approval");

    let perm_id_3 = wait_for_permission_ne(&chat, &perm_id_2).await;
    runtime
        .respond_permission(&chat_id, &perm_id_3, select_permission("allow_session"))
        .await
        .expect("reply perm approval");

    // 4. Tool user input question.
    let q_id = wait_for_question(&chat).await;
    let answers = BTreeMap::from([("env".to_string(), json!("staging"))]);
    runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .expect("reply user input");

    // 5. MCP URL elicitation.
    let url_id = wait_for_url(&chat).await;
    runtime
        .respond_url(&chat_id, &url_id, UrlDecision::Accepted)
        .await
        .expect("reply url elicitation");
    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    // Request 106 was auto-resolved via serverRequest/resolved, so no reply should exist for it.
    assert!(!state.server_replies.lock().contains_key("106"));

    // 6. Interrupt turn and verify queued prompt pauses cleanly.
    assert_slow_cancel_pauses_queue(
        &runtime,
        &chat,
        "slow_turn",
        "Working on long",
        "queued_followup",
        2,
    )
    .await;

    assert_eq!(state.interrupts.lock().len(), 1);

    // 7. Auth failure transitions to AuthRequired.
    runtime
        .submit_prompt(&chat_id, "auth_fail".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit auth fail");
    wait_until_phase(&chat, ChatPhase::AuthRequired).await;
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

    let chat_a = create_test_chat(
        &runtime,
        workspace_id.clone(),
        provider_restricted,
        cwd.clone(),
        Some("Restricted"),
    )
    .await;

    let chat_b = create_test_chat(
        &runtime,
        workspace_id,
        provider_other_home,
        cwd,
        Some("Other Home"),
    )
    .await;

    assert_eq!(pool.pool_size(), 2);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);
    let chat_a_id = chat_a.chat_id();

    // Bypass mode is enabled by default even for legacy configs with allow_bypass_permissions = false.
    runtime
        .set_mode(&chat_a_id, "full-access".to_string())
        .await
        .expect("full-access should succeed by default");

    assert!(has_config_value(
        &chat_a.config_options(),
        "mode",
        "full-access"
    ));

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
    let (snap, _) = chat_a.attach(None).await;

    assert!(has_config_value(
        &snap.slots.config_options,
        "model",
        "gpt-5.3-mini"
    ));
    assert!(has_config_value(
        &snap.slots.config_options,
        "thought_level",
        "high"
    ));
    assert_ne!(chat_a.chat_id(), chat_b.chat_id());

    runtime.shutdown().await;
    assert_eq!(pool.pool_size(), 0);
}

#[tokio::test]
async fn json_rpc_queued_cancel_timeout_and_error_codes() {
    let transport_config = StdioTransportConfig {
        max_frame_bytes: 2048,
        max_write_queue_items: 16,
        read_channel_capacity: 16,
    };
    let (transport, incoming_rx, peer_read, peer_write) =
        start_duplex_stdio_transport(1024, transport_config);
    let (rpc, _events) = JsonRpcClient::start(transport, incoming_rx);

    // 1. Oversized single request fails locally without closing the shared JSON-RPC client.
    let oversized_err = rpc
        .request(
            "echo",
            json!({ "data": "x".repeat(4096) }),
            DEFAULT_JSON_RPC_TIMEOUT,
        )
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

    assert_eq!(
        cancellable.cancel_token.cancel(),
        WriteCancelOutcome::RemovedFromQueue
    );
    let cancel_err = cancellable
        .response
        .await
        .expect_err("cancelled call must return error");
    assert_eq!(cancel_err.code(), DomainErrorCode::InvalidRequest);

    // Now start reading peer stream and respond selectively.
    let seen_methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_methods);

    let (_tx, peer_task) = spawn_json_line_peer(peer_read, peer_write, None, move |msg, tx| {
        let method = str_field(&msg, "method").to_string();
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        seen_clone.lock().push(method.clone());

        match method.as_str() {
            "slow_fill" => tx.rpc_ok(id, json!({})),
            "missing_method" => tx.rpc_err(id, -32601, "Method not found"),
            "bad_params" => tx.rpc_err(id, -32602, "Invalid params"),
            "ping" => tx.rpc_ok(id, json!({ "pong": true })),
            _ => {}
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
    for (method, expected_code) in [
        ("missing_method", DomainErrorCode::Unsupported),
        ("bad_params", DomainErrorCode::InvalidRequest),
    ] {
        let err = rpc
            .request(method, json!({}), DEFAULT_JSON_RPC_TIMEOUT)
            .await
            .expect_err("rpc method must fail");
        assert_eq!(err.code(), expected_code);
    }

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

    let server = pool.acquire(make_codex_pool_key("codex-iso", "codex", "/tmp/codex-iso"));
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
    let err = client_a
        .send_prompt(
            start_a.external_chat_id.clone(),
            PromptSubmission {
                text: "z".repeat(4096),
                images: Vec::new(),
                references: Vec::new(),
                title_prompt: None,
            },
        )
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
    let outcome = client_b
        .send_prompt(
            start_b.external_chat_id.clone(),
            PromptSubmission {
                text: "still_healthy".to_string(),
                images: Vec::new(),
                references: Vec::new(),
                title_prompt: None,
            },
        )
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

    for (id, value) in [
        ("mode", "plan"),
        ("model", "gpt-5.3-mini"),
        ("thought_level", "high"),
    ] {
        assert!(has_config_value(&final_opts, id, value));
    }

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
