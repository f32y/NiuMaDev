mod fake_agent;
mod fork_and_queue;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{ChatId, HtmlRenderId, ProviderId, WorkspaceId};
use nmd_chat::agent_client::{PermissionDecision, QuestionDecision};
use nmd_chat::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use nmd_chat::mcp::{
    BuiltinMcpGrant, BuiltinMcpServer, HTML_RENDER_MCP_SERVER_NAME, HTML_RENDER_TOOL_NAME,
    MCP_BRIDGE_TOKEN_ENV, post_mcp_loopback_request,
};
use nmd_chat::runtime::{ChatRuntime, CreateChatRequest, ForkChatRequest, ResumeChatRequest};
use nmd_protocol::chat::{
    ChatPhase, ContextUsage, PermissionOptionType, QueuePauseReason, TranscriptItem, TurnOutcome,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::provider::{AntigravityProviderOptions, ProviderConfig, ProviderOptions};
use nmd_storage::records::WorkspaceConfig;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep, timeout};

use self::fake_agent::{FakeAgentState, InMemoryAcpFactory};
use crate::common::conformance::assert_driver_lifecycle_conformance;
use crate::common::{start_runtime_env, wait_for_turn_count, wait_until_phase};

struct TestHarness {
    _temp: TempDir,
    runtime: Arc<ChatRuntime>,
    html_renders: Arc<HtmlRenderStore>,
    workspace_id: WorkspaceId,
    workspace_dir: PathBuf,
    provider: ProviderConfig,
    agent_state: Arc<Mutex<FakeAgentState>>,
}

async fn setup_test_harness(coalesce_ms: u64) -> TestHarness {
    let (factory, agent_state) = InMemoryAcpFactory::new();

    let provider = ProviderConfig {
        id: ProviderId::from("antigravity"),
        name: "Antigravity".to_string(),
        icon: "antigravity".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Antigravity(AntigravityProviderOptions {
            binary_path: "agy".to_string(),
            ..AntigravityProviderOptions::default()
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    };

    let env = start_runtime_env(
        "ws-1",
        "Test Workspace",
        None,
        Some(&provider),
        factory,
        coalesce_ms,
    )
    .await;

    TestHarness {
        _temp: env.temp,
        runtime: env.runtime,
        html_renders: env.html_renders,
        workspace_id: env.workspace_id,
        workspace_dir: env.workspace_dir,
        provider,
        agent_state,
    }
}

#[tokio::test]
async fn end_to_end_acp_streaming_mcp_hibernate_resume_and_fork() {
    let harness = setup_test_harness(16).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("E2E Chat".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_session: None,
        })
        .await
        .expect("create chat");
    let chat_id = chat.chat_id();

    let (initial_snap, mut patches_rx) = harness
        .runtime
        .attach_chat(&chat_id, None)
        .await
        .expect("attach chat");
    assert_eq!(initial_snap.slots.phase, ChatPhase::Ready);
    assert_eq!(initial_snap.slots.supports_images, Some(true));
    assert_eq!(initial_snap.slots.config_options.len(), 1);
    assert_eq!(initial_snap.slots.config_options[0].id, "mode");

    // 1. Streaming + unknown sessionUpdate tolerance + plan + usage.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "stream_and_tools".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit stream prompt");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap1, _) = chat.attach(None);

    let assistant_text: String = snap1
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();

    assert!(assistant_text.contains("tok0 "));
    assert!(assistant_text.contains("tok24 "));
    assert_eq!(snap1.slots.plan.len(), 2);
    assert_eq!(
        snap1.slots.usage,
        Some(ContextUsage::new(1200, 200_000)),
        "PromptResponse.usage must not overwrite session usage_update window"
    );

    // Verify patches were published to live subscriber.
    let mut received_patches = 0usize;

    while patches_rx.try_recv().is_ok() {
        received_patches += 1;
    }

    assert!(received_patches > 0);

    // 2. Built-in MCP html_render roundtrip triggered by the ACP agent during a prompt turn.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "mcp_roundtrip".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit mcp roundtrip prompt");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap2, _) = chat.attach(None);

    let html_ref = snap2
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::ToolCall(tc) => tc.html_render.clone(),
            _ => None,
        })
        .expect("tool call should carry parsed HtmlRenderRef");
    assert_eq!(html_ref.title, "Sales Chart");
    assert_eq!(html_ref.height, 420);

    let stored_html = harness
        .html_renders
        .get(&html_ref.render_id)
        .expect("html render stored in HtmlRenderStore");
    assert!(stored_html.html.contains("<h1>Sales</h1>"));

    // 3. Mode and config option updates forward cleanly to ACP agent.
    harness
        .runtime
        .set_mode(&chat_id, "plan".to_string())
        .await
        .expect("set_mode");

    harness
        .runtime
        .set_config_option(&chat_id, "thinking".to_string(), "high".to_string())
        .await
        .expect("set_config_option");

    assert_eq!(
        harness.agent_state.lock().last_mode.as_deref(),
        Some("plan")
    );
    assert_eq!(
        harness.agent_state.lock().last_config,
        Some(("thinking".to_string(), "high".to_string()))
    );

    // 4. Hibernate -> verify process released & MCP token revoked -> Resume restores transcript.
    let old_endpoint = harness
        .agent_state
        .lock()
        .mcp_endpoints
        .get(chat.external_chat_id().as_str())
        .cloned()
        .expect("captured mcp endpoint");

    harness.runtime.hibernate_chat(&chat_id).await;

    assert_eq!(chat.phase(), ChatPhase::Idle);
    assert!(!chat.is_live());
    assert!(
        harness.runtime.get_active_chat(&chat_id).is_none(),
        "hibernate_chat must evict ActiveChat from memory"
    );
    assert!(
        harness
            .runtime
            .get_chat(&chat_id)
            .await
            .expect("load hibernated record")
            .expect("record exists")
            .hibernated,
        "hibernate_chat must persist hibernated flag in SQLite"
    );

    let revoked_call = post_mcp_loopback_request(
        &old_endpoint.0,
        &old_endpoint.1,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
    )
    .await;

    assert!(
        revoked_call.is_err(),
        "revoked chat token must fail with 401"
    );

    let resumed = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_context: None,
        })
        .await
        .expect("resume chat");

    assert!(resumed.is_live());
    assert_eq!(resumed.phase(), ChatPhase::Ready);
    assert_eq!(resumed.attach(None).0.items.len(), snap2.items.len());
    assert!(
        !harness
            .runtime
            .get_chat(&chat_id)
            .await
            .expect("load resumed record")
            .expect("record exists")
            .hibernated,
        "resume_chat must clear hibernated flag in SQLite"
    );

    // 5. Fork chat copies transcript prefix into a new persisted chat.
    let forked = harness
        .runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat_id.clone(),
            provider: harness.provider.clone(),
            max_seq_inclusive: Some(2),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
        })
        .await
        .expect("fork chat");
    assert_ne!(forked.chat_id(), chat_id);
    assert_eq!(forked.attach(None).0.items.len(), 3);

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn permission_and_form_elicitation_roundtrip() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");
    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_and_question".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit");

    // Wait for pending permission prompt.
    let perm_id = {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let (snap, _) = chat.attach(None);

            if let Some(perm) = snap.slots.pending_permissions.first() {
                assert_eq!(snap.slots.phase, ChatPhase::AwaitingPermission);
                assert_eq!(perm.options[0].option_type, PermissionOptionType::AllowOnce);
                break perm.permission_request_id.clone();
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for permission"
            );
            sleep(Duration::from_millis(10)).await;
        }
    };

    harness
        .runtime
        .respond_permission(
            &chat_id,
            &perm_id,
            PermissionDecision::Selected {
                option_id: "allow_once".to_string(),
            },
        )
        .expect("respond permission");

    // Wait for pending form question prompt.
    let question_id = {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let (snap, _) = chat.attach(None);

            if let Some(q) = snap
                .slots
                .pending_questions
                .as_ref()
                .and_then(|list| list.first())
            {
                assert_eq!(q.questions.len(), 1);
                assert_eq!(q.questions[0].id, "env");
                break q.question_request_id.clone();
            }

            assert!(Instant::now() < deadline, "timed out waiting for question");
            sleep(Duration::from_millis(10)).await;
        }
    };

    let mut answers = BTreeMap::new();
    answers.insert("env".to_string(), Value::String("prod".to_string()));

    harness
        .runtime
        .respond_question(
            &chat_id,
            &question_id,
            QuestionDecision::Accepted { answers },
        )
        .await
        .expect("respond question");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap, _) = chat.attach(None);
    let has_receipt = snap
        .items
        .iter()
        .any(|item| matches!(item, TranscriptItem::QuestionAnswer(_)));

    let assistant_reply: String = snap
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();

    assert!(has_receipt);
    assert_eq!(assistant_reply, "perm=allow_once;env=prod");
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn prompt_queue_auto_drain_cancel_pause_and_resume() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");
    let chat_id = chat.chat_id();

    // Start a slow turn, wait until fake agent starts streaming, then queue a follow-up.
    harness
        .runtime
        .submit_prompt(&chat_id, "slow_cancel".to_string(), Vec::new(), Vec::new())
        .expect("start slow turn");
    wait_until_phase(&chat, ChatPhase::Prompting).await;
    let stream_deadline = Instant::now() + Duration::from_secs(5);

    loop {
        let (snap, _) = chat.attach(None);
        let started = snap.items.iter().any(|item| {
            matches!(item, TranscriptItem::AssistantMessage(msg) if msg.text.contains("working..."))
        });

        if started {
            break;
        }

        assert!(
            Instant::now() < stream_deadline,
            "timed out waiting for slow_cancel stream"
        );
        sleep(Duration::from_millis(10)).await;
    }

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "queued_after_cancel".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("enqueue follow-up");

    let (snap_busy, _) = chat.attach(None);
    assert_eq!(
        snap_busy.slots.queued_prompts.as_ref().map(Vec::len),
        Some(1)
    );

    // Cancel the active turn -> queue pauses with QueuePauseReason::Cancelled.
    harness
        .runtime
        .cancel_turn(&chat_id)
        .await
        .expect("cancel turn");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap_paused, _) = chat.attach(None);
    assert_eq!(
        snap_paused.slots.queue_paused_reason,
        Some(QueuePauseReason::Cancelled)
    );
    assert_eq!(
        snap_paused.slots.queued_prompts.as_ref().map(Vec::len),
        Some(1)
    );

    let cancelled_status = snap_paused.items.iter().any(|item| {
        matches!(item, TranscriptItem::TurnStatus(status) if status.status == TurnOutcome::Cancelled)
    });
    assert!(cancelled_status);
    assert_eq!(
        snap_paused.slots.usage,
        Some(ContextUsage::new(42_000, 1_000_000)),
        "cancelling a turn must preserve session context usage instead of resetting to 100%"
    );

    // Resuming the queue runs the queued follow-up turn to completion.
    chat.resume_queue().expect("resume queue");
    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap_done, _) = chat.attach(None);
    assert_eq!(snap_done.slots.queue_paused_reason, None);
    assert_eq!(
        snap_done.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );

    let reply: String = snap_done
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(reply.contains("echo:queued_after_cancel"));

    // Auth errors must move the chat into AuthRequired.
    harness
        .runtime
        .submit_prompt(&chat_id, "auth_error".to_string(), Vec::new(), Vec::new())
        .expect("submit auth error");
    wait_for_turn_count(&chat, 3).await;
    wait_until_phase(&chat, ChatPhase::AuthRequired).await;
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn builtin_mcp_security_checks_and_stdio_bridge_binary() {
    let temp = TempDir::new().expect("temp dir");
    let workspace_dir = temp.path().join("ws");
    fs::create_dir_all(&workspace_dir).expect("create ws");
    let allowed_html = workspace_dir.join("chart.html");
    fs::write(&allowed_html, "<html><body>Allowed Chart</body></html>").expect("write allowed");
    let html_renders =
        Arc::new(HtmlRenderStore::open(temp.path().join("renders")).expect("open html renders"));
    let server = BuiltinMcpServer::start(Arc::clone(&html_renders))
        .await
        .expect("start builtin mcp");
    let chat_id = ChatId::from("chat-mcp-sec");

    let endpoint = server
        .issue_grant(BuiltinMcpGrant {
            chat_id: chat_id.clone(),
            workspace_roots: vec![workspace_dir.clone()],
            allow_file_read: true,
            bot_context: None,
        })
        .expect("issue grant");

    let ro_endpoint = server
        .issue_grant(BuiltinMcpGrant {
            chat_id: ChatId::from("chat-mcp-ro"),
            workspace_roots: vec![workspace_dir.clone()],
            allow_file_read: false,
            bot_context: None,
        })
        .expect("issue read-only grant");

    // 1. Missing Authorization -> 401.
    let status_no_auth = send_raw_http(
        endpoint.port,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            endpoint.port
        ),
    )
    .await;
    assert_eq!(status_no_auth, 401);

    // 2. Cross-origin Origin header -> 403.
    let status_origin = send_raw_http(
        endpoint.port,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            endpoint.port, endpoint.token
        ),
    )
    .await;
    assert_eq!(status_origin, 403);

    // 3. Non-loopback Host header -> 403.
    let status_host = send_raw_http(
        endpoint.port,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            endpoint.token
        ),
    )
    .await;
    assert_eq!(status_host, 403);

    // 4. Oversized Content-Length (> 1 MiB) -> 413.
    let status_too_large = send_raw_http(
        endpoint.port,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Length: 2000000\r\nConnection: close\r\n\r\n",
            endpoint.port, endpoint.token
        ),
    )
    .await;
    assert_eq!(status_too_large, 413);

    // 5. Read-only grant rejects local file read, non-html/relative paths rejected, workspace .html allowed.
    let ro_reply = post_mcp_loopback_request(
        &ro_endpoint.url,
        &ro_endpoint.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": HTML_RENDER_TOOL_NAME,
                "arguments": {
                    "title": "Blocked ReadOnly",
                    "path": allowed_html.to_string_lossy()
                }
            }
        }),
    )
    .await
    .expect("read-only tool result");
    assert_eq!(ro_reply["result"]["isError"], Value::Bool(true));

    let relative_reply = post_mcp_loopback_request(
        &endpoint.url,
        &endpoint.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": HTML_RENDER_TOOL_NAME,
                "arguments": {
                    "title": "Relative",
                    "path": "chart.html"
                }
            }
        }),
    )
    .await
    .expect("relative path tool result");
    assert_eq!(relative_reply["result"]["isError"], Value::Bool(true));

    let inside_reply = post_mcp_loopback_request(
        &endpoint.url,
        &endpoint.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": HTML_RENDER_TOOL_NAME,
                "arguments": {
                    "title": "Inside Chart",
                    "path": allowed_html.to_string_lossy()
                }
            }
        }),
    )
    .await
    .expect("allowed file call");
    assert_eq!(inside_reply["result"]["isError"], Value::Bool(false));

    // 6. Real `nmd-mcp-bridge` binary test over stdio powered by `rmcp` ServerHandler.
    let bridge_bin = PathBuf::from(env!("CARGO_BIN_EXE_nmd-mcp-bridge"));
    let mut env = BTreeMap::new();
    env.insert(MCP_BRIDGE_TOKEN_ENV.to_string(), endpoint.token.clone());

    let (process, mut stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
        program: bridge_bin,
        args: vec!["--url".to_string(), endpoint.url.clone()],
        cwd: None,
        env,
        unset_env: Vec::new(),
        debug_log_path: None,
    })
    .expect("spawn nmd-mcp-bridge");
    let mut lines = BufReader::new(stdout).lines();

    let init_line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }
    })
    .to_string();

    stdin
        .write_all(format!("{init_line}\n").as_bytes())
        .await
        .expect("write initialize");
    stdin.flush().await.expect("flush initialize");

    let init_resp_str = timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("init timeout")
        .expect("read init")
        .expect("init eof");
    let init_resp: Value = serde_json::from_str(&init_resp_str).expect("parse init resp");
    assert_eq!(
        init_resp["result"]["serverInfo"]["name"],
        Value::String(HTML_RENDER_MCP_SERVER_NAME.to_string())
    );

    let initialized_notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    })
    .to_string();

    stdin
        .write_all(format!("{initialized_notif}\n").as_bytes())
        .await
        .expect("write initialized");

    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    })
    .to_string();

    stdin
        .write_all(format!("{list_req}\n").as_bytes())
        .await
        .expect("write tools/list");
    stdin.flush().await.expect("flush tools/list");

    let list_resp_str = timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("list timeout")
        .expect("read list")
        .expect("list eof");
    let list_resp: Value = serde_json::from_str(&list_resp_str).expect("parse list resp");
    assert_eq!(
        list_resp["result"]["tools"][0]["name"],
        Value::String(HTML_RENDER_TOOL_NAME.to_string())
    );

    let call_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": HTML_RENDER_TOOL_NAME,
            "arguments": {
                "title": "Bridge Visual",
                "html": "<html><body>Via Bridge</body></html>",
                "height": 300
            }
        }
    })
    .to_string();

    stdin
        .write_all(format!("{call_req}\n").as_bytes())
        .await
        .expect("write tools/call");
    stdin.flush().await.expect("flush tools/call");

    let call_resp_str = timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("call timeout")
        .expect("read call")
        .expect("call eof");
    let call_resp: Value = serde_json::from_str(&call_resp_str).expect("parse call resp");
    assert_eq!(call_resp["result"]["isError"], Value::Bool(false));

    let render_id = call_resp["result"]["structuredContent"]["htmlRender"]["renderId"]
        .as_str()
        .expect("renderId from bridge");
    let stored = html_renders
        .get(&HtmlRenderId::from(render_id))
        .expect("stored render from bridge");
    assert!(stored.html.contains("Via Bridge"));

    drop(stdin);
    process.terminate(DEFAULT_TERMINATE_GRACE).await;
    server.shutdown().await;
}

#[tokio::test]
async fn acp_client_side_full_access_auto_approves_and_survives_mode_roundtrip() {
    let harness = setup_test_harness(16).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("ACP Full Access".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");
    let chat_id = chat.chat_id();

    // First toggle into client-side full-access must not send unknown "full-access" to ACP.
    harness
        .runtime
        .set_mode(&chat_id, "full-access".to_string())
        .await
        .expect("enable full-access");

    assert_eq!(harness.agent_state.lock().last_mode.as_deref(), None);

    assert!(
        chat.config_options()
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "full-access")
    );

    // Switch to plan, then back to full-access: must leave plan via "default" without sending
    // "full-access" to ACP.
    harness
        .runtime
        .set_mode(&chat_id, "plan".to_string())
        .await
        .expect("switch to plan");

    assert_eq!(
        harness.agent_state.lock().last_mode.as_deref(),
        Some("plan")
    );

    harness
        .runtime
        .set_mode(&chat_id, "full-access".to_string())
        .await
        .expect("re-enable full-access after plan");

    assert_eq!(
        harness.agent_state.lock().last_mode.as_deref(),
        Some("default")
    );

    assert!(
        chat.config_options()
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "full-access")
    );

    // Permission prompt completes automatically with AllowAlways while full-access is active.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit permission_only");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap, _) = chat.attach(None);

    let reply: String = snap
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(reply.contains("perm=allow_always"), "got reply: {reply}");
    assert!(snap.slots.pending_permissions.is_empty());

    // Switching back to default restores interactive permission prompts.
    harness
        .runtime
        .set_mode(&chat_id, "default".to_string())
        .await
        .expect("return to default mode");

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit second permission_only");

    wait_until_phase(&chat, ChatPhase::AwaitingPermission).await;
    let (awaiting_snap, _) = chat.attach(None);

    let req_id = awaiting_snap
        .slots
        .pending_permissions
        .first()
        .expect("pending permission in default mode")
        .permission_request_id
        .clone();

    harness
        .runtime
        .respond_permission(
            &chat_id,
            &req_id,
            PermissionDecision::Selected {
                option_id: "allow_once".to_string(),
            },
        )
        .expect("approve permission");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn acp_forwards_workspace_additional_dirs_when_advertised_and_omits_otherwise() {
    let harness = setup_test_harness(10).await;
    let workspace_root = harness.workspace_dir.to_string_lossy().to_string();
    let extra_a = harness.workspace_dir.join("extra-a");
    let extra_b = harness.workspace_dir.join("extra-b");
    fs::create_dir_all(&extra_a).expect("create extra-a");
    fs::create_dir_all(&extra_b).expect("create extra-b");
    let extra_a_str = extra_a.to_string_lossy().to_string();
    let extra_b_str = extra_b.to_string_lossy().to_string();

    harness
        .runtime
        .upsert_workspace(
            &WorkspaceConfig {
                id: harness.workspace_id.clone(),
                name: "Test Workspace".to_string(),
                root_path: workspace_root.clone(),
                additional_dirs: vec![
                    extra_a_str.clone(),
                    "   ".to_string(),
                    workspace_root.clone(),
                    extra_a_str.clone(),
                    extra_b_str.clone(),
                ],
                trust_policy: None,
                default_provider_id: None,
                workspace_type: WorkspaceType::Standard,
                bot_id: None,
                temporary: false,
                pinned: false,
                created_at_ms: 1,
                updated_at_ms: 2,
            },
            None,
        )
        .await
        .expect("update workspace with additional_dirs");

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: workspace_root.clone(),
            title: Some("Additional Dirs ACP".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_session: None,
        })
        .await
        .expect("create acp chat");
    chat.submit_prompt("hello".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 1");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let _forked = harness
        .runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat.chat_id(),
            provider: harness.provider.clone(),
            max_seq_inclusive: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
        })
        .await
        .expect("fork acp chat");

    let chat_id = chat.chat_id();
    harness.runtime.hibernate_chat(&chat_id).await;

    let _resumed = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id,
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_context: None,
        })
        .await
        .expect("resume acp chat");

    let expected = vec![extra_a.clone(), extra_b.clone()];

    {
        let guard = harness.agent_state.lock();
        assert_eq!(guard.new_session_additional_dirs, vec![expected.clone()]);
        assert_eq!(guard.fork_session_additional_dirs, vec![expected.clone()]);
        assert_eq!(guard.resume_session_additional_dirs, vec![expected]);
    }

    // When the ACP agent does NOT advertise sessionCapabilities.additionalDirectories, omit them.
    harness.agent_state.lock().supports_additional_dirs = false;

    let _chat_without_cap = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: WorkspaceId::from("ws-1"),
            provider: harness.provider.clone(),
            cwd: workspace_root,
            title: Some("No Cap ACP".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat without additionalDirectories cap");

    assert_eq!(
        harness
            .agent_state
            .lock()
            .new_session_additional_dirs
            .last()
            .cloned(),
        Some(Vec::new())
    );

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn acp_session_info_update_updates_and_locks_title_across_manual_rename() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create untitled ACP chat");
    let chat_id = chat.chat_id();
    assert_eq!(chat.attach(None).0.slots.title, "");

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "title_update:Fix login timeout".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit turn 1");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap1, _) = chat.attach(None);
    assert_eq!(snap1.slots.title, "Fix login timeout");

    let stored1 = harness
        .runtime
        .get_chat(&chat_id)
        .await
        .expect("read chat")
        .expect("stored chat");
    assert_eq!(stored1.title, "Fix login timeout");
    assert_eq!(stored1.custom_title, None);
    assert_eq!(stored1.effective_title(), "Fix login timeout");

    // Manual user rename writes custom_title while preserving the harness title column.
    let renamed = harness
        .runtime
        .rename_chat(&chat_id, Some("Pinned Manual Title"))
        .await
        .expect("manual rename")
        .expect("updated record");
    assert_eq!(renamed.title, "Fix login timeout");
    assert_eq!(renamed.custom_title.as_deref(), Some("Pinned Manual Title"));
    assert_eq!(renamed.effective_title(), "Pinned Manual Title");
    assert_eq!(chat.attach(None).0.slots.title, "Pinned Manual Title");

    // Subsequent ACP session_info_update updates `title` without overwriting `custom_title`.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "title_update:Later Harness Title".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit turn 2");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    assert_eq!(chat.attach(None).0.slots.title, "Pinned Manual Title");

    let stored2 = harness
        .runtime
        .get_chat(&chat_id)
        .await
        .expect("read chat after turn 2")
        .expect("stored chat");
    assert_eq!(stored2.title, "Later Harness Title");
    assert_eq!(stored2.custom_title.as_deref(), Some("Pinned Manual Title"));
    assert_eq!(stored2.effective_title(), "Pinned Manual Title");

    // Clearing custom_title restores the latest harness title immediately.
    let unlocked = harness
        .runtime
        .rename_chat(&chat_id, None)
        .await
        .expect("clear custom title")
        .expect("unlocked record");
    assert_eq!(unlocked.title, "Later Harness Title");
    assert_eq!(unlocked.custom_title, None);
    assert_eq!(unlocked.effective_title(), "Later Harness Title");
    assert_eq!(chat.attach(None).0.slots.title, "Later Harness Title");
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn acp_driver_lifecycle_conformance() {
    let harness = setup_test_harness(0).await;

    assert_driver_lifecycle_conformance(
        &harness.runtime,
        harness.workspace_id,
        harness.provider,
        harness.workspace_dir.to_string_lossy().to_string(),
        "acp",
    )
    .await;

    harness.runtime.shutdown().await;
}

async fn send_raw_http(port: u16, request: &str) -> u16 {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect loopback");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write raw request");
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response).await;
    let text = String::from_utf8_lossy(&response);

    text.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0)
}
