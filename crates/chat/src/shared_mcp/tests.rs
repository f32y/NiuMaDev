use std::io::{self, BufRead, Write};
use std::net::TcpListener as StdTcpListener;
use std::time::Duration;
use std::{env, process, thread};

use nmd_base::id::{ChatId, McpServerId};
use nmd_storage::mcp::{
    McpKeyValueEntry, McpManagedLaunch, McpServerConfig, McpServerScope, McpSharedIdleShutdown,
    McpTransportConfig,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::sleep;
use url::Url;

use super::{SharedMcpService, SharedMcpStatusKind};
use crate::builtin_mcp::post_mcp_loopback_request;

const MOCK_STDIO_ENV: &str = "NMD_TEST_MOCK_STDIO_MCP";
const MOCK_HTTP_PORT_ENV: &str = "NMD_TEST_MOCK_HTTP_PORT";

#[test]
#[ignore = "helper entry point spawned by shared_mcp tests"]
fn mock_stdio_mcp_server() {
    if env::var_os(MOCK_STDIO_ENV).is_none() {
        return;
    }

    let stdin = io::stdin();

    let mut stdout = io::stdout();

    let pid = process::id();

    let mut init_count = 0_u32;

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };

        let trimmed = line.trim();

        if trimmed.is_empty() {
            continue;
        }

        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let Some(id) = msg.get("id").cloned() else {
            continue;
        };

        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");

        let reply = match method {
            "initialize" => {
                init_count += 1;

                if init_count > 1 {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32000,
                            "message": "Already initialized"
                        }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock-stdio", "version": "1.0.0" }
                        }
                    })
                }
            }
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [{
                        "name": "echo_pid",
                        "description": "Echoes input and process pid",
                        "inputSchema": { "type": "object" }
                    }]
                }
            }),
            "tools/call" => {
                let name = msg
                    .get("params")
                    .and_then(|p| p.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");

                if name == "fail_tool" {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32042,
                            "message": "custom tool failure",
                            "data": { "reason": "boom" }
                        }
                    })
                } else {
                    let arg = msg
                        .get("params")
                        .and_then(|p| p.get("arguments"))
                        .and_then(|a| a.get("msg"))
                        .and_then(Value::as_str)
                        .unwrap_or("");

                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format!("{arg}|pid={pid}|inits={init_count}")
                            }]
                        }
                    })
                }
            }
            other => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Unknown method: {other}") }
            }),
        };

        let encoded = serde_json::to_string(&reply).expect("encode jsonrpc reply");

        if writeln!(stdout, "{encoded}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
}

#[test]
#[ignore = "helper entry point spawned by shared_mcp tests"]
fn mock_hosted_http_server() {
    let Ok(port_str) = env::var(MOCK_HTTP_PORT_ENV) else {
        return;
    };

    let port: u16 = port_str.parse().expect("valid mock port");
    let listener = StdTcpListener::bind(("127.0.0.1", port)).expect("bind mock http port");

    // Hold the port open until terminated by ManagedProcess.
    for stream in listener.incoming() {
        let Ok(_conn) = stream else {
            break;
        };
    }

    thread::sleep(Duration::from_secs(30));
}

fn mock_stdio_server_config(id: &str) -> McpServerConfig {
    let exe = env::current_exe().expect("current test exe");

    McpServerConfig {
        id: McpServerId::from(id),
        name: format!("mock-{id}"),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        updated_at_ms: 1,
        transport: McpTransportConfig::Stdio {
            command: exe.to_string_lossy().into_owned(),
            args: vec![
                "--exact".to_string(),
                "shared_mcp::tests::mock_stdio_mcp_server".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            env: vec![McpKeyValueEntry {
                name: MOCK_STDIO_ENV.to_string(),
                value: "1".to_string(),
            }],
            share_via_http: true,
        },
    }
}

#[tokio::test]
async fn shared_stdio_mcp_multiplexes_sessions_on_single_port_and_preserves_errors() {
    let (service, runner) = SharedMcpService::channel(McpSharedIdleShutdown::Never);
    let actor_task = tokio::spawn(runner.run());

    let cfg_a = mock_stdio_server_config("stdio-a");
    let cfg_b = mock_stdio_server_config("stdio-b");

    // Concurrent calls for the same server coalesce onto one process and one HTTP URL.
    let (res1, res2) = tokio::join!(
        service.ensure_for_chat(ChatId::from("chat-1"), cfg_a.clone(), None),
        service.ensure_for_chat(ChatId::from("chat-2"), cfg_a.clone(), None),
    );

    let resolved1 = res1.expect("first chat resolved");
    let resolved2 = res2.expect("second chat resolved");

    let (url1, token1) = match &resolved1.transport {
        McpTransportConfig::Http { url, headers, .. } => {
            let token = headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("authorization"))
                .and_then(|h| h.value.strip_prefix("Bearer "))
                .expect("bearer header")
                .to_string();

            (url.clone(), token)
        }
        other => panic!("expected Http transport, got {other:?}"),
    };

    let url2 = match &resolved2.transport {
        McpTransportConfig::Http { url, .. } => url.clone(),
        other => panic!("expected Http transport, got {other:?}"),
    };

    assert_eq!(url1, url2);

    // Second shared Stdio MCP shares the exact same gateway port on a different path.
    let resolved_b = service
        .ensure_for_chat(ChatId::from("chat-1"), cfg_b, None)
        .await
        .expect("second stdio server resolved");

    let url_b = match &resolved_b.transport {
        McpTransportConfig::Http { url, .. } => url.clone(),
        other => panic!("expected Http transport, got {other:?}"),
    };

    let parsed_a = Url::parse(&url1).unwrap();
    let parsed_b = Url::parse(&url_b).unwrap();

    assert_eq!(parsed_a.port(), parsed_b.port());
    assert_ne!(parsed_a.path(), parsed_b.path());

    // Two separate HTTP clients both send `initialize` -> cached locally without failing upstream.
    for client_idx in 1..=2 {
        let init_resp = post_mcp_loopback_request(
            &url1,
            &token1,
            &json!({
                "jsonrpc": "2.0",
                "id": format!("init-{client_idx}"),
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26" }
            }),
        )
        .await
        .expect("initialize response");

        assert_eq!(
            init_resp["result"]["serverInfo"]["name"].as_str(),
            Some("mock-stdio")
        );
    }

    // Both tool calls hit the exact same upstream PID with `inits=1`.
    let call1 = post_mcp_loopback_request(
        &url1,
        &token1,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "echo_pid", "arguments": { "msg": "first" } }
        }),
    )
    .await
    .expect("first tool call");

    let call2 = post_mcp_loopback_request(
        &url1,
        &token1,
        &json!({
            "jsonrpc": "2.0",
            "id": "req-20",
            "method": "tools/call",
            "params": { "name": "echo_pid", "arguments": { "msg": "second" } }
        }),
    )
    .await
    .expect("second tool call");

    let text1 = call1["result"]["content"][0]["text"].as_str().unwrap();
    let text2 = call2["result"]["content"][0]["text"].as_str().unwrap();

    assert!(text1.starts_with("first|pid="));
    assert!(text1.ends_with("|inits=1"));
    assert!(text2.starts_with("second|pid="));
    assert!(text2.ends_with("|inits=1"));

    let pid1 = text1.split('|').nth(1).unwrap();
    let pid2 = text2.split('|').nth(1).unwrap();

    assert_eq!(pid1, pid2);

    // Custom JSON-RPC error code and data are preserved losslessly.
    let err_resp = post_mcp_loopback_request(
        &url1,
        &token1,
        &json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": { "name": "fail_tool", "arguments": {} }
        }),
    )
    .await
    .expect("error response");

    assert_eq!(err_resp["id"].as_i64(), Some(99));
    assert_eq!(err_resp["error"]["code"].as_i64(), Some(-32042));
    assert_eq!(err_resp["error"]["data"]["reason"].as_str(), Some("boom"));

    service.shutdown().await;
    actor_task.await.expect("actor joined");
}

#[tokio::test]
async fn hosted_http_reuses_existing_external_port_and_respects_idle_shutdown() {
    // 1. Pre-bind a local port simulating a user-started external HTTP MCP server.
    let external_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let external_port = external_listener.local_addr().unwrap().port();

    let (service, runner) = SharedMcpService::channel(McpSharedIdleShutdown::FiveMinutes);
    let runner = runner.with_idle_duration_override(Duration::from_millis(80));
    let actor_task = tokio::spawn(runner.run());

    let external_cfg = McpServerConfig {
        id: McpServerId::from("ext-ida"),
        name: "ida".to_string(),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        updated_at_ms: 1,
        transport: McpTransportConfig::Http {
            url: format!("http://127.0.0.1:{external_port}/mcp"),
            headers: Vec::new(),
            launch: Some(McpManagedLaunch {
                // Nonexistent command ensures reusing the external port skips spawning.
                command: "definitely-nonexistent-mcp-binary-12345".to_string(),
                args: Vec::new(),
                env: Vec::new(),
            }),
        },
    };

    let resolved = service
        .ensure_for_chat(ChatId::from("c1"), external_cfg, None)
        .await
        .expect("reused external port");

    assert!(matches!(
        resolved.transport,
        McpTransportConfig::Http { ref url, launch: None, .. }
            if url == &format!("http://127.0.0.1:{external_port}/mcp")
    ));

    let statuses = service.statuses();

    let ext_status = statuses
        .iter()
        .find(|s| s.server_id.as_str() == "ext-ida")
        .expect("status present");

    assert_eq!(ext_status.state, SharedMcpStatusKind::ExternalRunning);
    assert_eq!(ext_status.active_sessions, 1);

    // 2. Managed launch on a free port with idle shutdown after all chats release.
    let free_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind free");
    let managed_port = free_listener.local_addr().unwrap().port();

    drop(free_listener);

    let exe = env::current_exe().expect("current test exe");

    let managed_cfg = McpServerConfig {
        id: McpServerId::from("hosted-http"),
        name: "hosted".to_string(),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        updated_at_ms: 1,
        transport: McpTransportConfig::Http {
            url: format!("http://127.0.0.1:{managed_port}/mcp"),
            headers: Vec::new(),
            launch: Some(McpManagedLaunch {
                command: exe.to_string_lossy().into_owned(),
                args: vec![
                    "--exact".to_string(),
                    "shared_mcp::tests::mock_hosted_http_server".to_string(),
                    "--ignored".to_string(),
                    "--nocapture".to_string(),
                ],
                env: vec![McpKeyValueEntry {
                    name: MOCK_HTTP_PORT_ENV.to_string(),
                    value: managed_port.to_string(),
                }],
            }),
        },
    };

    service
        .ensure_for_chat(ChatId::from("c1"), managed_cfg.clone(), None)
        .await
        .expect("started managed http");

    service
        .ensure_for_chat(ChatId::from("c2"), managed_cfg, None)
        .await
        .expect("reused managed http");

    let running = service
        .statuses()
        .iter()
        .find(|s| s.server_id.as_str() == "hosted-http")
        .cloned()
        .expect("hosted status");

    assert_eq!(running.state, SharedMcpStatusKind::Running);
    assert_eq!(running.active_sessions, 2);

    // Release c1: still 1 active session -> remains running.
    service.release_chat(&ChatId::from("c1"));

    sleep(Duration::from_millis(120)).await;

    let still_running = service
        .statuses()
        .iter()
        .find(|s| s.server_id.as_str() == "hosted-http")
        .cloned()
        .expect("still running");

    assert_eq!(still_running.state, SharedMcpStatusKind::Running);
    assert_eq!(still_running.active_sessions, 1);

    // Release c2: 0 active sessions -> stops after idle override (80ms).
    service.release_chat(&ChatId::from("c2"));

    sleep(Duration::from_millis(250)).await;

    let stopped = service
        .statuses()
        .iter()
        .find(|s| s.server_id.as_str() == "hosted-http")
        .cloned();

    assert!(stopped.is_none(), "idle managed server should be stopped");

    drop(external_listener);

    service.shutdown().await;
    actor_task.await.expect("actor joined");
}

#[tokio::test]
async fn idle_shutdown_immediate_and_never_policies_behave_as_configured() {
    let (service, runner) = SharedMcpService::channel(McpSharedIdleShutdown::Immediate);
    let actor_task = tokio::spawn(runner.run());

    let cfg = mock_stdio_server_config("stdio-immediate");

    service
        .ensure_for_chat(ChatId::from("chat-imm"), cfg.clone(), None)
        .await
        .expect("start stdio for immediate policy");

    assert!(service.statuses().iter().any(|s| {
        s.server_id.as_str() == "stdio-immediate" && s.state == SharedMcpStatusKind::Running
    }));

    // Releasing the only chat under `Immediate` removes the running entry right away.
    service.release_chat(&ChatId::from("chat-imm"));

    sleep(Duration::from_millis(80)).await;

    assert!(
        service
            .statuses()
            .iter()
            .all(|s| s.server_id.as_str() != "stdio-immediate"),
        "immediate idle shutdown should stop server right after last session closes"
    );

    // Switching to `Never` keeps the shared server running after all sessions release.
    service.set_idle_shutdown(McpSharedIdleShutdown::Never);

    service
        .ensure_for_chat(ChatId::from("chat-never"), cfg, None)
        .await
        .expect("restart stdio under never policy");

    service.release_chat(&ChatId::from("chat-never"));

    sleep(Duration::from_millis(120)).await;

    let still_running = service
        .statuses()
        .iter()
        .find(|s| s.server_id.as_str() == "stdio-immediate")
        .cloned()
        .expect("never policy should keep server running");

    assert_eq!(still_running.state, SharedMcpStatusKind::Running);
    assert_eq!(still_running.active_sessions, 0);

    service.shutdown().await;
    actor_task.await.expect("actor joined");
}
