use std::fs;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nmd_agent_core::agent_client::BoxFuture;
use nmd_base::id::{BotId, ChatId, HtmlRenderId};
use nmd_protocol::bot::BotSessionMode;
use nmd_storage::html_render_store::HtmlRenderStore;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use super::html_render::{execute_html_render, execute_html_render_with_extra_roots};
use super::{
    BotMcpContext, BuiltinMcpGrant, BuiltinMcpServer, BuiltinToolProvider, GrantStore,
    HTML_RENDER_TOOL_NAME, MAX_RENDERS_PER_SESSION,
};
use crate::bridge::{parse_mcp_bridge_url_arg, resolve_mcp_bridge_binary};
use crate::http_rpc::{is_loopback_http_url, post_mcp_loopback_request};

#[test]
fn parse_mcp_bridge_url_arg_handles_split_and_inline_forms() {
    assert_eq!(
        parse_mcp_bridge_url_arg(["--url", "http://127.0.0.1:4000/mcp"]),
        Some("http://127.0.0.1:4000/mcp".to_string())
    );
    assert_eq!(
        parse_mcp_bridge_url_arg(["--other", "--url=http://localhost:5100/mcp"]),
        Some("http://localhost:5100/mcp".to_string())
    );
    assert_eq!(parse_mcp_bridge_url_arg(["--url", "   "]), None);
    assert_eq!(parse_mcp_bridge_url_arg(["--flag"]), None);
}

#[test]
fn resolve_mcp_bridge_binary_prefers_override_then_sibling_then_app_fallback() {
    let dir = TempDir::new().expect("temp dir");

    let app_name = if cfg!(windows) {
        "NiuMaDev.exe"
    } else {
        "NiuMaDev"
    };

    let bridge_name = if cfg!(windows) {
        "nmd-mcp-bridge.exe"
    } else {
        "nmd-mcp-bridge"
    };

    let app_exe = dir.path().join(app_name);
    let override_exe = dir.path().join("custom-bridge.exe");
    fs::write(&app_exe, b"").expect("write fake app");
    fs::write(&override_exe, b"").expect("write fake override");

    // Without sibling or override, NiuMaDev executable serves the stdio bridge itself.
    let fallback = resolve_mcp_bridge_binary(Some(&app_exe), None, None);
    assert_eq!(fallback, Some(app_exe.to_string_lossy().into_owned()));

    // Non-NiuMaDev executables (such as cargo test runners) must not self-fallback.
    let test_exe = dir.path().join("nmd_app-deadbeef.exe");
    fs::write(&test_exe, b"").expect("write fake test runner");
    assert_eq!(resolve_mcp_bridge_binary(Some(&test_exe), None, None), None);

    // Once sibling nmd-mcp-bridge exists, it takes priority over the app binary fallback.
    let sibling_bridge = dir.path().join(bridge_name);
    fs::write(&sibling_bridge, b"").expect("write fake sibling bridge");
    assert_eq!(
        resolve_mcp_bridge_binary(Some(&app_exe), None, None),
        Some(sibling_bridge.to_string_lossy().into_owned())
    );

    // Explicit NMD_MCP_BRIDGE_BIN override wins over sibling binary.
    assert_eq!(
        resolve_mcp_bridge_binary(Some(&app_exe), Some(&override_exe.to_string_lossy()), None),
        Some(override_exe.to_string_lossy().into_owned())
    );

    assert!(is_loopback_http_url("http://127.0.0.1:4321/mcp"));
    assert!(!is_loopback_http_url("https://mcp.example.com/mcp"));
}

#[test]
fn html_render_injects_bootstrap_rejects_vh_and_inlines_workspace_png() {
    // Minimal valid 1x1 transparent PNG.
    const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";

    let dir = TempDir::new().expect("temp dir");
    let workspace = dir.path().join("ws");
    let renders_dir = dir.path().join("renders");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&workspace).expect("create ws");
    fs::create_dir_all(&outside).expect("create outside");

    let store = HtmlRenderStore::open(&renders_dir).expect("open store");
    let png_bytes = BASE64_STANDARD.decode(PNG_B64).expect("decode png");
    let img_path = workspace.join("chart.png");
    fs::write(&img_path, &png_bytes).expect("write png");
    let outside_img = outside.join("secret.png");
    fs::write(&outside_img, &png_bytes).expect("write outside png");
    let fake_img = workspace.join("fake.png");
    fs::write(&fake_img, b"not a real png").expect("write fake png");

    let grant = BuiltinMcpGrant {
        chat_id: ChatId::from("chat-sec-1"),
        workspace_roots: vec![workspace.clone()],
        allow_file_read: true,
        bot_context: None,
    };

    // 1. Viewport height units must be rejected.
    let mut vh_args = Map::new();
    vh_args.insert("title".to_string(), json!("Bad Height"));
    vh_args.insert(
        "html".to_string(),
        json!("<style>body { min-height: 100vh; }</style><p>hi</p>"),
    );
    let err = execute_html_render(&vh_args, &grant, &store).unwrap_err();
    assert!(err.contains("100vh"), "unexpected error: {err}");

    // 2. Valid workspace PNG is inlined as data URI; commented paths are ignored.
    let img_str = img_path.to_string_lossy().to_string();
    let outside_str = outside_img.to_string_lossy().to_string();
    let mut ok_args = Map::new();
    ok_args.insert("title".to_string(), json!("With Image"));

    ok_args.insert(
        "html".to_string(),
        json!(format!(
            "<!doctype html><html><head></head><body><!-- <img src=\"{outside_str}\"> --><img src=\"{img_str}\" alt=\"Chart\"></body></html>"
        )),
    );

    let rendered = execute_html_render(&ok_args, &grant, &store).expect("render with image");
    let stored = store.get(&rendered.render_id).expect("stored html");
    assert!(stored.html.contains(r#"<style id="nmd-theme">"#));
    assert!(stored.html.contains("data:image/png;base64,"));
    assert!(!stored.html.contains(&img_str));

    // 3. Outside-workspace image in active markup must be rejected when not in extra roots.
    let mut outside_args = Map::new();
    outside_args.insert("title".to_string(), json!("Outside Image"));

    outside_args.insert(
        "html".to_string(),
        json!(format!(
            "<html><body><img src=\"{outside_str}\"></body></html>"
        )),
    );

    assert!(execute_html_render_with_extra_roots(&outside_args, &grant, &store, &[]).is_err());

    // 4. Non-image bytes masquerading as .png must be rejected.
    let mut fake_args = Map::new();
    fake_args.insert("title".to_string(), json!("Fake Image"));

    fake_args.insert(
        "html".to_string(),
        json!(format!(
            "<html><body><img src=\"{}\"></body></html>",
            fake_img.to_string_lossy()
        )),
    );

    assert!(execute_html_render(&fake_args, &grant, &store).is_err());

    // 5. HTML file lacking <!doctype html> / <html> prefix must be rejected.
    let bad_file = workspace.join("fragment.html");
    fs::write(&bad_file, "<div>fragment only</div>").expect("write fragment");
    let mut file_args = Map::new();
    file_args.insert("title".to_string(), json!("Fragment File"));
    file_args.insert(
        "path".to_string(),
        json!(bad_file.to_string_lossy().to_string()),
    );
    assert!(execute_html_render(&file_args, &grant, &store).is_err());

    // 6. Session quota resets on revoke_chat.
    let mut store_grants = GrantStore::new();
    let chat_id = ChatId::from("chat-quota");

    for i in 0..MAX_RENDERS_PER_SESSION {
        assert!(!store_grants.is_render_quota_reached(&chat_id));
        store_grants.record_render(&chat_id, HtmlRenderId::from(format!("{i:064x}")));
    }

    assert!(store_grants.is_render_quota_reached(&chat_id));
    store_grants.revoke_chat(&chat_id);
    assert!(!store_grants.is_render_quota_reached(&chat_id));
}

struct MockBotToolProvider;

impl MockBotToolProvider {
    fn make_tool(name: &'static str) -> Tool {
        let mut schema = JsonObject::new();
        schema.insert("type".to_string(), json!("object"));
        Tool::new(name, "Test bot tool", Arc::new(schema))
    }
}

impl BuiltinToolProvider for MockBotToolProvider {
    fn list_tools(&self, grant: &BuiltinMcpGrant) -> Vec<Tool> {
        let Some(ctx) = grant.bot_context.as_ref() else {
            return Vec::new();
        };
        if !ctx.mode.allows_any_tools() {
            return Vec::new();
        }

        let mut tools = vec![Self::make_tool("bot_read")];

        if ctx.mode.allows_writes() {
            tools.push(Self::make_tool("bot_write"));
        }

        tools
    }

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: Map<String, Value>,
        grant: &'a BuiltinMcpGrant,
    ) -> BoxFuture<'a, Option<CallToolResult>> {
        Box::pin(async move {
            let ctx = grant.bot_context.as_ref()?;

            match name {
                "bot_read" => Some(CallToolResult::structured(json!({
                    "botId": ctx.bot_id.as_str(),
                    "mode": ctx.mode.as_str(),
                    "args": args,
                }))),
                "bot_write" => {
                    if !ctx.mode.allows_writes() {
                        return Some(CallToolResult::error(vec![ContentBlock::text(
                            "Write tool disabled in read-only mode",
                        )]));
                    }

                    Some(CallToolResult::structured(json!({
                        "botId": ctx.bot_id.as_str(),
                        "wrote": args.get("key").cloned().unwrap_or(Value::Null),
                    })))
                }
                _ => None,
            }
        })
    }
}

#[tokio::test]
async fn builtin_tool_provider_respects_bot_session_modes_and_dispatches_calls() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(HtmlRenderStore::open(dir.path().join("renders")).expect("open store"));
    let server = BuiltinMcpServer::start(store)
        .await
        .expect("start builtin mcp server");
    server.register_tool_provider(Arc::new(MockBotToolProvider));

    let standard_ep = server
        .issue_grant(BuiltinMcpGrant {
            chat_id: ChatId::from("chat-std"),
            workspace_roots: vec![dir.path().to_path_buf()],
            allow_file_read: false,
            bot_context: None,
        })
        .expect("standard grant");

    let normal_ep = server
        .issue_grant(BuiltinMcpGrant {
            chat_id: ChatId::from("chat-bot-normal"),
            workspace_roots: vec![dir.path().to_path_buf()],
            allow_file_read: false,
            bot_context: Some(BotMcpContext {
                bot_id: BotId::from("bot-1"),
                mode: BotSessionMode::Normal,
                is_worker_session: false,
            }),
        })
        .expect("normal bot grant");

    let readonly_ep = server
        .issue_grant(BuiltinMcpGrant {
            chat_id: ChatId::from("chat-bot-ro"),
            workspace_roots: vec![dir.path().to_path_buf()],
            allow_file_read: false,
            bot_context: Some(BotMcpContext {
                bot_id: BotId::from("bot-1"),
                mode: BotSessionMode::ReadOnly,
                is_worker_session: false,
            }),
        })
        .expect("readonly bot grant");

    let reply_only_ep = server
        .issue_grant(BuiltinMcpGrant {
            chat_id: ChatId::from("chat-bot-reply"),
            workspace_roots: vec![dir.path().to_path_buf()],
            allow_file_read: false,
            bot_context: Some(BotMcpContext {
                bot_id: BotId::from("bot-1"),
                mode: BotSessionMode::ReplyOnly,
                is_worker_session: false,
            }),
        })
        .expect("reply-only bot grant");

    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {}
    });

    let tool_names = |resp: &Value| -> Vec<String> {
        resp["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect()
    };

    // Standard chat sees only `html_render`.
    let std_list = post_mcp_loopback_request(&standard_ep.url, &standard_ep.token, &list_req)
        .await
        .expect("standard tools/list");
    assert_eq!(tool_names(&std_list), vec![HTML_RENDER_TOOL_NAME]);

    let std_call = post_mcp_loopback_request(
        &standard_ep.url,
        &standard_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "bot_read", "arguments": {} }
        }),
    )
    .await
    .expect("standard unknown tool call");
    assert_eq!(std_call["result"]["isError"], json!(true));

    // Normal bot sees `html_render`, `bot_read`, and `bot_write`, and can invoke them.
    let normal_list = post_mcp_loopback_request(&normal_ep.url, &normal_ep.token, &list_req)
        .await
        .expect("normal tools/list");
    assert_eq!(
        tool_names(&normal_list),
        vec![HTML_RENDER_TOOL_NAME, "bot_read", "bot_write"]
    );

    let write_call = post_mcp_loopback_request(
        &normal_ep.url,
        &normal_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "bot_write", "arguments": { "key": "alpha" } }
        }),
    )
    .await
    .expect("normal bot_write call");

    assert_ne!(write_call["result"]["isError"], json!(true));
    assert_eq!(
        write_call["result"]["structuredContent"]["botId"],
        json!("bot-1")
    );
    assert_eq!(
        write_call["result"]["structuredContent"]["wrote"],
        json!("alpha")
    );

    // ReadOnly bot sees `html_render` + `bot_read`, and write calls return a tool error.
    let ro_list = post_mcp_loopback_request(&readonly_ep.url, &readonly_ep.token, &list_req)
        .await
        .expect("readonly tools/list");
    assert_eq!(
        tool_names(&ro_list),
        vec![HTML_RENDER_TOOL_NAME, "bot_read"]
    );

    let ro_read = post_mcp_loopback_request(
        &readonly_ep.url,
        &readonly_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "bot_read", "arguments": { "q": 1 } }
        }),
    )
    .await
    .expect("readonly bot_read call");

    assert_eq!(
        ro_read["result"]["structuredContent"]["mode"],
        json!("read_only")
    );

    let ro_write = post_mcp_loopback_request(
        &readonly_ep.url,
        &readonly_ep.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "bot_write", "arguments": { "key": "denied" } }
        }),
    )
    .await
    .expect("readonly bot_write call");
    assert_eq!(ro_write["result"]["isError"], json!(true));

    // ReplyOnly bot receives an empty tool list and every tool call is refused.
    let reply_list = post_mcp_loopback_request(&reply_only_ep.url, &reply_only_ep.token, &list_req)
        .await
        .expect("reply-only tools/list");
    assert!(tool_names(&reply_list).is_empty());

    for tool_name in [HTML_RENDER_TOOL_NAME, "bot_read"] {
        let refused = post_mcp_loopback_request(
            &reply_only_ep.url,
            &reply_only_ep.token,
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": { "name": tool_name, "arguments": {} }
            }),
        )
        .await
        .expect("reply-only tool call");
        assert_eq!(refused["result"]["isError"], json!(true));
    }

    server.shutdown().await;
}
