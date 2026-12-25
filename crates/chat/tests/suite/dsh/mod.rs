mod fake_server;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{ExternalChatId, McpServerId, ProviderId, WorkspaceId};
use nmd_chat::agent_client::{
    AgentClient, OpenSessionMode, OpenSessionRequest, PermissionDecision, QuestionDecision,
};
use nmd_chat::dsh::normalize::{
    build_dsh_patch_spec, build_dsh_web_cli_args, compute_dsh_mcp_fingerprint,
    parse_dsh_launch_url_line,
};
use nmd_chat::dsh::{DshClient, DshProcessPool, parse_http_url};
use nmd_chat::mcp::{HTML_RENDER_MCP_SERVER_NAME, post_mcp_loopback_request};
use nmd_chat::runtime::{
    ChatRuntime, CreateChatRequest, DefaultAgentClientFactory, ForkChatRequest, ResumeChatRequest,
};
use nmd_protocol::chat::{
    BackgroundTaskStatus, ChatPhase, NoticeType, QueuePauseReason, SlashCommandType,
    ToolCallStatus, TranscriptItem, TurnOutcome,
};
use nmd_storage::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::provider::{DshProviderOptions, ProviderConfig, ProviderEnvVar, ProviderOptions};
use serde_json::json;
use tempfile::TempDir;
use tokio::time::{Instant, sleep};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

use self::fake_server::{FakeDshConnector, FakeDshState};
use crate::common::conformance::assert_driver_lifecycle_conformance;
use crate::common::{
    start_runtime_env, wait_for_permission, wait_for_phase, wait_for_question, wait_for_turns,
};

fn make_dsh_provider(
    id: &str,
    home_path: &str,
    allow_bypass_permissions: bool,
    env: Vec<ProviderEnvVar>,
) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: "DeepSeek Harness".to_string(),
        icon: "dsh".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Dsh(DshProviderOptions {
            binary_path: "dsh".to_string(),
            home_path: home_path.to_string(),
            allow_bypass_permissions,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env,
        models: None,
        prompt_cache_ttl: None,
        sort_order: 3,
    }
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

    assert!(spec.yaml.contains("surfaceContext: false"));
    assert!(spec.yaml.contains("transport: streamable-http"));
    assert!(spec.yaml.contains("transport: stdio"));
    assert!(!spec.yaml.contains("super-secret-value"));
    assert!(!spec.yaml.contains("raw-stdio-secret"));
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
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("DSH A".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        }),
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("DSH B".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        }),
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("DSH C".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        }),
    );
    let chat_a = r1.expect("chat A");

    let chat_b = r2.expect("chat B");
    let chat_c = r3.expect("chat C");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(state.auth_exchanges.load(Ordering::SeqCst), 1);
    assert_eq!(state.ws_connections.load(Ordering::SeqCst), 1);
    assert_eq!(pool.pool_size(), 1);
    let (snap_a, _) = chat_a.attach(None);

    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| opt.id == "mode")
    );
    assert!(snap_a.slots.config_options.iter().any(|opt| {
        opt.id == "model" && opt.current_value == "deepseek-official/deepseek-reasoner"
    }));
    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "thought_level" && opt.current_value == "medium" })
    );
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

    // Auto-Pong replied to server Ping.
    assert!(state.pong_count.load(Ordering::SeqCst) >= 1);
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
    assert_eq!(assistant_a, "Session A complete.");

    let thought_a: String = final_a
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Thought(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thought_a, "Checking workspace files");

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

    let assistant_b: String = final_b
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();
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
async fn dsh_single_chat_close_isolation_idle_teardown_and_crash_reconnect() {
    let state = FakeDshState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_millis(90)).await;
    let provider = make_dsh_provider("dsh", "/tmp/dsh-idle", true, Vec::new());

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

    let shared_server = pool
        .servers_for_provider(&provider.id)
        .into_iter()
        .next()
        .expect("pooled dsh server");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(shared_server.active_subscriber_count(), 2);

    // Closing Chat A cancels its follow stream without terminating shared server or Chat B.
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
        .expect("submit B");

    wait_for_turns(&chat_b, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_b, ChatPhase::Ready, Duration::from_secs(5)).await;
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    // Closing last subscriber triggers idle teardown.
    runtime.close_chat(&chat_b.chat_id()).await;
    let deadline = Instant::now() + Duration::from_secs(2);

    while shared_server.is_running() && Instant::now() < deadline {
        sleep(Duration::from_millis(15)).await;
    }

    assert!(
        !shared_server.is_running(),
        "expected shared DSH server to tear down after idle timeout"
    );

    // Opening Chat C transparently spawns a fresh DSH web server.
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

    // Dropping the WebSocket broadcasts disconnect to Chat C and clears state for reconnect.
    state.trigger_latest_ws_crash();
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
        .expect("create D");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 3);

    runtime
        .submit_prompt(
            &chat_d.chat_id(),
            "after_reconnect".to_string(),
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
async fn dsh_waterfall_approvals_questions_cancel_slash_cmd_and_auth_error() {
    let state = FakeDshState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_dsh_provider("dsh", "/tmp/dsh-interactive", true, Vec::new());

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

    // 1. Waterfall approval + user question + server-side waterfall cancellation.
    runtime
        .submit_prompt(
            &chat_id,
            "interactive_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit interactive");

    let perm_id = wait_for_permission(&chat).await;

    runtime
        .respond_permission(
            &chat_id,
            &perm_id,
            PermissionDecision::Selected {
                option_id: "allow-once".to_string(),
            },
        )
        .expect("respond approval");

    let q_id = wait_for_question(&chat).await;
    let mut answers = BTreeMap::new();
    answers.insert("plan_choice".to_string(), json!("opt_0"));
    runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .expect("respond question");
    wait_for_turns(&chat, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(
        !state
            .waterfall_results
            .lock()
            .contains_key("wf-cancelled-1")
    );

    // 2. Registered /compact slash command executes via commands/execute and emits ContextCompacted.
    runtime
        .submit_prompt(&chat_id, "/compact".to_string(), Vec::new(), Vec::new())
        .expect("submit slash command");
    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(
        state
            .executed_commands
            .lock()
            .iter()
            .any(|cmd| cmd == "/compact")
    );

    let (after_cmd, _) = chat.attach(None);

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
    runtime
        .submit_prompt(&chat_id, "/status".to_string(), Vec::new(), Vec::new())
        .expect("submit non-compact slash command");
    wait_for_turns(&chat, 3, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;
    let (after_status, _) = chat.attach(None);
    assert!(after_status.items.iter().any(|item| matches!(
        item,
        TranscriptItem::AssistantMessage(msg) if msg.turn == 3 && msg.text == "ok"
    )));

    // 2b. DSH skills must route through session/prompt instead of commands/execute.
    runtime
        .submit_prompt(
            &chat_id,
            "/review-skill check diff".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit skill prompt");

    wait_for_turns(&chat, 4, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(
        !state
            .executed_commands
            .lock()
            .iter()
            .any(|cmd| cmd.starts_with("/review-skill"))
    );

    // 3. Interrupt turn and pause queued prompt.
    runtime
        .submit_prompt(&chat_id, "slow_turn".to_string(), Vec::new(), Vec::new())
        .expect("submit slow turn");
    let wait_deadline = Instant::now() + Duration::from_secs(3);

    while Instant::now() < wait_deadline {
        let (snap, _) = chat.attach(None);

        if snap.items.iter().any(|item| match item {
            TranscriptItem::AssistantMessage(msg) => msg.text.contains("Running slow DSH"),
            _ => false,
        }) {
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
    wait_for_turns(&chat, 5, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;
    assert!(!state.cancelled_sessions.lock().is_empty());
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

    // 4. Auth failure transitions to AuthRequired.
    runtime
        .submit_prompt(&chat_id, "auth_fail".to_string(), Vec::new(), Vec::new())
        .expect("submit auth fail");
    wait_for_phase(&chat, ChatPhase::AuthRequired, Duration::from_secs(5)).await;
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

    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider_a.clone(),
            cwd: cwd.clone(),
            title: Some("Restricted".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create A");

    let chat_b = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider_b,
            cwd: cwd.clone(),
            title: Some("Alt".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create B");

    assert_eq!(pool.pool_size(), 2);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);
    let chat_a_id = chat_a.chat_id();

    let mode_opt = chat_a
        .config_options()
        .into_iter()
        .find(|opt| opt.id == "mode")
        .expect("DSH mode config option");
    assert_eq!(mode_opt.current_value, "workspace-write");

    let by_value = |val: &str| {
        mode_opt
            .options
            .iter()
            .find(|choice| choice.value == val)
            .unwrap_or_else(|| panic!("missing mode choice {val}"))
    };
    assert_eq!(by_value("read-only").name, "Read Only");
    assert!(by_value("read-only").description.is_some());
    assert!(!by_value("read-only").is_elevated_permission);

    assert_eq!(by_value("workspace-write").name, "Workspace Write");
    assert!(by_value("workspace-write").description.is_some());
    assert!(!by_value("workspace-write").is_elevated_permission);

    assert_eq!(by_value("danger-full-access").name, "Full Access");
    assert!(by_value("danger-full-access").description.is_some());
    assert!(by_value("danger-full-access").is_elevated_permission);

    assert_eq!(by_value("auto").name, "Auto Review");
    assert!(by_value("auto").description.is_some());
    assert!(!by_value("auto").is_elevated_permission);

    assert_eq!(by_value("plan").name, "Plan");
    assert!(by_value("plan").description.is_some());

    // Bypass mode is enabled by default even for legacy configs with allow_bypass_permissions = false.
    runtime
        .set_mode(&chat_a_id, "danger-full-access".to_string())
        .await
        .expect("danger-full-access should succeed by default");

    assert!(
        chat_a
            .config_options()
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "danger-full-access")
    );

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
    assert!(cmds.iter().any(|c| c == "/plan"));
    assert!(cmds.iter().any(|c| c == "/plan off"));
    assert!(cmds.iter().any(|c| c == "/permission read-only"));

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

    let (snap, _) = chat_a.attach(None);
    assert!(snap.slots.config_options.iter().any(|opt| {
        opt.id == "model" && opt.current_value == "deepseek-official/deepseek-reasoner"
    }));
    assert!(
        snap.slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "thought_level" && opt.current_value == "high" })
    );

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

    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("MCP A".to_string()),
            mcp_servers: vec![user_stdio.clone()],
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
            title: Some("MCP B".to_string()),
            mcp_servers: vec![user_stdio.clone()],
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create B");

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

    let _chat_c = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("MCP C".to_string()),
            mcp_servers: vec![user_stdio, extra_http],
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create C");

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

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider.clone(),
            cwd,
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create untitled DSH chat");
    let chat_id = chat.chat_id();

    let record = runtime
        .get_chat(&chat_id)
        .await
        .expect("get record")
        .expect("chat record");
    let external_sid = record.external_chat_id.as_str().to_string();
    assert_eq!(chat.attach(None).0.slots.title, "");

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

    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline {
        if chat.attach(None).0.slots.title == "Refactor DSH Transport" {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(chat.attach(None).0.slots.title, "Refactor DSH Transport");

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
    let rename_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < rename_deadline {
        if !state.rename_requests.lock().is_empty() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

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
            "changes": [{
                "key": "title",
                "val": "Overwritten By Harness"
            }]
        }),
    );

    sleep(Duration::from_millis(80)).await;
    assert_eq!(chat.attach(None).0.slots.title, "Pinned DSH Chat");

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
    let chat2 = runtime
        .create_chat(CreateChatRequest {
            workspace_id: stored.workspace_id.clone(),
            provider: provider.clone(),
            cwd: stored.cwd.clone(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create second DSH chat");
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
        .resume_chat(ResumeChatRequest {
            chat_id: chat2_id.clone(),
            provider,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume chat2");

    let snap_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < snap_deadline {
        if resumed.attach(None).0.slots.title == "Snapshot Restored Title" {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        resumed.attach(None).0.slots.title,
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
