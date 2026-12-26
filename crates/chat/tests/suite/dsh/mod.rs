mod fake_server;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{ExternalChatId, McpServerId, WorkspaceId};
use nmd_chat::agent_client::{AgentClient, OpenSessionMode, OpenSessionRequest, QuestionDecision};
use nmd_chat::dsh::normalize::{
    build_dsh_patch_spec, build_dsh_web_cli_args, compute_dsh_mcp_fingerprint,
    parse_dsh_launch_url_line,
};
use nmd_chat::dsh::{DshClient, DshProcessPool, DshSharedServer, parse_http_url};
use nmd_chat::mcp::{HTML_RENDER_MCP_SERVER_NAME, post_mcp_loopback_request};
use nmd_chat::runtime::{ChatRuntime, DefaultAgentClientFactory};
use nmd_protocol::chat::{
    BackgroundTaskStatus, ChatPhase, NoticeType, SlashCommandType, ToolCallStatus, TranscriptItem,
};
use nmd_storage::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::provider::{DshProviderOptions, ProviderConfig, ProviderEnvVar, ProviderOptions};
use serde_json::json;
use tempfile::TempDir;
use tokio::time::sleep;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

use self::fake_server::{FakeDshConnector, FakeDshState};
use crate::common::conformance::{
    PooledServerProbe, assert_driver_lifecycle_conformance,
    assert_pooled_driver_isolation_idle_and_reconnect, assert_slow_cancel_pauses_queue,
};
use crate::common::{
    DEFAULT_WAIT, assistant_text, config_value, create_chat_req, create_test_chat, fork_chat_req,
    has_config_value, make_provider, resume_chat_req, select_permission, start_runtime_env,
    submit_and_wait, thought_text, wait_for_permission, wait_for_question, wait_for_title,
    wait_for_turn_count, wait_until, wait_until_phase,
};

struct DshServerProbe {
    state: Arc<FakeDshState>,
    server: Arc<DshSharedServer>,
}

impl PooledServerProbe for DshServerProbe {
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
        self.state.trigger_latest_ws_crash();
    }
}

fn make_dsh_provider(
    id: &str,
    home_path: &str,
    allow_bypass_permissions: bool,
    env: Vec<ProviderEnvVar>,
) -> ProviderConfig {
    make_provider(
        id,
        "DeepSeek Harness",
        "dsh",
        true,
        3,
        ProviderOptions::Dsh(DshProviderOptions {
            binary_path: "dsh".to_string(),
            home_path: home_path.to_string(),
            allow_bypass_permissions,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env,
    )
}

async fn setup_dsh_runtime(
    state: Arc<FakeDshState>,
    idle_shutdown: Duration,
) -> (
    TempDir,
    WorkspaceId,
    String,
    Arc<DshProcessPool>,
    Arc<ChatRuntime>,
) {
    let connector = Arc::new(FakeDshConnector { state });
    let pool = DshProcessPool::with_options(connector, idle_shutdown, Duration::from_secs(10));
    let factory = Arc::new(DefaultAgentClientFactory::with_dsh_pool(Arc::clone(&pool)));
    let provider = make_dsh_provider("dsh", "", true, Vec::new());

    let env = start_runtime_env(
        "ws-dsh",
        "DSH Workspace",
        Some("dsh"),
        Some(&provider),
        factory,
        5,
    )
    .await;
    let cwd = env.workspace_dir.to_string_lossy().to_string();
    (env.temp, env.workspace_id, cwd, pool, env.runtime)
}

#[test]
fn dsh_patch_yaml_and_http_ws_primitives() {
    // Official RFC 6455 Section 1.3 Sec-WebSocket-Accept vector.
    assert_eq!(
        derive_accept_key(b"dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
    assert_eq!(
        parse_dsh_launch_url_line("  dsh web: http://127.0.0.1:41234/?token=abc123  "),
        Some("http://127.0.0.1:41234/?token=abc123".to_string())
    );
    assert_eq!(parse_dsh_launch_url_line("starting dsh..."), None);

    let parsed = parse_http_url("http://127.0.0.1:41234/?token=abc").expect("parse url");
    assert_eq!(parsed.host_port, "127.0.0.1:41234");
    assert_eq!(parsed.base_url, "http://127.0.0.1:41234");
    assert_eq!(parsed.path_and_query, "/?token=abc");

    let cli_args = build_dsh_web_cli_args(None, &["--verbose".to_string()]);
    assert!(cli_args.windows(2).any(|w| w == ["--profile", "web"]));
    assert!(cli_args.contains(&"--no-open".to_string()));
    assert!(cli_args.contains(&"--verbose".to_string()));

    let servers = vec![
        McpServerConfig {
            id: McpServerId::from("srv-1"),
            name: "niumadev".to_string(),
            scope: McpServerScope::Global,
            workspace_id: None,
            enabled: true,
            transport: McpTransportConfig::Http {
                url: "http://127.0.0.1:9000/mcp".to_string(),
                headers: vec![McpKeyValueEntry {
                    name: "Authorization".to_string(),
                    value: "Bearer super-secret-value".to_string(),
                }],
                launch: None,
            },
            updated_at_ms: 1,
        },
        McpServerConfig {
            id: McpServerId::from("srv-2"),
            name: "local_tools".to_string(),
            scope: McpServerScope::Global,
            workspace_id: None,
            enabled: true,
            transport: McpTransportConfig::Stdio {
                command: "node".to_string(),
                args: vec!["tool.js".to_string()],
                env: vec![McpKeyValueEntry {
                    name: "API_TOKEN".to_string(),
                    value: "raw-stdio-secret".to_string(),
                }],
                share_via_http: false,
            },
            updated_at_ms: 1,
        },
    ];
    let spec = build_dsh_patch_spec(&servers);

    for needle in [
        "surfaceContext: false",
        "transport: streamable-http",
        "transport: stdio",
    ] {
        assert!(spec.yaml.contains(needle));
    }

    for secret in ["super-secret-value", "raw-stdio-secret"] {
        assert!(!spec.yaml.contains(secret));
    }

    assert!(
        spec.extra_env
            .values()
            .any(|v| v == "Bearer super-secret-value")
    );
    assert!(spec.extra_env.values().any(|v| v == "raw-stdio-secret"));
    assert!(!spec.mcp_fingerprint.is_empty());
    assert_eq!(spec.mcp_fingerprint, compute_dsh_mcp_fingerprint(&servers));
}

#[tokio::test]
async fn dsh_pool_multiplexes_sessions_dedups_cold_start_and_isolates_streams() {
    let state = FakeDshState::new(Duration::from_millis(35));
    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_dsh_provider("dsh", "/tmp/dsh-home", true, Vec::new());

    let (r1, r2, r3) = tokio::join!(
        runtime.create_chat(create_chat_req(
            workspace_id.clone(),
            provider.clone(),
            cwd.clone(),
            Some("DSH A"),
        )),
        runtime.create_chat(create_chat_req(
            workspace_id.clone(),
            provider.clone(),
            cwd.clone(),
            Some("DSH B"),
        )),
        runtime.create_chat(create_chat_req(
            workspace_id.clone(),
            provider.clone(),
            cwd.clone(),
            Some("DSH C"),
        )),
    );

    let (chat_a, chat_b, chat_c) = (
        r1.expect("chat A"),
        r2.expect("chat B"),
        r3.expect("chat C"),
    );

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(state.auth_exchanges.load(Ordering::SeqCst), 1);
    assert_eq!(state.ws_connections.load(Ordering::SeqCst), 1);
    assert_eq!(pool.pool_size(), 1);

    let (snap_a, _) = chat_a.attach(None).await;

    assert!(config_value(&snap_a.slots.config_options, "mode").is_some());
    assert!(has_config_value(
        &snap_a.slots.config_options,
        "model",
        "deepseek-official/deepseek-reasoner"
    ));
    assert!(has_config_value(
        &snap_a.slots.config_options,
        "thought_level",
        "medium"
    ));
    assert!(
        snap_a
            .slots
            .commands
            .iter()
            .any(|cmd| cmd.name == "compact" && cmd.command_type == SlashCommandType::Command)
    );
    assert!(
        snap_a
            .slots
            .commands
            .iter()
            .any(|cmd| cmd.name == "review-skill" && cmd.command_type == SlashCommandType::Skill)
    );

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

    assert!(state.pong_count.load(Ordering::SeqCst) >= 1);
    let (final_a, _) = chat_a.attach(None).await;
    let (final_b, _) = chat_b.attach(None).await;
    assert_eq!(assistant_text(&final_a), "Session A complete.");
    assert_eq!(thought_text(&final_a), "Checking workspace files");

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "bash" && tc.status == ToolCallStatus::Completed && tc.exit_code == Some(0)
        }
        _ => false,
    }));

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "edit"
                && tc.diffs.as_ref().is_some_and(|diffs| {
                    diffs.len() == 1
                        && diffs[0].path == "src/lib.rs"
                        && diffs[0].old_text.is_none()
                        && diffs[0].new_text.is_empty()
                        && diffs[0].precomputed.as_ref().is_some_and(|pre| {
                            pre.added == 1
                                && pre.deleted == 1
                                && pre
                                    .hunks
                                    .iter()
                                    .flat_map(|h| h.lines.iter())
                                    .any(|line| line == "+fn updated() {}")
                        })
                })
        }
        _ => false,
    }));

    assert_eq!(final_a.slots.plan.len(), 2);
    assert_eq!(
        final_a
            .slots
            .usage
            .map(|u| (u.used_tokens, u.window_tokens)),
        Some((12_500, 128_000))
    );
    assert!(
        final_a
            .slots
            .background_tasks
            .as_ref()
            .is_some_and(|tasks| tasks
                .iter()
                .any(|t| t.status == BackgroundTaskStatus::Running))
    );

    let assistant_b = assistant_text(&final_b);
    assert!(assistant_b.contains("only_for_b"));
    assert!(!assistant_b.contains("Session A"));

    // Verify list_chats filters out subagents, plus fork and hibernate/resume.
    let shared = pool
        .servers_for_provider(&provider.id)
        .into_iter()
        .next()
        .expect("pooled dsh server");
    let (probe, _probe_rx) = DshClient::new(shared);
    probe.initialize().await.expect("probe init");

    let listed = probe
        .list_chats(Some(cwd.clone()))
        .await
        .expect("list chats");
    assert_eq!(listed.len(), 3);
    assert!(
        listed
            .iter()
            .all(|c| c.external_chat_id.as_str() != "dsh-subagent-hidden")
    );

    probe.close().await;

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
async fn dsh_single_chat_close_isolation_idle_teardown_and_crash_reconnect() {
    let state = FakeDshState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_millis(90)).await;
    let provider = make_dsh_provider("dsh", "/tmp/dsh-idle", true, Vec::new());
    let provider_id = provider.id.clone();

    assert_pooled_driver_isolation_idle_and_reconnect(
        &runtime,
        workspace_id,
        provider,
        cwd,
        "after_reconnect",
        || DshServerProbe {
            state: Arc::clone(&state),
            server: pool
                .servers_for_provider(&provider_id)
                .into_iter()
                .next()
                .expect("pooled dsh server"),
        },
    )
    .await;
}

#[tokio::test]
async fn dsh_waterfall_approvals_questions_cancel_slash_cmd_and_auth_error() {
    let state = FakeDshState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_dsh_provider("dsh", "/tmp/dsh-interactive", true, Vec::new());

    let chat = create_test_chat(&runtime, workspace_id, provider, cwd, Some("Interactive")).await;
    let chat_id = chat.chat_id();

    // 1. Waterfall approval + user question + server-side waterfall cancellation.
    runtime
        .submit_prompt(
            &chat_id,
            "interactive_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit interactive");

    let perm_id = wait_for_permission(&chat).await;
    runtime
        .respond_permission(&chat_id, &perm_id, select_permission("allow-once"))
        .await
        .expect("respond approval");

    let q_id = wait_for_question(&chat).await;
    let answers = BTreeMap::from([("plan_choice".to_string(), json!("opt_0"))]);
    runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .expect("respond question");
    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert!(
        !state
            .waterfall_results
            .lock()
            .contains_key("wf-cancelled-1")
    );

    // 2. Registered /compact slash command executes via commands/execute and emits ContextCompacted.
    submit_and_wait(&runtime, &chat, "/compact", 2).await;

    assert!(
        state
            .executed_commands
            .lock()
            .iter()
            .any(|cmd| cmd == "/compact")
    );

    let (after_cmd, _) = chat.attach(None).await;

    assert!(after_cmd.items.iter().any(|item| matches!(
        item,
        TranscriptItem::Notice(notice)
            if notice.turn == 2
                && notice.notice_type == NoticeType::ContextCompacted
                && notice.message == "ok"
    )));
    assert!(!after_cmd.items.iter().any(|item| matches!(
        item,
        TranscriptItem::AssistantMessage(msg) if msg.turn == 2
    )));

    // 2a. Non-compact registered slash commands still emit their output as assistant text.
    submit_and_wait(&runtime, &chat, "/status", 3).await;
    assert!(chat.attach(None).await.0.items.iter().any(|item| matches!(
        item,
        TranscriptItem::AssistantMessage(msg) if msg.turn == 3 && msg.text == "ok"
    )));

    // 2b. DSH skills must route through session/prompt instead of commands/execute.
    submit_and_wait(&runtime, &chat, "/review-skill check diff", 4).await;

    assert!(
        !state
            .executed_commands
            .lock()
            .iter()
            .any(|cmd| cmd.starts_with("/review-skill"))
    );

    // 3. Interrupt turn and pause queued prompt.
    assert_slow_cancel_pauses_queue(
        &runtime,
        &chat,
        "slow_turn",
        "Running slow DSH",
        "queued_followup",
        5,
    )
    .await;

    assert!(!state.cancelled_sessions.lock().is_empty());

    // 4. Auth failure transitions to AuthRequired.
    runtime
        .submit_prompt(&chat_id, "auth_fail".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit auth fail");
    wait_until_phase(&chat, ChatPhase::AuthRequired).await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn dsh_config_mutations_not_found_resume_and_pool_key_isolation() {
    let state = FakeDshState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider_a = make_dsh_provider("dsh-a", "/tmp/dsh-home-a", false, Vec::new());

    let provider_b = make_dsh_provider(
        "dsh-b",
        "/tmp/dsh-home-b",
        true,
        vec![ProviderEnvVar {
            id: "env-dsh".to_string(),
            name: "DSH_PROFILE_TAG".to_string(),
            value: "alt".to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        }],
    );

    runtime
        .upsert_provider(&provider_a)
        .await
        .expect("seed dsh-a");
    runtime
        .upsert_provider(&provider_b)
        .await
        .expect("seed dsh-b");

    let chat_a = create_test_chat(
        &runtime,
        workspace_id.clone(),
        provider_a.clone(),
        cwd.clone(),
        Some("Restricted"),
    )
    .await;

    let chat_b =
        create_test_chat(&runtime, workspace_id, provider_b, cwd.clone(), Some("Alt")).await;

    assert_eq!(pool.pool_size(), 2);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);
    let chat_a_id = chat_a.chat_id();

    let mode_opt = chat_a
        .config_options()
        .into_iter()
        .find(|opt| opt.id == "mode")
        .expect("DSH mode config option");
    assert_eq!(mode_opt.current_value, "workspace-write");

    for (val, name, elevated) in [
        ("read-only", "Read Only", Some(false)),
        ("workspace-write", "Workspace Write", Some(false)),
        ("danger-full-access", "Full Access", Some(true)),
        ("auto", "Auto Review", Some(false)),
        ("plan", "Plan", None),
    ] {
        let choice = mode_opt
            .options
            .iter()
            .find(|c| c.value == val)
            .unwrap_or_else(|| panic!("missing mode choice {val}"));
        assert_eq!(choice.name, name);
        assert!(choice.description.is_some());

        if let Some(expected_elevated) = elevated {
            assert_eq!(choice.is_elevated_permission, expected_elevated);
        }
    }

    // Bypass mode is enabled by default even for legacy configs with allow_bypass_permissions = false.
    runtime
        .set_mode(&chat_a_id, "danger-full-access".to_string())
        .await
        .expect("danger-full-access should succeed by default");

    assert!(has_config_value(
        &chat_a.config_options(),
        "mode",
        "danger-full-access"
    ));

    let custom_err = runtime
        .set_mode(&chat_a_id, "custom".to_string())
        .await
        .expect_err("custom mode cannot be selected directly");
    assert_eq!(custom_err.code(), DomainErrorCode::InvalidRequest);

    // Switch to plan, then to read-only (must emit /plan, /plan off, /permission read-only).
    runtime
        .set_mode(&chat_a_id, "plan".to_string())
        .await
        .expect("enter plan");
    runtime
        .set_mode(&chat_a_id, "read-only".to_string())
        .await
        .expect("leave plan to read-only");
    let cmds = state.executed_commands.lock().clone();

    for expected_cmd in ["/plan", "/plan off", "/permission read-only"] {
        assert!(cmds.iter().any(|c| c == expected_cmd));
    }

    // Concurrent model + effort updates serialize cleanly, and a rejected update keeps committed state.
    let (m_res, e_res) = tokio::join!(
        runtime.set_config_option(
            &chat_a_id,
            "model".to_string(),
            "deepseek-official/deepseek-reasoner".to_string(),
        ),
        runtime.set_config_option(&chat_a_id, "thought_level".to_string(), "high".to_string()),
    );
    m_res.expect("set model");
    e_res.expect("set effort");
    *state.reject_next_model.lock() = Some("deepseek-chat".to_string());

    let reject_err = runtime
        .set_config_option(
            &chat_a_id,
            "model".to_string(),
            "deepseek-official/deepseek-chat".to_string(),
        )
        .await
        .expect_err("rejected model must error");
    assert_eq!(reject_err.code(), DomainErrorCode::InvalidRequest);

    let (snap, _) = chat_a.attach(None).await;

    assert!(has_config_value(
        &snap.slots.config_options,
        "model",
        "deepseek-official/deepseek-reasoner"
    ));
    assert!(has_config_value(
        &snap.slots.config_options,
        "thought_level",
        "high"
    ));

    // Resuming a non-existent session returns NotFound without harming the shared server.
    let shared_a = pool
        .servers_for_provider(&provider_a.id)
        .into_iter()
        .next()
        .expect("pooled dsh server A");
    let (probe, _rx) = DshClient::new(Arc::clone(&shared_a));
    probe.initialize().await.expect("probe init");

    let nf_err = probe
        .open_session(OpenSessionRequest::with_mode(
            OpenSessionMode::Resume(ExternalChatId::from("missing-session")),
            cwd,
            Vec::new(),
            Vec::new(),
        ))
        .await
        .expect_err("missing session should return not found");
    assert_eq!(nf_err.code(), DomainErrorCode::NotFound);
    assert!(shared_a.is_running());

    probe.close().await;
    assert_ne!(chat_a.chat_id(), chat_b.chat_id());
    runtime.shutdown().await;
    assert_eq!(pool.pool_size(), 0);
}

#[tokio::test]
async fn dsh_forwards_mcp_servers_to_pool_and_isolates_by_fingerprint() {
    let state = FakeDshState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_dsh_provider("dsh", "/tmp/dsh-mcp", true, Vec::new());

    let user_stdio = McpServerConfig {
        id: McpServerId::from("mcp-stdio"),
        name: "docs_stdio".to_string(),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        transport: McpTransportConfig::Stdio {
            command: "node".to_string(),
            args: vec!["server.js".to_string()],
            env: vec![McpKeyValueEntry {
                name: "DOCS_KEY".to_string(),
                value: "secret-docs-token".to_string(),
            }],
            share_via_http: false,
        },
        updated_at_ms: 1,
    };

    let mut req_a = create_chat_req(
        workspace_id.clone(),
        provider.clone(),
        cwd.clone(),
        Some("MCP A"),
    );
    req_a.mcp_servers = vec![user_stdio.clone()];
    let chat_a = runtime.create_chat(req_a).await.expect("create A");

    let mut req_b = create_chat_req(
        workspace_id.clone(),
        provider.clone(),
        cwd.clone(),
        Some("MCP B"),
    );
    req_b.mcp_servers = vec![user_stdio.clone()];
    let chat_b = runtime.create_chat(req_b).await.expect("create B");

    assert_eq!(pool.pool_size(), 1);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    let first_cfg = state
        .captured_configs
        .lock()
        .first()
        .cloned()
        .expect("captured first DSH server config");

    assert!(!first_cfg.key.mcp_fingerprint.is_empty());
    assert_eq!(
        first_cfg.key.mcp_fingerprint,
        compute_dsh_mcp_fingerprint(&first_cfg.mcp_servers)
    );
    assert!(
        first_cfg
            .mcp_servers
            .iter()
            .any(|srv| srv.name == HTML_RENDER_MCP_SERVER_NAME)
    );
    assert!(
        first_cfg
            .mcp_servers
            .iter()
            .any(|srv| srv.name == "docs_stdio")
    );

    let patch = build_dsh_patch_spec(&first_cfg.mcp_servers);
    assert!(patch.yaml.contains(HTML_RENDER_MCP_SERVER_NAME));
    assert!(patch.yaml.contains("docs_stdio"));
    assert!(!patch.yaml.contains("secret-docs-token"));

    // Closing one sibling chat keeps the shared built-in MCP token valid for remaining chats.
    let (builtin_url, builtin_token) = first_cfg
        .mcp_servers
        .iter()
        .find_map(|srv| {
            if srv.name != HTML_RENDER_MCP_SERVER_NAME {
                return None;
            }
            let McpTransportConfig::Http { url, headers, .. } = &srv.transport else {
                return None;
            };

            let token = headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("authorization"))?
                .value
                .strip_prefix("Bearer ")?
                .to_string();

            Some((url.clone(), token))
        })
        .expect("built-in HTTP MCP config");

    runtime.close_chat(&chat_a.chat_id()).await;

    let ping = post_mcp_loopback_request(
        &builtin_url,
        &builtin_token,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping", "params": {} }),
    )
    .await
    .expect("shared built-in MCP grant remains authorized after closing sibling chat");
    assert!(ping.get("result").is_some());

    // Changing user MCP servers spawns a distinct pooled DSH server with a new fingerprint.
    let extra_http = McpServerConfig {
        id: McpServerId::from("mcp-http"),
        name: "metrics_http".to_string(),
        scope: McpServerScope::Workspace,
        workspace_id: Some(workspace_id.clone()),
        enabled: true,
        transport: McpTransportConfig::Http {
            url: "http://127.0.0.1:19999/mcp".to_string(),
            headers: Vec::new(),
            launch: None,
        },
        updated_at_ms: 2,
    };

    let mut req_c = create_chat_req(workspace_id, provider, cwd, Some("MCP C"));
    req_c.mcp_servers = vec![user_stdio, extra_http];
    let _chat_c = runtime.create_chat(req_c).await.expect("create C");

    assert_eq!(pool.pool_size(), 2);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);

    let configs = state.captured_configs.lock().clone();

    assert_eq!(configs.len(), 2);
    assert_ne!(
        configs[0].key.mcp_fingerprint,
        configs[1].key.mcp_fingerprint
    );
    assert!(
        configs[1]
            .mcp_servers
            .iter()
            .any(|srv| srv.name == "metrics_http")
    );
    assert!(chat_b.is_live());

    runtime.shutdown().await;
}

#[tokio::test]
async fn dsh_session_title_projection_updates_and_syncs_manual_rename() {
    let state = FakeDshState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_dsh_provider("dsh", "/tmp/dsh-title", true, Vec::new());

    let chat = create_test_chat(&runtime, workspace_id, provider.clone(), cwd, None).await;
    let chat_id = chat.chat_id();

    let external_sid = runtime
        .get_chat(&chat_id)
        .await
        .expect("get record")
        .expect("chat record")
        .external_chat_id
        .as_str()
        .to_string();

    assert_eq!(chat.attach(None).await.0.slots.title, "");

    // 1. Live projection update pushes DeepSeek Harness's generated title.
    let instance = state
        .instances
        .lock()
        .last()
        .cloned()
        .expect("fake DSH instance");

    let ctrl_id = instance
        .control_stream_id
        .lock()
        .clone()
        .expect("control stream id");

    instance.send_mux_item(
        &ctrl_id,
        json!({
            "type": "projection",
            "sessionId": external_sid,
            "seq": 11,
            "changes": [{
                "key": "sessionTitle",
                "val": { "title": "Refactor DSH Transport" }
            }]
        }),
    );

    wait_for_title(&chat, "Refactor DSH Transport").await;
    assert_eq!(
        chat.attach(None).await.0.slots.title,
        "Refactor DSH Transport"
    );

    let stored = runtime
        .get_chat(&chat_id)
        .await
        .expect("read record")
        .expect("stored");
    assert_eq!(stored.title, "Refactor DSH Transport");
    assert_eq!(stored.custom_title, None);

    // 2. Manual user rename forwards session/rename to DSH and locks via custom_title.
    runtime
        .rename_chat(&chat_id, Some("Pinned DSH Chat"))
        .await
        .expect("rename DSH chat");
    wait_until("rename request", DEFAULT_WAIT, || {
        !state.rename_requests.lock().is_empty()
    })
    .await;
    assert_eq!(
        state.rename_requests.lock().as_slice(),
        &[(external_sid.clone(), "Pinned DSH Chat".to_string())]
    );

    instance.send_mux_item(
        &ctrl_id,
        json!({
            "type": "projection",
            "sessionId": external_sid,
            "seq": 12,
            "changes": [{ "key": "title", "val": "Overwritten By Harness" }]
        }),
    );

    sleep(Duration::from_millis(80)).await;
    assert_eq!(chat.attach(None).await.0.slots.title, "Pinned DSH Chat");

    let locked_record = runtime
        .get_chat(&chat_id)
        .await
        .expect("read locked record")
        .expect("record");
    assert_eq!(locked_record.title, "Overwritten By Harness");
    assert_eq!(
        locked_record.custom_title.as_deref(),
        Some("Pinned DSH Chat")
    );
    assert_eq!(locked_record.effective_title(), "Pinned DSH Chat");

    // 3. Follow snapshot includes initial sessionTitle on resume for an unlocked chat.
    let chat2 = create_test_chat(
        &runtime,
        stored.workspace_id,
        provider.clone(),
        stored.cwd,
        None,
    )
    .await;
    let chat2_id = chat2.chat_id();

    let chat2_sid = runtime
        .get_chat(&chat2_id)
        .await
        .expect("read chat2")
        .expect("chat2 record")
        .external_chat_id
        .as_str()
        .to_string();

    runtime.hibernate_chat(&chat2_id).await;
    state
        .snapshot_titles
        .lock()
        .insert(chat2_sid, "Snapshot Restored Title".to_string());

    let resumed = runtime
        .resume_chat(resume_chat_req(chat2_id, provider))
        .await
        .expect("resume chat2");
    wait_for_title(&resumed, "Snapshot Restored Title").await;
    assert_eq!(
        resumed.attach(None).await.0.slots.title,
        "Snapshot Restored Title"
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn dsh_driver_lifecycle_conformance() {
    let state = FakeDshState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_dsh_provider("dsh", "", true, Vec::new());

    assert_driver_lifecycle_conformance(&runtime, workspace_id, provider, cwd, "dsh").await;

    runtime.shutdown().await;
}
