mod fake_server;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_agent_backends::dsh::normalize::{
    build_dsh_patch_spec, build_dsh_web_cli_args, compute_dsh_mcp_fingerprint,
    parse_dsh_launch_url_line,
};
use nmd_agent_backends::dsh::{DshClient, DshProcessPool, DshSharedServer, parse_http_url};
use nmd_agent_backends::{HarnessTestOverrides, builtin_registry_with_overrides};
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{McpServerId, ProviderId, WorkspaceId};
use nmd_chat::agent_client::SharedAgentClient;
use nmd_chat::harness::HarnessRegistryInit;
use nmd_chat::mcp::{HTML_RENDER_MCP_SERVER_NAME, post_mcp_loopback_request};
use nmd_protocol::chat::{BackgroundTaskStatus, NoticeType, SlashCommandType, TranscriptItem};
use nmd_protocol::provider::ProviderType;
use nmd_storage::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::provider::{HarnessOptions, ProviderConfig, ProviderEnvVar};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

use self::fake_server::{FakeDshConnector, FakeDshState};
use crate::common::conformance::{
    ConfigRollbackSpec, InteractiveConformanceSpec, PooledBackend, PooledMultiplexSpec,
    TitleConformanceSpec, assert_config_mutations_and_rollback_conformance,
    assert_driver_lifecycle_conformance, assert_interactive_cancel_and_auth_conformance,
    assert_missing_resume_not_found, assert_pooled_driver_isolation_idle_and_reconnect,
    assert_pooled_multiplex_and_isolation_conformance,
    assert_session_title_lock_and_rename_conformance, assert_two_provider_pool_isolation,
};
use crate::common::{
    BackendTestHarness, DEFAULT_WAIT, has_config_value, make_provider, snapshot, wait_until,
};

struct DshBackend {
    fake: Arc<FakeDshState>,
    pool: Arc<DshProcessPool>,
}

impl DshBackend {
    fn server(&self, provider_id: &ProviderId) -> Option<Arc<DshSharedServer>> {
        self.pool
            .servers_for_provider(provider_id)
            .into_iter()
            .next()
    }
}

impl PooledBackend for DshBackend {
    fn spawn_count(&self) -> usize {
        self.fake.spawn_count.load(Ordering::SeqCst)
    }

    fn pool_size(&self) -> usize {
        self.pool.pool_size()
    }

    fn active_subscriber_count(&self, provider_id: &ProviderId) -> usize {
        self.server(provider_id)
            .map_or(0, |srv| srv.active_subscriber_count())
    }

    fn is_server_running(&self, provider_id: &ProviderId) -> bool {
        self.server(provider_id).is_some_and(|srv| srv.is_running())
    }

    fn trigger_crash(&self) {
        self.fake.trigger_latest_ws_crash();
    }

    fn open_probe_client(&self, provider_id: &ProviderId) -> SharedAgentClient {
        DshClient::new(self.server(provider_id).expect("pooled dsh server")).0 as SharedAgentClient
    }
}

type DshHarness = BackendTestHarness<DshBackend>;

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
        HarnessOptions {
            command: "dsh".to_string(),
            config_dir: home_path.to_string(),
            allow_bypass_permissions,
            ..HarnessOptions::default_for(ProviderType::Dsh)
        },
        env,
    )
}

fn mcp_stdio_cfg(id: &str, name: &str, script: &str, env_kv: (&str, &str)) -> McpServerConfig {
    McpServerConfig {
        id: McpServerId::from(id),
        name: name.to_string(),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        transport: McpTransportConfig::Stdio {
            command: "node".to_string(),
            args: vec![script.to_string()],
            env: vec![McpKeyValueEntry {
                name: env_kv.0.to_string(),
                value: env_kv.1.to_string(),
            }],
            share_via_http: false,
        },
        updated_at_ms: 1,
    }
}

fn mcp_http_cfg(
    id: &str,
    name: &str,
    url: &str,
    workspace_id: Option<WorkspaceId>,
    auth_header: Option<&str>,
) -> McpServerConfig {
    let scope = if workspace_id.is_some() {
        McpServerScope::Workspace
    } else {
        McpServerScope::Global
    };

    let headers = auth_header
        .map(|val| {
            vec![McpKeyValueEntry {
                name: "Authorization".to_string(),
                value: val.to_string(),
            }]
        })
        .unwrap_or_default();

    McpServerConfig {
        id: McpServerId::from(id),
        name: name.to_string(),
        scope,
        workspace_id,
        enabled: true,
        transport: McpTransportConfig::Http {
            url: url.to_string(),
            headers,
            launch: None,
        },
        updated_at_ms: 1,
    }
}

async fn setup_dsh_harness(
    fake: Arc<FakeDshState>,
    idle_shutdown: Duration,
    home_path: &str,
) -> DshHarness {
    let connector = Arc::new(FakeDshConnector {
        state: Arc::clone(&fake),
    });
    let pool = DshProcessPool::with_options(connector, idle_shutdown, Duration::from_secs(10));

    let harnesses = builtin_registry_with_overrides(
        HarnessRegistryInit::default(),
        HarnessTestOverrides {
            dsh_pool: Some(Arc::clone(&pool)),
            ..HarnessTestOverrides::default()
        },
    );

    let provider = make_dsh_provider("dsh", home_path, true, Vec::new());

    BackendTestHarness::start_with_registry(
        "ws-dsh",
        "DSH Workspace",
        Some("dsh"),
        provider,
        harnesses,
        5,
        DshBackend { fake, pool },
    )
    .await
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
        mcp_http_cfg(
            "srv-1",
            "niumadev",
            "http://127.0.0.1:9000/mcp",
            None,
            Some("Bearer super-secret-value"),
        ),
        mcp_stdio_cfg(
            "srv-2",
            "local_tools",
            "tool.js",
            ("API_TOKEN", "raw-stdio-secret"),
        ),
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
    let harness = setup_dsh_harness(
        FakeDshState::new(Duration::from_millis(35)),
        Duration::from_secs(30),
        "/tmp/dsh-home",
    )
    .await;

    assert_pooled_multiplex_and_isolation_conformance(
        &harness,
        PooledMultiplexSpec {
            titles: ["DSH A", "DSH B", "DSH C"],
            expected_model: "deepseek-official/deepseek-reasoner",
            expected_thought_level: "medium",
            expected_assistant_a: "Session A complete.",
            expected_thought_a: "Checking workspace files",
            shell_tool_name: "bash",
            shell_output_needle: None,
            diff_tool_name: "edit",
            expected_diff_count: 1,
            expected_usage: (12_500, 128_000),
            leaked_needle_for_b: "Session A",
        },
        |snap_a| {
            assert_eq!(harness.state.fake.auth_exchanges.load(Ordering::SeqCst), 1);
            assert_eq!(harness.state.fake.ws_connections.load(Ordering::SeqCst), 1);
            assert!(snap_a.slots.commands.iter().any(|cmd| {
                cmd.name == "compact" && cmd.command_type == SlashCommandType::Command
            }));
            assert!(snap_a.slots.commands.iter().any(|cmd| {
                cmd.name == "review-skill" && cmd.command_type == SlashCommandType::Skill
            }));
        },
        |final_a| {
            assert!(harness.state.fake.pong_count.load(Ordering::SeqCst) >= 1);
            assert!(final_a.items.iter().any(|item| matches!(
                item,
                TranscriptItem::ToolCall(tc)
                    if tc.name == "edit"
                        && tc.diffs.as_ref().is_some_and(|diffs| {
                            diffs[0].path == "src/lib.rs"
                                && diffs[0].precomputed.as_ref().is_some_and(|pre| {
                                    pre.hunks
                                        .iter()
                                        .flat_map(|h| h.lines.iter())
                                        .any(|line| line == "+fn updated() {}")
                                })
                        })
            )));
            assert!(
                final_a
                    .slots
                    .background_tasks
                    .as_ref()
                    .is_some_and(|tasks| tasks
                        .iter()
                        .any(|t| t.status == BackgroundTaskStatus::Running))
            );
        },
        |listed| {
            assert!(
                listed
                    .iter()
                    .all(|c| c.external_chat_id.as_str() != "dsh-subagent-hidden")
            );
        },
    )
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn dsh_single_chat_close_isolation_idle_teardown_and_crash_reconnect() {
    let harness = setup_dsh_harness(
        FakeDshState::new(Duration::ZERO),
        Duration::from_millis(90),
        "/tmp/dsh-idle",
    )
    .await;

    assert_pooled_driver_isolation_idle_and_reconnect(&harness, "after_reconnect").await;
}

#[tokio::test]
async fn dsh_waterfall_approvals_questions_cancel_slash_cmd_and_auth_error() {
    let harness = setup_dsh_harness(
        FakeDshState::new(Duration::ZERO),
        Duration::from_secs(30),
        "/tmp/dsh-interactive",
    )
    .await;

    assert_interactive_cancel_and_auth_conformance(
        &harness,
        InteractiveConformanceSpec {
            chat_title: Some("Interactive"),
            prompt: "interactive_turn",
            permissions: &["allow-once"],
            check_permission: None,
            question_answer: ("plan_choice", json!("opt_0")),
            check_question: None,
            url_host: None,
            slow_prompt: "slow_turn",
            slow_needle: "Running slow DSH",
            queued_prompt: "queued_followup",
            cancel_expected_turns: 5,
            auth_prompt: "auth_fail",
            auth_expected_turns: None,
        },
        async |chat, _| {
            let fake = &harness.state.fake;
            assert!(!fake.waterfall_results.lock().contains_key("wf-cancelled-1"));

            // Registered /compact slash command executes via commands/execute and emits ContextCompacted.
            harness.submit_and_wait(chat, "/compact", 2).await;

            assert!(
                fake.executed_commands
                    .lock()
                    .iter()
                    .any(|cmd| cmd == "/compact")
            );

            let after_cmd = snapshot(chat).await;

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

            // Non-compact registered slash commands still emit their output as assistant text.
            harness.submit_and_wait(chat, "/status", 3).await;
            assert!(snapshot(chat).await.items.iter().any(|item| matches!(
                item,
                TranscriptItem::AssistantMessage(msg) if msg.turn == 3 && msg.text == "ok"
            )));

            // DSH skills must route through session/prompt instead of commands/execute.
            harness
                .submit_and_wait(chat, "/review-skill check diff", 4)
                .await;

            assert!(
                !fake
                    .executed_commands
                    .lock()
                    .iter()
                    .any(|cmd| cmd.starts_with("/review-skill"))
            );
        },
        |_| {
            assert!(!harness.state.fake.cancelled_sessions.lock().is_empty());
        },
    )
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn dsh_config_mutations_not_found_resume_and_pool_key_isolation() {
    let harness = setup_dsh_harness(
        FakeDshState::new(Duration::ZERO),
        Duration::from_secs(30),
        "",
    )
    .await;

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

    let (chat_a, _chat_b) = assert_two_provider_pool_isolation(
        &harness,
        provider_a.clone(),
        provider_b,
        "Restricted",
        "Alt",
    )
    .await;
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
    harness.set_mode(&chat_a_id, "danger-full-access").await;

    assert!(has_config_value(
        &chat_a.config_options(),
        "mode",
        "danger-full-access"
    ));

    let custom_err = harness
        .runtime
        .set_mode(&chat_a_id, "custom".to_string())
        .await
        .expect_err("custom mode cannot be selected directly");
    assert_eq!(custom_err.code(), DomainErrorCode::InvalidRequest);

    // Switch to plan, then to read-only (must emit /plan, /plan off, /permission read-only).
    harness.set_mode(&chat_a_id, "plan").await;
    harness.set_mode(&chat_a_id, "read-only").await;
    let cmds = harness.state.fake.executed_commands.lock().clone();

    for expected_cmd in ["/plan", "/plan off", "/permission read-only"] {
        assert!(cmds.iter().any(|c| c == expected_cmd));
    }

    assert_config_mutations_and_rollback_conformance(
        &harness.runtime,
        &chat_a,
        ConfigRollbackSpec {
            concurrent_pair: Some([
                ("model", "deepseek-official/deepseek-reasoner"),
                ("thought_level", "high"),
            ]),
            sequential_rejected: Some((
                "model",
                "deepseek-official/deepseek-chat",
                Some(DomainErrorCode::InvalidRequest),
            )),
            expected_values: &[
                ("model", "deepseek-official/deepseek-reasoner"),
                ("thought_level", "high"),
            ],
            ..ConfigRollbackSpec::default()
        },
        || {
            *harness.state.fake.reject_next_model.lock() = Some("deepseek-chat".to_string());
        },
    )
    .await;

    // Resuming a non-existent session returns NotFound without harming the shared server.
    let probe = harness.state.open_probe_client(&provider_a.id);
    probe.initialize().await.expect("probe init");
    assert_missing_resume_not_found(&*probe, harness.cwd(), "missing-session").await;
    assert!(harness.state.is_server_running(&provider_a.id));
    probe.close().await;

    harness.shutdown().await;
    assert_eq!(harness.state.pool.pool_size(), 0);
}

#[tokio::test]
async fn dsh_forwards_mcp_servers_to_pool_and_isolates_by_fingerprint() {
    let harness = setup_dsh_harness(
        FakeDshState::new(Duration::ZERO),
        Duration::from_secs(30),
        "/tmp/dsh-mcp",
    )
    .await;

    let user_stdio = mcp_stdio_cfg(
        "mcp-stdio",
        "docs_stdio",
        "server.js",
        ("DOCS_KEY", "secret-docs-token"),
    );

    let chat_a = harness
        .create_chat_with_mcp(Some("MCP A"), vec![user_stdio.clone()])
        .await;
    let chat_b = harness
        .create_chat_with_mcp(Some("MCP B"), vec![user_stdio.clone()])
        .await;

    assert_eq!(harness.state.pool.pool_size(), 1);
    assert_eq!(harness.state.fake.spawn_count.load(Ordering::SeqCst), 1);

    let first_cfg = harness
        .state
        .fake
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

    harness.runtime.close_chat(&chat_a.chat_id()).await;

    let ping = post_mcp_loopback_request(
        &builtin_url,
        &builtin_token,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping", "params": {} }),
    )
    .await
    .expect("shared built-in MCP grant remains authorized after closing sibling chat");
    assert!(ping.get("result").is_some());

    // Changing user MCP servers spawns a distinct pooled DSH server with a new fingerprint.
    let extra_http = mcp_http_cfg(
        "mcp-http",
        "metrics_http",
        "http://127.0.0.1:19999/mcp",
        Some(harness.workspace_id.clone()),
        None,
    );

    let _chat_c = harness
        .create_chat_with_mcp(Some("MCP C"), vec![user_stdio, extra_http])
        .await;

    assert_eq!(harness.state.pool.pool_size(), 2);
    assert_eq!(harness.state.fake.spawn_count.load(Ordering::SeqCst), 2);

    let configs = harness.state.fake.captured_configs.lock().clone();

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

    harness.shutdown().await;
}

#[tokio::test]
async fn dsh_session_title_projection_updates_and_syncs_manual_rename() {
    let harness = setup_dsh_harness(
        FakeDshState::new(Duration::ZERO),
        Duration::from_secs(30),
        "/tmp/dsh-title",
    )
    .await;

    let send_projection = |sid: &str, seq: i64, changes: Value| {
        let instance = harness
            .state
            .fake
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
                "sessionId": sid,
                "seq": seq,
                "changes": changes,
            }),
        );
    };

    assert_session_title_lock_and_rename_conformance(
        &harness,
        TitleConformanceSpec {
            slash_skip_prompt: None,
            expected_initial_title: "Refactor DSH Transport",
            manual_title: "Pinned DSH Chat",
            expected_later_title: Some("Overwritten By Harness"),
            verify_unlock: false,
            expected_resumed_title: Some("Snapshot Restored Title"),
        },
        async |chat| {
            send_projection(
                chat.external_chat_id().as_str(),
                11,
                json!([{ "key": "sessionTitle", "val": { "title": "Refactor DSH Transport" } }]),
            );
        },
        async |external_sid| {
            wait_until("rename request", DEFAULT_WAIT, || {
                !harness.state.fake.rename_requests.lock().is_empty()
            })
            .await;
            assert_eq!(
                harness.state.fake.rename_requests.lock().as_slice(),
                &[(external_sid.to_string(), "Pinned DSH Chat".to_string())]
            );
        },
        async |chat| {
            send_projection(
                chat.external_chat_id().as_str(),
                12,
                json!([{ "key": "title", "val": "Overwritten By Harness" }]),
            );
        },
        |chat2_sid| {
            harness
                .state
                .fake
                .snapshot_titles
                .lock()
                .insert(chat2_sid.to_string(), "Snapshot Restored Title".to_string());
        },
    )
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn dsh_driver_lifecycle_conformance() {
    let harness = setup_dsh_harness(
        FakeDshState::new(Duration::ZERO),
        Duration::from_secs(30),
        "",
    )
    .await;
    assert_driver_lifecycle_conformance(&harness, "dsh").await;
    harness.shutdown().await;
}
