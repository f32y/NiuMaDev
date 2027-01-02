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

#[gpui::test]
async fn failed_generic_tools_expand_and_background_task_output_cache_refreshes_on_delta(
    cx: &mut TestAppContext,
) {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::SharedString;
    use nmd_base::id::{BackgroundTaskId, ToolCallId, TranscriptItemId};
    use nmd_chat_ui::{ChatViewEvent, PreformattedInlineOutput};
    use nmd_protocol::chat::{
        BackgroundTaskItem, BackgroundTaskStatus, BackgroundTaskType, ToolCallItem, ToolCallType,
        ToolLocation, TranscriptItem, ViewOp,
    };

    let mut h = ChatViewHarness::mount(cx, "chat-tools-and-bg", "NiuMaDev");
    let load_requests: Rc<RefCell<Vec<BackgroundTaskId>>> = Rc::new(RefCell::new(Vec::new()));
    let load_requests_sub = Rc::clone(&load_requests);

    h.subscribe(move |ev| {
        if let ChatViewEvent::LoadBackgroundTaskOutput { task_id, .. } = ev {
            load_requests_sub.borrow_mut().push(task_id.clone());
        }
    });

    let failed_mcp = TranscriptItem::ToolCall(Arc::new(ToolCallItem {
        id: TranscriptItemId::from("t-mcp-fail"),
        turn: 1,
        tool_call_id: ToolCallId::from("t-mcp-fail"),
        title: "fastsh/run".to_string(),
        name: "fastsh/run".to_string(),
        tool_type: ToolCallType::Other,
        status: ToolCallStatus::Failed,
        locations: Vec::new(),
        diffs: None,
        images: None,
        html_render: None,
        input_text: Some(Arc::from("rg foo")),
        input_bytes: None,
        input_omitted: false,
        output_text: Some(Arc::from("command failed: bad flag")),
        output_bytes: None,
        output_omitted: false,
        exit_code: None,
        input_summary: None,
        local_image_paths: None,
        mcp_target: None,
        is_internal_progress: false,
        focus_label: None,
        created_at_ms: 1_100,
    }));

    let failed_read = TranscriptItem::ToolCall(Arc::new(ToolCallItem {
        id: TranscriptItemId::from("t-read-fail"),
        turn: 1,
        tool_call_id: ToolCallId::from("t-read-fail"),
        title: "Read secret.txt".to_string(),
        name: "read_file".to_string(),
        tool_type: ToolCallType::Read,
        status: ToolCallStatus::Failed,
        locations: vec![ToolLocation {
            path: "secret.txt".to_string(),
            line: None,
        }],
        diffs: None,
        images: None,
        html_render: None,
        input_text: None,
        input_bytes: None,
        input_omitted: false,
        output_text: Some(Arc::from("EACCES: permission denied")),
        output_bytes: None,
        output_omitted: false,
        exit_code: None,
        input_summary: None,
        local_image_paths: None,
        mcp_target: None,
        is_internal_progress: false,
        focus_label: None,
        created_at_ms: 1_150,
    }));

    let make_bg = |status: BackgroundTaskStatus, preview: Option<&str>| {
        TranscriptItem::BackgroundTask(Box::new(BackgroundTaskItem {
            id: TranscriptItemId::from("bgtask-task-1"),
            turn: 1,
            task_id: BackgroundTaskId::from("task-1"),
            group_id: "default".to_string(),
            task_type: BackgroundTaskType::Command,
            label: "Run tests".to_string(),
            command: Some("cargo test".to_string()),
            cwd: Some("/repo".to_string()),
            status,
            started_at_ms: 1_200,
            settled_at_ms: (!status.is_active()).then_some(2_000),
            duration_ms: (!status.is_active()).then_some(800),
            exit_code: (!status.is_active()).then_some(0),
            progress: None,
            summary: None,
            error: None,
            output_preview: preview.map(str::to_string),
            output_file: Some("task-1.log".to_string()),
            resource_links: None,
            parent_tool_call_id: None,
            parent_subagent_id: None,
            can_stop: Some(status.is_active()),
            has_output: Some(true),
            created_at_ms: 1_200,
        }))
    };

    h.apply_items(
        vec![
            user_item("u1", 1, "Run tools", 1_000),
            failed_mcp,
            failed_read,
            make_bg(BackgroundTaskStatus::Running, None),
        ],
        ChatPhase::Prompting,
    );

    // 1. Expand the work group and its semantic groups; both failed generic MCP tool and
    //    failed Read tool must expand on click.
    let pump = |visual_cx: &mut gpui::VisualTestContext| {
        for _ in 0..8 {
            visual_cx
                .background_executor
                .advance_clock(Duration::from_millis(40));
            visual_cx.update(|window, cx| window.simulate_next_frame(cx));
            visual_cx.run_until_parked();
        }
    };

    h.click("work-group-header:work-1-t-mcp-fail");
    h.update(|pane, cx| {
        pane.toggle_semantic_group(SharedString::from("work-1-t-mcp-fail-sg-0"), cx);
        pane.toggle_semantic_group(SharedString::from("work-1-t-mcp-fail-sg-1"), cx);
    });
    pump(h.visual_cx);

    const MCP_STEP_ID: &str = "work-1-t-mcp-fail-tool-t-mcp-fail";
    const READ_STEP_ID: &str = "work-1-t-mcp-fail-tool-t-read-fail";

    assert!(
        h.bounds(&format!("tool-step-reveal:{MCP_STEP_ID}"))
            .is_none()
    );
    h.click(&format!("tool-step-row:{MCP_STEP_ID}"));
    pump(h.visual_cx);

    assert!(
        h.bounds(&format!("tool-step-reveal:{MCP_STEP_ID}"))
            .is_some(),
        "failed generic tool with output must expand when clicked"
    );

    assert!(
        h.bounds(&format!("tool-step-reveal:{READ_STEP_ID}"))
            .is_none()
    );
    h.click(&format!("tool-step-row:{READ_STEP_ID}"));
    pump(h.visual_cx);

    assert!(
        h.bounds(&format!("tool-step-reveal:{READ_STEP_ID}"))
            .is_some(),
        "failed Read tool with error output must expand when clicked"
    );

    // 2. Expanding running background task triggers initial load.
    assert!(load_requests.borrow().is_empty());
    h.click("bg-task-row:task-1");
    pump(h.visual_cx);
    assert_eq!(load_requests.borrow().len(), 1);
    assert!(h.bounds("bg-task-reveal:task-1").is_some());

    // Simulate partial output arriving while running.
    h.update(|pane, cx| {
        pane.set_background_task_output(
            BackgroundTaskId::from("task-1"),
            Some(PreformattedInlineOutput::from_text(SharedString::from(
                "running line 1",
            ))),
            cx,
        );
    });

    h.visual_cx.run_until_parked();

    // 3. Patch settling the open background task invalidates stale cache and auto-reloads once.
    h.apply_ops(vec![ViewOp::SpliceItems {
        from_index: 3,
        delete_count: 1,
        items: vec![make_bg(
            BackgroundTaskStatus::Completed,
            Some("all tests passed"),
        )],
    }]);

    assert_eq!(
        load_requests.borrow().len(),
        2,
        "settling an open background task must invalidate stale output and re-trigger lazy load"
    );

    h.update(|pane, cx| {
        pane.set_background_task_output(
            BackgroundTaskId::from("task-1"),
            Some(PreformattedInlineOutput::from_text(SharedString::from(
                "full final log",
            ))),
            cx,
        );
    });

    h.visual_cx.run_until_parked();

    // 4. Close the disclosure (waiting for exit unmount remeasure), then patch again:
    //    must invalidate silently with zero reload events.
    h.click("bg-task-row:task-1");
    pump(h.visual_cx);
    assert!(
        h.bounds("bg-task-reveal:task-1").is_none(),
        "closing background task row must unmount its reveal box"
    );

    h.apply_ops(vec![ViewOp::SpliceItems {
        from_index: 3,
        delete_count: 1,
        items: vec![make_bg(
            BackgroundTaskStatus::Completed,
            Some("updated preview"),
        )],
    }]);

    assert_eq!(
        load_requests.borrow().len(),
        2,
        "updating a closed background task must invalidate silently without emitting loads"
    );

    // Re-opening after closed invalidation fetches fresh output.
    h.click("bg-task-row:task-1");

    assert_eq!(
        load_requests.borrow().len(),
        3,
        "re-opening a background task invalidated while closed must trigger a fresh load"
    );

    // 5. While window is hidden, patching an open task invalidates cache without emitting loads;
    //    becoming visible again triggers a single fresh load.
    h.update(|pane, cx| {
        pane.set_background_task_output(
            BackgroundTaskId::from("task-1"),
            Some(PreformattedInlineOutput::from_text(SharedString::from(
                "loaded before hide",
            ))),
            cx,
        );

        pane.set_window_visible(false, cx);
    });

    h.apply_ops(vec![ViewOp::SpliceItems {
        from_index: 3,
        delete_count: 1,
        items: vec![make_bg(
            BackgroundTaskStatus::Completed,
            Some("updated while hidden"),
        )],
    }]);

    assert_eq!(
        load_requests.borrow().len(),
        3,
        "hidden window must defer background task reload until visible"
    );

    h.update(|pane, cx| pane.set_window_visible(true, cx));
    h.visual_cx.run_until_parked();

    assert_eq!(
        load_requests.borrow().len(),
        4,
        "restoring window visibility must reload invalidated open background task"
    );
}
