use std::sync::Arc;
use std::time::Duration;

use gpui::TestAppContext;
use nmd_base::id::HtmlRenderId;
use nmd_chat_ui::{
    active_html_webview_count, configure_html_webview_host, configure_html_webview_mock_backend,
    is_html_webview_runtime_alive, release_chat_html_previews,
};
use nmd_protocol::chat::{ChatPhase, HtmlRenderRef, ToolCallStatus};

use super::common::{ChatViewHarness, assistant_item, html_tool_item, user_item};

#[gpui::test]
async fn html_previews_do_not_load_webview_until_manual_click_and_release_on_close(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-html-manual", "NiuMaDev");

    // Configuring startup host hooks must never initialize the WebView runtime.
    h.visual_cx.update(|_window, cx| {
        configure_html_webview_mock_backend(cx);
        configure_html_webview_host(Some(Duration::from_secs(60)), None, None, cx);
        assert_eq!(active_html_webview_count(cx), 0);
        assert!(!is_html_webview_runtime_alive(cx));
    });

    const RENDER_ID_HEX: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    const TOOL_PREVIEW_SELECTOR: &str =
        "work-1-t1-html-dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd-preview";

    let render_id = HtmlRenderId::from(RENDER_ID_HEX);

    let items = vec![
        user_item("u1", 1, "Show me a dashboard and an HTML snippet", 1000),
        html_tool_item(
            "t1",
            1,
            ToolCallStatus::Completed,
            "html_render",
            Some(HtmlRenderRef {
                render_id: render_id.clone(),
                title: "KPI Dashboard".to_string(),
                height: 360,
                byte_length: 1024,
            }),
            None,
            1100,
        ),
        assistant_item(
            "a1",
            1,
            "Here is an inline HTML snippet:\n\n```html\n<div class=\"card\">Hello</div>\n```",
            false,
            1300,
        ),
    ];

    h.update(|pane, _| {
        pane.set_html_loader(Arc::new(move |id| {
            if id == &render_id {
                Ok("<!doctype html><html><body><h1>KPI</h1></body></html>".to_string())
            } else {
                Err("missing".to_string())
            }
        }));
    });

    h.apply_items(items, ChatPhase::Idle);

    // 1. Default state: zero WebView instances and zero runtime initialization.
    h.visual_cx.update(|_window, cx| {
        assert_eq!(
            active_html_webview_count(cx),
            0,
            "HTML frames must not auto-load before manual user click"
        );
        assert!(
            !is_html_webview_runtime_alive(cx),
            "WebView runtime must stay unloaded until manually requested"
        );
    });

    // 2. Both trigger surfaces render their manual preview controls.
    assert!(
        h.bounds("assistant-a1-md-html-preview-tab-1").is_some(),
        "closed ```html block must show manual Preview tab"
    );
    assert!(
        h.bounds(TOOL_PREVIEW_SELECTOR).is_some(),
        "tool html_render card must render manual Preview button"
    );

    // 3. Clicking the manual Preview tab opens one managed preview slot.
    h.click("assistant-a1-md-html-preview-tab-1");

    h.visual_cx.update(|_window, cx| {
        assert_eq!(
            active_html_webview_count(cx),
            1,
            "manual Preview click must register the markdown HTML preview frame"
        );
    });

    // Re-query bounds after the assistant row remeasured, then click the tool html_render Preview button.
    h.click(TOOL_PREVIEW_SELECTOR);

    h.visual_cx.update(|_window, cx| {
        assert_eq!(
            active_html_webview_count(cx),
            2,
            "manual Preview click on tool card must register the second preview frame"
        );
    });

    // 4. Closing the chat tab immediately tears down all previews belonging to that chat.
    let chat_id = h.chat_id.clone();

    h.visual_cx.update(|_window, cx| {
        release_chat_html_previews(&chat_id, cx);
        assert_eq!(
            active_html_webview_count(cx),
            0,
            "closing the chat tab must immediately release its HTML previews"
        );
    });
}
