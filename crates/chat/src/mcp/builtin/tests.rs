use std::fs;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nmd_base::id::{ChatId, HtmlRenderId};
use nmd_storage::html_render_store::HtmlRenderStore;
use serde_json::{Map, json};
use tempfile::TempDir;

use super::html_render::{execute_html_render, execute_html_render_with_extra_roots};
use super::{BuiltinMcpGrant, GrantStore, MAX_RENDERS_PER_SESSION};
use crate::mcp::bridge::{parse_mcp_bridge_url_arg, resolve_mcp_bridge_binary};
use crate::mcp::http_rpc::is_loopback_http_url;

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
