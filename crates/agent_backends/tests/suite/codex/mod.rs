mod fake_server;
mod features;
mod steer_and_questions;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_agent_backends::codex::{CodexClient, CodexPoolKey, CodexProcessPool, CodexSharedServer};
use nmd_agent_backends::{HarnessTestOverrides, builtin_registry_with_overrides};
use nmd_base::error::DomainErrorCode;
use nmd_base::id::ProviderId;
use nmd_chat::agent_client::{
    AgentClient, OpenSessionRequest, PromptStopReason, PromptSubmission, SharedAgentClient,
};
use nmd_chat::harness::HarnessRegistryInit;
use nmd_chat::json_rpc::{DEFAULT_JSON_RPC_TIMEOUT, JsonRpcClient};
use nmd_chat::stdio_transport::{StdioTransportConfig, WriteCancelOutcome};
use nmd_protocol::chat::{ToolDiffChangeType, TranscriptItem};
use nmd_protocol::provider::ProviderType;
use nmd_storage::provider::{HarnessOptions, ProviderConfig, ProviderEnvVar};
use parking_lot::Mutex;
use serde_json::{Value, json};

use self::fake_server::{FakeCodexConnector, FakeCodexState};
use crate::common::conformance::{
    ConfigRollbackSpec, InteractiveConformanceSpec, PooledBackend, PooledMultiplexSpec,
    assert_config_mutations_and_rollback_conformance, assert_driver_lifecycle_conformance,
    assert_interactive_cancel_and_auth_conformance, assert_missing_resume_not_found,
    assert_pooled_driver_isolation_idle_and_reconnect,
    assert_pooled_multiplex_and_isolation_conformance, assert_two_provider_pool_isolation,
};
use crate::common::duplex::{spawn_json_line_peer, start_duplex_stdio_transport, str_field};
use crate::common::{BackendTestHarness, has_config_value, make_provider};

struct CodexBackend {
    fake: Arc<FakeCodexState>,
    pool: Arc<CodexProcessPool>,
    home_path: String,
}

impl CodexBackend {
    fn server(&self, provider_id: &ProviderId) -> Arc<CodexSharedServer> {
        self.pool.acquire(make_codex_pool_key(
            provider_id.as_str(),
            "codex",
            &self.home_path,
        ))
    }
}

impl PooledBackend for CodexBackend {
    fn spawn_count(&self) -> usize {
        self.fake.spawn_count.load(Ordering::SeqCst)
    }

    fn pool_size(&self) -> usize {
        self.pool.pool_size()
    }

    fn active_subscriber_count(&self, provider_id: &ProviderId) -> usize {
        self.server(provider_id).active_subscriber_count()
    }

    fn is_server_running(&self, provider_id: &ProviderId) -> bool {
        self.server(provider_id).is_running()
    }

    fn trigger_crash(&self) {
        self.fake.trigger_latest_crash();
    }

    fn open_probe_client(&self, provider_id: &ProviderId) -> SharedAgentClient {
        CodexClient::new(self.server(provider_id)).0 as SharedAgentClient
    }
}

type CodexHarness = BackendTestHarness<CodexBackend>;

fn text_submission(text: impl Into<String>) -> PromptSubmission {
    PromptSubmission {
        text: text.into(),
        images: Vec::new(),
        references: Vec::new(),
        title_prompt: None,
        async_question_replies: None,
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
        HarnessOptions {
            command: "codex".to_string(),
            config_dir: home_path.to_string(),
            allow_bypass_permissions,
            ..HarnessOptions::default_for(ProviderType::Codex)
        },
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

async fn setup_codex_harness(
    fake: Arc<FakeCodexState>,
    idle_shutdown: Duration,
    home_path: &str,
) -> CodexHarness {
    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&fake),
    });
    let pool =
        CodexProcessPool::with_options(connector, idle_shutdown, StdioTransportConfig::default());

    let harnesses = builtin_registry_with_overrides(
        HarnessRegistryInit::default(),
        HarnessTestOverrides {
            codex_pool: Some(Arc::clone(&pool)),
            ..HarnessTestOverrides::default()
        },
    );

    let provider = make_codex_provider("codex", home_path, true, Vec::new());

    BackendTestHarness::start_with_registry(
        "ws-codex",
        "Codex Workspace",
        Some("codex"),
        provider,
        harnesses,
        5,
        CodexBackend {
            fake,
            pool,
            home_path: home_path.to_string(),
        },
    )
    .await
}

#[tokio::test]
async fn codex_pool_multiplexes_sessions_dedups_cold_start_and_isolates_threads() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::from_millis(35)),
        Duration::from_secs(30),
        "/tmp/codex-home",
    )
    .await;

    assert_pooled_multiplex_and_isolation_conformance(
        &harness,
        PooledMultiplexSpec {
            titles: ["Chat A", "Chat B", "Chat C"],
            expected_model: "gpt-5.4-codex",
            expected_thought_level: "medium",
            expected_assistant_a: "Thread A complete.",
            expected_thought_a: "Inspecting repository layout",
            shell_tool_name: "commandExecution",
            shell_output_needle: Some("test result: ok."),
            diff_tool_name: "fileChange",
            expected_diff_count: 2,
            expected_usage: (18_400, 200_000),
            leaked_needle_for_b: "Thread A",
        },
        |_| {
            assert_eq!(
                harness.state.fake.initialize_count.load(Ordering::SeqCst),
                1
            );
        },
        |final_a| {
            assert!(final_a.items.iter().any(|item| matches!(
                item,
                TranscriptItem::ToolCall(tc)
                    if tc.name == "fileChange"
                        && tc.diffs.as_ref().is_some_and(|diffs| {
                            diffs[0].change_type == Some(ToolDiffChangeType::Edited)
                                && diffs[1].change_type == Some(ToolDiffChangeType::Added)
                                && diffs[1]
                                    .precomputed
                                    .as_ref()
                                    .is_some_and(|pre| pre.added == 1 && pre.deleted == 0)
                        })
            )));
            assert!(final_a.items.iter().any(|item| matches!(
                item,
                TranscriptItem::ToolCall(tc)
                    if tc.name == "niumadev__render_html"
                        && tc.output_text.as_deref().is_some_and(|out| out.contains("r-123"))
            )));
        },
        |_| {},
    )
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn codex_single_chat_close_isolation_idle_teardown_and_crash_reconnect() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_millis(90),
        "/tmp/codex-idle",
    )
    .await;

    assert_pooled_driver_isolation_idle_and_reconnect(&harness, "reconnected_ok").await;
}

#[tokio::test]
async fn codex_approvals_user_input_elicitation_cancel_and_auth_error() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(30),
        "/tmp/codex-interactive",
    )
    .await;

    assert_interactive_cancel_and_auth_conformance(
        &harness,
        InteractiveConformanceSpec {
            chat_title: Some("Interactive"),
            prompt: "interactive_turn",
            permissions: &["accept_session", "accept", "allow_session"],
            check_permission: None,
            question_answer: ("env", json!("staging")),
            check_question: None,
            url_host: Some(None),
            slow_prompt: "slow_turn",
            slow_needle: "Working on long",
            queued_prompt: "queued_followup",
            cancel_expected_turns: 2,
            auth_prompt: "auth_fail",
            auth_expected_turns: None,
        },
        async |_, _| {
            // Request 106 was auto-resolved via serverRequest/resolved, so no reply should exist for it.
            assert!(!harness.state.fake.server_replies.lock().contains_key("106"));
        },
        |_| {
            assert_eq!(harness.state.fake.interrupts.lock().len(), 1);
        },
    )
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn codex_config_mutations_serialized_and_pool_key_isolation() {
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(30),
        "",
    )
    .await;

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

    let (chat_a, _chat_b) = assert_two_provider_pool_isolation(
        &harness,
        provider_restricted,
        provider_other_home,
        "Restricted",
        "Other Home",
    )
    .await;

    // Bypass mode is enabled by default even for legacy configs with allow_bypass_permissions = false.
    harness.set_mode(&chat_a.chat_id(), "full-access").await;

    assert!(has_config_value(
        &chat_a.config_options(),
        "mode",
        "full-access"
    ));

    assert_config_mutations_and_rollback_conformance(
        &harness.runtime,
        &chat_a,
        ConfigRollbackSpec {
            mode: Some("plan"),
            ordered_options: &[("model", "gpt-5.3-mini"), ("thought_level", "high")],
            sequential_rejected: Some((
                "model",
                "gpt-5.4-codex",
                Some(DomainErrorCode::InvalidRequest),
            )),
            expected_values: &[("model", "gpt-5.3-mini"), ("thought_level", "high")],
            ..ConfigRollbackSpec::default()
        },
        || {
            *harness.state.fake.reject_next_settings_model.lock() =
                Some("gpt-5.4-codex".to_string());
        },
    )
    .await;

    harness.shutdown().await;
    assert_eq!(harness.state.pool.pool_size(), 0);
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

    let _fills: Vec<_> = (0..3)
        .map(|_| {
            rpc.enqueue_request("slow_fill", json!({ "p": filler }), Duration::from_secs(5))
                .expect("fill")
        })
        .collect();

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
            text_submission("z".repeat(4096)),
        )
        .await
        .expect_err("oversized prompt should fail");
    assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    assert!(server.is_running());

    // Missing thread resume returns NotFound without breaking shared server.
    assert_missing_resume_not_found(&*client_a, "/tmp/ws".to_string(), "missing-thread").await;
    assert!(server.is_running());

    // Client B on the same shared server continues operating with zero reconnects.
    let outcome = client_b
        .send_prompt(
            start_b.external_chat_id.clone(),
            text_submission("still_healthy"),
        )
        .await
        .expect("client B turn must succeed");
    assert_eq!(outcome.stop_reason, PromptStopReason::EndTurn);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    // Concurrent config mutations serialize cleanly without clobbering each other.
    let (m_res, mod_res, eff_res) = tokio::join!(
        client_b.set_config_option(
            start_b.external_chat_id.clone(),
            "mode".into(),
            "plan".into()
        ),
        client_b.set_config_option(
            start_b.external_chat_id.clone(),
            "model".into(),
            "gpt-5.3-mini".into(),
        ),
        client_b.set_config_option(
            start_b.external_chat_id.clone(),
            "thought_level".into(),
            "high".into(),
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
    let harness = setup_codex_harness(
        FakeCodexState::new(Duration::ZERO),
        Duration::from_secs(30),
        "",
    )
    .await;
    assert_driver_lifecycle_conformance(&harness, "codex").await;
    harness.shutdown().await;
}
