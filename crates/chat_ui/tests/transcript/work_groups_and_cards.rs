use std::sync::Arc;
use std::time::Duration;

use gpui::TestAppContext;
use nmd_base::id::{HtmlRenderId, TranscriptItemId};
use nmd_chat_ui::{
    active_html_webview_count, configure_html_webview_host, configure_html_webview_mock_backend,
    is_html_webview_runtime_alive, release_chat_html_previews,
};
use nmd_protocol::chat::{
    ChatPhase, HtmlRenderRef, NoticeItem, NoticeLevel, NoticeType, ToolCallStatus, TranscriptItem,
};

use super::common::{ChatViewHarness, assistant_item, html_tool_item, user_item};

#[gpui::test]
async fn chat_find_bar_searches_highlights_toggles_case_and_navigates_matches(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-find-bar", "NiuMaDev");

    let items = vec![
        user_item("u-1", 1, "Check TestFlight build", 1_000),
        assistant_item(
            "a-1",
            1,
            "Running `nmd_app --tests` and verifying test output.",
            false,
            1_100,
        ),
        TranscriptItem::Notice(Box::new(NoticeItem {
            id: TranscriptItemId::from("n-1"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_type: NoticeType::General,
            message: "TEST completed".to_string(),
            created_at_ms: 1_200,
        })),
    ];

    h.apply_items(items, ChatPhase::Ready);

    h.pane.update_in(h.visual_cx, |pane, window, cx| {
        pane.open_find(window, cx);
        assert!(pane.is_find_open());
    });
    h.visual_cx.run_until_parked();

    let viewport_sel = format!("chat-view:{}", h.chat_id.as_str());
    let find_bar_sel = format!("chat-find-bar:{}", h.chat_id.as_str());
    let viewport_bounds = h.bounds(&viewport_sel).expect("chat view viewport bounds");
    let find_bounds = h
        .bounds(&find_bar_sel)
        .expect("chat find bar bounds must be laid out when open");

    assert!(
        find_bounds.top() >= viewport_bounds.top()
            && find_bounds.bottom() <= viewport_bounds.bottom()
            && find_bounds.left() >= viewport_bounds.left()
            && find_bounds.right() <= viewport_bounds.right(),
        "FindBar ({find_bounds:?}) must lie inside ChatView viewport ({viewport_bounds:?})"
    );
    assert!(
        (f32::from(find_bounds.top() - viewport_bounds.top()) - 10.0).abs() <= 1.0,
        "FindBar must sit 10px from top of ChatView viewport: find={find_bounds:?}, viewport={viewport_bounds:?}"
    );
    assert!(
        (f32::from(viewport_bounds.right() - find_bounds.right()) - 14.0).abs() <= 1.0,
        "FindBar must sit 14px from right of ChatView viewport: find={find_bounds:?}, viewport={viewport_bounds:?}"
    );

    h.update(|pane, cx| {
        pane.set_find_query("test", cx);
    });
    h.visual_cx.run_until_parked();

    h.update(|pane, cx| {
        assert_eq!(pane.find_match_count(), 4);
        assert_eq!(pane.find_active_index(), Some(0));
        pane.find_next(cx);
        assert_eq!(pane.find_active_index(), Some(1));
    });

    h.visual_cx.run_until_parked();

    // Shift+Enter captured on FindBar moves to the previous match.
    h.visual_cx.simulate_keystrokes("shift-enter");
    h.visual_cx.run_until_parked();
    assert_eq!(h.read(|p| p.find_active_index()), Some(0));

    h.update(|pane, cx| {
        // Wrap to last match when moving backwards from first match without earlier history.
        pane.find_prev(cx);
        assert_eq!(pane.find_active_index(), Some(3));

        // Case-sensitive mode restricts to exact lowercase "test" matches ("--tests" and "test").
        pane.toggle_find_case(cx);
    });

    h.visual_cx.run_until_parked();
    assert_eq!(h.read(|p| p.find_match_count()), 2);
    assert_eq!(h.read(|p| p.find_active_index()), Some(0));

    // Escape captured on FindBar closes it.
    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();
    assert!(!h.read(|p| p.is_find_open()));
}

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
