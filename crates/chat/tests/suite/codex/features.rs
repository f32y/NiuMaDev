use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{McpServerId, ProviderId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{
    AgentClient, BoxFuture, OpenSessionRequest, PromptStopReason, PromptSubmission,
};
use nmd_chat::codex::{
    CodexClient, CodexPoolKey, CodexProcessPool, CodexServerConfig, CodexServerConnector,
    ConnectedCodexServer,
};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::{
    ChatRuntime, ChatRuntimeConfig, CreateChatRequest, DefaultAgentClientFactory, ForkChatRequest,
    ResumeChatRequest, RewindChatRequest,
};
use nmd_chat::stdio_transport::StdioLineTransport;
use nmd_protocol::chat::{ChatPhase, RewindScope, SlashCommandType, TranscriptItem};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::provider::ProviderModelSettings;
use nmd_storage::records::WorkspaceConfig;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex, split};
use tokio::time::{Instant, sleep, timeout};

use super::fake_server::{FakeCodexConnector, FakeCodexState};
use super::{make_codex_provider, setup_codex_runtime};
use crate::common::{wait_for_phase, wait_for_turns};

#[tokio::test]
async fn codex_native_rewind_uses_thread_revert_and_falls_back_to_rollback() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_codex_provider("codex", "/tmp/codex-home", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider.clone(),
            cwd,
            title: Some("Codex Rewind".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create codex chat");
    let chat_id = chat.chat_id();
    let thread_id = chat.external_chat_id();

    let (snap0, _) = chat.attach(None);
    let caps = snap0
        .slots
        .rewind_capabilities
        .expect("Codex rewind capabilities exposed");
    assert!(caps.conversation);
    assert!(!caps.files);

    for (prompt, turns) in [("codex_turn_one", 1), ("codex_turn_two", 2)] {
        runtime
            .submit_prompt(&chat_id, prompt.to_string(), Vec::new(), Vec::new())
            .expect("submit codex prompt");
        wait_for_turns(&chat, turns, Duration::from_secs(5)).await;
        wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;
    }

    // Codex rejects file rewind cleanly.
    let files_err = runtime
        .rewind_chat(RewindChatRequest {
            chat_id: chat_id.clone(),
            provider: provider.clone(),
            target_turn: 2,
            scope: RewindScope::FilesOnly,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await;
    assert!(files_err.is_err());

    // Modern Codex server uses thread/revert with beforeTurnId.
    let outcome = runtime
        .rewind_chat(RewindChatRequest {
            chat_id: chat_id.clone(),
            provider: provider.clone(),
            target_turn: 2,
            scope: RewindScope::ConversationOnly,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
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
    assert!(chat.attach(None).0.items.iter().all(|item| item.turn() < 2));

    // Send a replacement Turn 2, then simulate an older Codex server lacking thread/revert.
    runtime
        .submit_prompt(
            &chat_id,
            "codex_turn_two_retry".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit retry turn 2");

    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;
    *state.reject_thread_revert.lock() = true;

    let fallback = runtime
        .rewind_chat(RewindChatRequest {
            chat_id: chat_id.clone(),
            provider,
            target_turn: 2,
            scope: RewindScope::ConversationOnly,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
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
    assert!(chat.attach(None).0.items.iter().all(|item| item.turn() < 2));
    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_unauthenticated_fails_fast_recovers_after_login_and_settles_error_notification() {
    struct AuthTestConnector {
        spawn_count: Arc<AtomicUsize>,
        signed_in: Arc<AtomicBool>,
        emit_error_without_completed: Arc<AtomicBool>,
    }

    impl CodexServerConnector for AuthTestConnector {
        fn connect(
            &self,
            config: &CodexServerConfig,
        ) -> BoxFuture<'_, Result<ConnectedCodexServer, ChatError>> {
            let spawn_count = Arc::clone(&self.spawn_count);
            let signed_in = Arc::clone(&self.signed_in);
            let emit_error = Arc::clone(&self.emit_error_without_completed);
            let transport_config = config.transport_config;

            Box::pin(async move {
                spawn_count.fetch_add(1, Ordering::SeqCst);
                let (client_stream, server_stream) = duplex(128 * 1024);
                let (client_read, client_write) = split(client_stream);
                let (server_read, mut server_write) = split(server_stream);

                tokio::spawn(async move {
                    let mut lines = BufReader::new(server_read).lines();

                    while let Ok(Some(line)) = lines.next_line().await {
                        let Ok(value) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };

                        let method = value.get("method").and_then(Value::as_str).unwrap_or("");
                        let id = value.get("id").cloned();
                        let mut outgoing = Vec::new();

                        match method {
                            "initialize" => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": { "userAgent": "codex/0.116.0" }
                                    }));
                                }
                            }
                            "account/read" => {
                                if let Some(req_id) = id {
                                    let account = if signed_in.load(Ordering::SeqCst) {
                                        json!({ "email": "dev@example.com" })
                                    } else {
                                        Value::Null
                                    };

                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "requiresOpenaiAuth": true,
                                            "account": account
                                        }
                                    }));
                                }
                            }
                            "model/list" => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "data": [
                                                {
                                                    "id": "gpt-5.4-codex",
                                                    "model": "gpt-5.4-codex",
                                                    "displayName": "GPT-5.4 Codex",
                                                    "isDefault": true,
                                                    "defaultReasoningEffort": "medium",
                                                    "supportedReasoningEfforts": [
                                                        { "reasoningEffort": "medium" }
                                                    ]
                                                }
                                            ]
                                        }
                                    }));
                                }
                            }
                            "thread/start" => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "thread": {
                                                "id": "thread-auth-1",
                                                "model": "gpt-5.4-codex"
                                            }
                                        }
                                    }));
                                }
                            }
                            "turn/start" => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "turn": {
                                                "id": "turn-auth-1",
                                                "status": "inProgress"
                                            }
                                        }
                                    }));
                                }

                                if emit_error.load(Ordering::SeqCst) {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "method": "error",
                                        "params": {
                                            "threadId": "thread-auth-1",
                                            "willRetry": false,
                                            "error": {
                                                "message": "401 Unauthorized: token expired"
                                            }
                                        }
                                    }));
                                }
                            }
                            _ => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "error": {
                                            "code": -32601,
                                            "message": "Method not found"
                                        }
                                    }));
                                }
                            }
                        }

                        for payload in outgoing {
                            let encoded = format!("{payload}\n");
                            if server_write.write_all(encoded.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });

                let (transport, incoming_rx) =
                    StdioLineTransport::start(client_read, client_write, transport_config);

                Ok(ConnectedCodexServer {
                    transport,
                    incoming_rx,
                    process: None,
                })
            })
        }
    }

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let signed_in = Arc::new(AtomicBool::new(false));
    let emit_error = Arc::new(AtomicBool::new(true));

    let connector = Arc::new(AuthTestConnector {
        spawn_count: Arc::clone(&spawn_count),
        signed_in: Arc::clone(&signed_in),
        emit_error_without_completed: Arc::clone(&emit_error),
    });
    let pool = CodexProcessPool::new(connector);

    let key = CodexPoolKey {
        provider_id: ProviderId::from("codex"),
        binary_path: String::new(),
        home_path: String::new(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    // 1. Unauthenticated initialize must fail fast with AuthRequired instead of hanging on turn/start.
    let server = pool.acquire(key.clone());
    let (client_1, _events_1) = CodexClient::new(Arc::clone(&server));
    let init_err = timeout(Duration::from_secs(3), client_1.initialize())
        .await
        .expect("unauthenticated initialize must not hang")
        .expect_err("unauthenticated initialize must return AuthRequired");
    assert_eq!(init_err.code(), DomainErrorCode::AuthRequired);
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
    client_1.close().await;

    // 2. After running `codex login`, the next initialize spawns a fresh server and succeeds.
    signed_in.store(true, Ordering::SeqCst);
    let (client_2, _events_2) = CodexClient::new(pool.acquire(key));
    timeout(Duration::from_secs(3), client_2.initialize())
        .await
        .expect("signed-in initialize must finish quickly")
        .expect("signed-in initialize must succeed");

    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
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
        "data": [
            {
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
            }
        ]
    }));

    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });
    let pool = CodexProcessPool::new(connector);

    let key = CodexPoolKey {
        provider_id: ProviderId::from("codex-skills"),
        binary_path: String::new(),
        home_path: String::new(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    let server = pool.acquire(key);
    let (client, _events) = CodexClient::new(server);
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

    let key = CodexPoolKey {
        provider_id: ProviderId::from("codex-mcp"),
        binary_path: String::new(),
        home_path: String::new(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    let server = pool.acquire(key);
    let (client, _events) = CodexClient::new(server);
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
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path().to_string_lossy().to_string();
    let extra_a = dir.path().join("shared-a").to_string_lossy().to_string();
    let extra_b = dir.path().join("shared-b").to_string_lossy().to_string();

    let state = FakeCodexState::new(Duration::ZERO);
    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });
    let pool = Arc::new(CodexProcessPool::new(connector));
    let factory = Arc::new(DefaultAgentClientFactory::with_codex_pool(Arc::clone(
        &pool,
    )));
    let db = Database::open(dir.path().join("runtime.db")).expect("open sqlite");

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-codex-dirs"),
        name: "Codex Dirs".to_string(),
        root_path: root.clone(),
        additional_dirs: vec![
            extra_a.clone(),
            "  ".to_string(),
            root.clone(),
            extra_b.clone(),
            extra_a.clone(),
        ],
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    db.write(move |db| {
        db.upsert_provider(&make_codex_provider("codex", "", true, Vec::new()), 1)?;
        db.upsert_workspace(&ws_seed, None)
    })
    .await
    .expect("seed codex dirs");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("open blobs"));
    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("open html renders"));
    let mut config = ChatRuntimeConfig::new(db, blobs, html_renders);
    config.coalesce_ms = 5;
    config.client_factory = Some(factory);

    let runtime = ChatRuntime::start(config).await.expect("start runtime");
    let provider = make_codex_provider("codex-dirs", "", true, Vec::new());
    runtime
        .upsert_provider(&provider)
        .await
        .expect("seed provider");
    let expected_roots = json!([root, extra_a, extra_b]);

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id: WorkspaceId::from("ws-codex-dirs"),
            provider: provider.clone(),
            cwd: root.clone(),
            title: Some("Codex Additional Dirs".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_session: None,
        })
        .await
        .expect("create codex chat");

    assert_eq!(
        state.thread_start_params.lock()[0]["runtimeWorkspaceRoots"],
        expected_roots
    );
    chat.submit_prompt("hello".to_string(), Vec::new(), Vec::new())
        .expect("submit codex prompt");

    timeout(Duration::from_secs(5), async {
        loop {
            let (snap, _) = chat.attach(None);

            if snap.slots.phase == ChatPhase::Ready
                && snap
                    .items
                    .iter()
                    .any(|item| matches!(item, TranscriptItem::AssistantMessage(_)))
            {
                break;
            }

            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("codex turn ready");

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

    let _forked = runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat.chat_id(),
            provider: provider.clone(),
            max_seq_inclusive: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
        })
        .await
        .expect("fork codex chat");

    assert_eq!(
        state.thread_fork_params.lock()[0]["runtimeWorkspaceRoots"],
        expected_roots
    );
    let chat_id = chat.chat_id();
    runtime.hibernate_chat(&chat_id).await;

    let _resumed = runtime
        .resume_chat(ResumeChatRequest {
            chat_id,
            provider,
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_context: None,
        })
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
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path().to_string_lossy().to_string();

    let state = FakeCodexState::new(Duration::ZERO);
    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });
    let pool = Arc::new(CodexProcessPool::new(connector));
    let factory = Arc::new(DefaultAgentClientFactory::with_codex_pool(Arc::clone(
        &pool,
    )));
    let db = Database::open(dir.path().join("runtime.db")).expect("open sqlite");

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-sticky"),
        name: "Sticky".to_string(),
        root_path: root.clone(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    db.write(move |db| {
        db.upsert_provider(&make_codex_provider("codex", "", true, Vec::new()), 1)?;
        db.upsert_workspace(&ws_seed, None)
    })
    .await
    .expect("seed sticky test");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("open blobs"));
    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("open html renders"));
    let mut config = ChatRuntimeConfig::new(db, blobs, html_renders);
    config.coalesce_ms = 5;
    config.client_factory = Some(factory);
    let runtime = ChatRuntime::start(config).await.expect("start runtime");
    let mut provider = make_codex_provider("codex-sticky", "", true, Vec::new());
    runtime
        .save_provider(&provider)
        .await
        .expect("save initial provider");

    let read_thought = |chat: &Arc<ActiveChat>| -> String {
        chat.config_options()
            .into_iter()
            .find(|opt| opt.id == "thought_level")
            .expect("thought_level option")
            .current_value
    };

    // 1. Chat A: set xhigh on gpt-5.4-codex, switch to gpt-5.3-mini (high), switch back to gpt-5.4-codex.
    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: WorkspaceId::from("ws-sticky"),
            provider: provider.clone(),
            cwd: root.clone(),
            title: Some("Chat A".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat A");
    assert_eq!(read_thought(&chat_a), "medium");
    chat_a
        .set_config_option("thought_level".to_string(), "xhigh".to_string())
        .await
        .expect("set xhigh on chat A");

    assert_eq!(read_thought(&chat_a), "xhigh");
    chat_a
        .set_config_option("model".to_string(), "gpt-5.3-mini".to_string())
        .await
        .expect("switch chat A to mini");
    assert_eq!(read_thought(&chat_a), "low");
    chat_a
        .set_config_option("thought_level".to_string(), "high".to_string())
        .await
        .expect("set high on mini in chat A");
    assert_eq!(read_thought(&chat_a), "high");

    // Switching back to gpt-5.4-codex in chat A restores session sticky "xhigh".
    chat_a
        .set_config_option("model".to_string(), "gpt-5.4-codex".to_string())
        .await
        .expect("switch chat A back to codex");
    assert_eq!(read_thought(&chat_a), "xhigh");

    // 2. Chat B: fresh session seeds gpt-5.4-codex -> medium locally, while switching to
    // gpt-5.3-mini picks up cross-chat sticky "high" from Chat A.
    let chat_b = runtime
        .create_chat(CreateChatRequest {
            workspace_id: WorkspaceId::from("ws-sticky"),
            provider: provider.clone(),
            cwd: root,
            title: Some("Chat B".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat B");
    assert_eq!(read_thought(&chat_b), "medium");
    chat_b
        .set_config_option("model".to_string(), "gpt-5.3-mini".to_string())
        .await
        .expect("switch chat B to mini");

    assert_eq!(
        read_thought(&chat_b),
        "high",
        "cross-chat sticky memory must restore manual choice for gpt-5.3-mini"
    );

    // Switching back to gpt-5.4-codex in Chat B restores Chat B's locally seeded "medium".
    chat_b
        .set_config_option("model".to_string(), "gpt-5.4-codex".to_string())
        .await
        .expect("switch chat B back to codex");

    assert_eq!(
        read_thought(&chat_b),
        "medium",
        "chat-local seeded entry must take precedence over cross-chat sticky memory"
    );

    // 3. Updating provider default_thought_level invalidates both runtime and session sticky memory.
    provider.models = Some(ProviderModelSettings {
        default_thought_level: Some("low".to_string()),
        ..ProviderModelSettings::default()
    });
    runtime
        .save_provider(&provider)
        .await
        .expect("save updated provider default effort");
    chat_b
        .set_config_option("model".to_string(), "gpt-5.3-mini".to_string())
        .await
        .expect("switch chat B to mini after invalidation");

    assert_eq!(
        read_thought(&chat_b),
        "low",
        "provider default_thought_level change must clear stale sticky entry"
    );

    chat_b
        .set_config_option("model".to_string(), "gpt-5.4-codex".to_string())
        .await
        .expect("switch chat B to codex after invalidation");

    assert_eq!(
        read_thought(&chat_b),
        "low",
        "provider default_thought_level change must clear session-local sticky entry too"
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_generates_ephemeral_title_syncs_rename_and_handles_thread_name_updated() {
    let state = FakeCodexState::new(Duration::ZERO);
    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;
    let provider = make_codex_provider("codex", "/tmp/codex-title", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create untitled Codex chat");
    let chat_id = chat.chat_id();

    let primary_tid = runtime
        .get_chat(&chat_id)
        .await
        .expect("read record")
        .expect("record")
        .external_chat_id
        .as_str()
        .to_string();

    assert_eq!(chat.attach(None).0.slots.title, "");

    // 1. Slash prompt must not spawn an ephemeral title thread.
    runtime
        .submit_prompt(&chat_id, "/review".to_string(), Vec::new(), Vec::new())
        .expect("submit slash prompt");
    wait_for_turns(&chat, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;
    assert!(state.thread_name_sets.lock().is_empty());
    assert_eq!(chat.attach(None).0.slots.title, "");

    // 2. First plain prompt spawns ephemeral thread_title turn, sets thread name, and unsubscribes.
    runtime
        .submit_prompt(
            &chat_id,
            "Investigate why authentication crashes on cold startup".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit naming prompt");

    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;
    let title_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < title_deadline {
        if chat.attach(None).0.slots.title == "Investigate auth crash"
            && !state.unsubscribed_threads.lock().is_empty()
        {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    let (snap, _) = chat.attach(None);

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
        json!({
            "threadId": primary_tid,
            "threadName": "Remote Updated Title"
        }),
    );

    let remote_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < remote_deadline {
        if chat.attach(None).0.slots.title == "Remote Updated Title" {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(chat.attach(None).0.slots.title, "Remote Updated Title");

    // 4. Manual rename syncs thread/name/set and locks against subsequent thread/name/updated.
    runtime
        .rename_chat(&chat_id, Some("Pinned Codex Title"))
        .await
        .expect("manual Codex rename");
    let rename_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < rename_deadline {
        if state
            .thread_name_sets
            .lock()
            .iter()
            .any(|(tid, name)| tid == &primary_tid && name == "Pinned Codex Title")
        {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert!(
        state
            .thread_name_sets
            .lock()
            .iter()
            .any(|(tid, name)| tid == &primary_tid && name == "Pinned Codex Title")
    );

    state.send_latest_notification(
        "thread/name/updated",
        json!({
            "threadId": primary_tid,
            "threadName": "Late Harness Rename"
        }),
    );

    sleep(Duration::from_millis(80)).await;
    assert_eq!(chat.attach(None).0.slots.title, "Pinned Codex Title");

    // 5. Resuming a chat with thread.name in thread/resume response applies the restored name.
    let chat2 = runtime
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
        .expect("create second Codex chat");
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
        .resume_chat(ResumeChatRequest {
            chat_id: chat2_id,
            provider,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume chat2");

    let resume_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < resume_deadline {
        if resumed.attach(None).0.slots.title == "Resumed Thread Name" {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(resumed.attach(None).0.slots.title, "Resumed Thread Name");
    runtime.shutdown().await;
}
