use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use nmd_base::id::{ChatId, HtmlRenderId};
use nmd_mcp::{
    BuiltinMcpGrant, BuiltinMcpServer, HTML_RENDER_MCP_SERVER_NAME, HTML_RENDER_TOOL_NAME,
    MCP_BRIDGE_TOKEN_ENV, post_mcp_loopback_request,
};
use nmd_storage::html_render_store::HtmlRenderStore;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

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
