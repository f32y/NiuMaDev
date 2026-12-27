use std::sync::Arc;
use std::time::Duration;

use gpui::{Modifiers, MouseButton, TestAppContext, point, px};
use nmd_base::id::{HtmlRenderId, TranscriptItemId};
use nmd_chat_ui::{
    PreparedRow, WorkStep, active_html_webview_count, configure_html_webview_host,
    configure_html_webview_mock_backend, is_html_webview_runtime_alive, release_chat_html_previews,
};
use nmd_protocol::chat::{
    AsyncQuestionAttachment, ChatPhase, HtmlRenderRef, NoticeItem, NoticeLevel, NoticeType,
    QuestionAnswerItem, QuestionAnswerOutcome, QuestionAnswerReceiptEntry,
    QuestionAnswerRequestType, QueuedPromptItem, ToolCallStatus, ToolCallType, TranscriptItem,
    TurnOutcome, ViewOp, ViewSlotPatch, ViewSlots,
};

use super::common::{
    ChatViewHarness, assistant_item, html_tool_item, thought_item, tool_item, turn_status_span,
    user_item,
};

#[gpui::test]
async fn streaming_work_group_hides_live_tool_preview_until_expanded(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-streaming-work-group-collapsed", "NiuMaDev");

    h.apply_items(
        vec![
            user_item(
                "u1",
                1,
                "Inspect settings provider buttons",
                1_750_000_000_000,
            ),
            thought_item(
                "th1",
                1,
                "Checking StatefulInteractiveElement imports",
                true,
                1_750_000_001_000,
            ),
            tool_item(
                "t1",
                1,
                ToolCallType::Execute,
                ToolCallStatus::InProgress,
                "rg -n compact_row_icon_button crates/app/src",
                None,
                1_750_000_002_000,
            ),
        ],
        ChatPhase::Prompting,
    );

    let work_key = h.read(|pane| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) => {
                    assert!(wg.streaming, "work group must be streaming");
                    assert_eq!(
                        wg.focus_label.as_ref(),
                        "Checking StatefulInteractiveElement imports"
                    );
                    Some(wg.key.clone())
                }
                _ => None,
            })
            .expect("streaming work group row")
    });

    let root_selector = format!("work-group-root:{work_key}");
    let header_selector = format!("work-group-header:{work_key}");
    let reveal_selector = format!("work-group-reveal:{work_key}");
    let root_bounds = h
        .bounds(&root_selector)
        .expect("collapsed streaming work group root bounds");
    let header_bounds = h
        .bounds(&header_selector)
        .expect("collapsed streaming work group header bounds");

    assert!(
        h.bounds(&reveal_selector).is_none(),
        "collapsed streaming work group must not mount detail subtree"
    );
    assert!(
        (f32::from(root_bounds.size.height) - f32::from(header_bounds.size.height)).abs() < 0.5,
        "collapsed streaming work group must render only the header without a live preview sub-item (root={}, header={})",
        f32::from(root_bounds.size.height),
        f32::from(header_bounds.size.height),
    );

    // Expanding the streaming work group reveals its detail tree.
    h.update(|pane, cx| {
        pane.toggle_work_group(work_key.clone(), cx);
    });
    h.visual_cx.run_until_parked();
    h.settle_collapse();

    let reveal_bounds = h
        .bounds(&reveal_selector)
        .expect("expanded streaming work group reveal bounds");
    assert!(
        f32::from(reveal_bounds.size.height) > 10.0,
        "expanding streaming work group must reveal tool call details"
    );
}

#[gpui::test]
fn discarding_queued_answer_restores_question_button_without_other_patches(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-queued-answer", "NiuMaDev");
    let mut question = assistant_item("q", 1, "Pick one", false, 1000);

    let TranscriptItem::AssistantMessage(message) = &mut question else {
        unreachable!();
    };

    message.async_questions = Some(AsyncQuestionAttachment {
        message_id: "q".into(),
        questions: Vec::new(),
    });

    let answer = QueuedPromptItem {
        id: "queued".into(),
        text: "Reply".into(),
        async_question_message_id: Some("q".into()),
        async_question_replies: None,
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1100,
        editing: None,
    };

    h.apply_items_with_slots(
        vec![question],
        ViewSlots {
            phase: ChatPhase::Ready,
            queued_prompts: Some(vec![answer]),
            ..ViewSlots::default()
        },
    );

    assert!(h.bounds("reopen-async-question-btn:q").is_none());

    h.apply_ops(vec![ViewOp::ReplaceSlot {
        slot: ViewSlotPatch::QueuedPrompts(Vec::new()),
    }]);
    assert!(h.bounds("reopen-async-question-btn:q").is_some());

    // Discarding a queued answer while the window is hidden must also flush on visibility restore.
    h.apply_ops(vec![ViewOp::ReplaceSlot {
        slot: ViewSlotPatch::QueuedPrompts(vec![QueuedPromptItem {
            id: "queued-2".into(),
            text: "Reply".into(),
            async_question_message_id: Some("q".into()),
            async_question_replies: None,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1200,
            editing: None,
        }]),
    }]);

    assert!(h.bounds("reopen-async-question-btn:q").is_none());

    h.update(|pane, cx| pane.set_window_visible(false, cx));
    h.apply_ops(vec![ViewOp::ReplaceSlot {
        slot: ViewSlotPatch::QueuedPrompts(Vec::new()),
    }]);
    h.update(|pane, cx| pane.set_window_visible(true, cx));
    h.visual_cx.run_until_parked();
    assert!(h.bounds("reopen-async-question-btn:q").is_some());
}

#[gpui::test]
async fn question_answer_card_wraps_long_text_and_folds_optional_freeform(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-question-answer-card", "NiuMaDev");

    let long_q1 = "独立的 gpui 仓库不再包含 gpui_tokio（仅约 100 行 Tokio 桥接代码），希望如何处理 gpui_tokio 以及工作区依赖路径和 CI 缓存配置？";
    let long_q2 = "NiuMaDev 的 3 个 GitHub Actions workflow（ci / macos-package / windows-package）目前写死了检测 ../zed/ 并检出 f32y/zed，是否一并切换到新仓库并同步更新构建脚本？";
    let long_a1 = "保留 third_party/gpui_tokio 并在 workspace Cargo.toml 中显式指向独立 gpui 仓库的 nmd 分支，确保离线构建和 CI 均保持稳定";

    h.apply_items(
        vec![
            user_item("u1", 1, "Update gpui fork", 1_750_000_000_000),
            TranscriptItem::QuestionAnswer(Box::new(QuestionAnswerItem {
                id: TranscriptItemId::from("qa-1"),
                turn: 1,
                request_type: QuestionAnswerRequestType::Form,
                title: Some("The agent has 2 questions.".to_string()),
                entries: vec![
                    QuestionAnswerReceiptEntry {
                        question: long_q1.to_string(),
                        answer: long_a1.to_string(),
                        skipped: None,
                    },
                    QuestionAnswerReceiptEntry {
                        question: format!("Optional free-form answer to: {long_q1}"),
                        answer: String::new(),
                        skipped: Some(true),
                    },
                    QuestionAnswerReceiptEntry {
                        question: long_q2.to_string(),
                        answer: "Yes, switch all workflows".to_string(),
                        skipped: None,
                    },
                    QuestionAnswerReceiptEntry {
                        question: format!("Optional free-form answer to: {long_q2}"),
                        answer: "Update release scripts too".to_string(),
                        skipped: None,
                    },
                ],
                outcome: QuestionAnswerOutcome::Answered,
                url: None,
                display_host: None,
                elicitation_id: None,
                completed_at_ms: Some(1_750_000_001_000),
                created_at_ms: 1_750_000_001_000,
            })),
        ],
        ChatPhase::Ready,
    );

    h.read(|pane| {
        let qa = pane
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::QuestionAnswer(qa) => Some(qa),
                _ => None,
            })
            .expect("QuestionAnswerRow rendered");

        assert_eq!(
            qa.entries.len(),
            2,
            "companion optional free-form fields must fold into their parent questions"
        );
        assert_eq!(qa.entries[0].answer, long_a1);
        assert_eq!(
            qa.entries[1].answer,
            "Yes, switch all workflows, Update release scripts too (write-in)"
        );
    });

    let card = h
        .bounds("question-answer-card:qa-qa-1")
        .expect("question answer card bounds");
    let header = h
        .bounds("question-answer-header:qa-qa-1")
        .expect("question answer header bounds");
    let entry0 = h
        .bounds("question-answer-entry:qa-qa-1:0")
        .expect("first question entry bounds");
    let entry1 = h
        .bounds("question-answer-entry:qa-qa-1:1")
        .expect("second question entry bounds");

    let q0 = h
        .bounds("question-answer-q:qa-qa-1:0")
        .expect("first question text bounds");
    let a0 = h
        .bounds("question-answer-a:qa-qa-1:0")
        .expect("first answer text bounds");
    let q1 = h
        .bounds("question-answer-q:qa-qa-1:1")
        .expect("second question text bounds");
    let a1 = h
        .bounds("question-answer-a:qa-qa-1:1")
        .expect("second answer text bounds");

    assert!(
        h.bounds("question-answer-entry:qa-qa-1:2").is_none(),
        "folded companion entries must not render extra rows"
    );

    // Header sits above entry 0, and entry 1 stacks vertically below entry 0.
    assert!(header.bottom() <= entry0.top() + px(1.0));
    assert!(entry0.bottom() <= entry1.top() + px(1.0));

    // Question and answer stack vertically inside each entry and stay strictly inside card bounds.
    assert!(q0.bottom() <= a0.top() + px(1.0));
    assert!(q1.bottom() <= a1.top() + px(1.0));

    for (label, bounds) in [("q0", q0), ("a0", a0), ("q1", q1), ("a1", a1)] {
        assert!(
            bounds.left() >= card.left(),
            "{label} left {:?} must stay inside card left {:?}",
            bounds.left(),
            card.left()
        );
        assert!(
            bounds.right() <= card.right(),
            "{label} right {:?} must not overflow card right {:?}",
            bounds.right(),
            card.right()
        );
    }

    // Long question and answer must wrap across multiple lines inside the card.
    assert!(
        q1.size.height > px(30.0),
        "long question must wrap to multiple lines, got height {:?}",
        q1.size.height
    );
    assert!(
        a0.size.height > px(30.0),
        "long answer must wrap to multiple lines, got height {:?}",
        a0.size.height
    );
}

#[gpui::test]
fn context_compacted_and_interrupted_render_as_unified_dividers_without_breaking_selection(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-dividers", "NiuMaDev");

    h.apply_items(
        vec![
            user_item("u1", 1, "First prompt", 1_000),
            assistant_item("a1", 1, "Reply before compaction", false, 1_100),
            TranscriptItem::Notice(Box::new(NoticeItem {
                id: TranscriptItemId::from("cmp-1"),
                turn: 1,
                level: NoticeLevel::Info,
                notice_type: NoticeType::ContextCompacted,
                message: "Conversation compacted".to_string(),
                created_at_ms: 1_200,
            })),
            assistant_item("a2", 1, "Reply after compaction", false, 1_300),
            turn_status_span("ts-1", 1, TurnOutcome::Cancelled, 1_000, 1_400),
        ],
        ChatPhase::Ready,
    );

    let compacted_bounds = h
        .bounds("context-compacted:notice-cmp-1")
        .expect("context compacted divider bounds");
    let interrupted_bounds = h
        .bounds("turn-interrupted:turn-interrupted-1")
        .expect("interrupted divider bounds");
    assert!(compacted_bounds.size.width > px(200.0));
    assert!(interrupted_bounds.size.width > px(200.0));
    assert_eq!(compacted_bounds.size.height, interrupted_bounds.size.height);

    // Dragging selection from before the compacted divider to after it must select both replies
    // cleanly without including divider text or misaligning row segment indices.
    let (before_row, after_row) = h.read(|pane| {
        let mut before = None;
        let mut after = None;

        for (idx, row) in pane.rows().iter().enumerate() {
            if let PreparedRow::AssistantMarkdown(md) = row.as_ref() {
                let preview = md.preview_text.as_deref().unwrap_or("");

                if preview.contains("Reply before compaction") {
                    before = Some(idx);
                } else if preview.contains("Reply after compaction") {
                    after = Some(idx);
                }
            }
        }

        (
            before.expect("before assistant row"),
            after.expect("after assistant row"),
        )
    });

    let start_bounds = h
        .read(|pane| pane.segment_bounds(before_row, 0))
        .expect("before segment bounds");
    let end_bounds = h
        .read(|pane| pane.segment_bounds(after_row, 0))
        .expect("after segment bounds");
    let drag_start = point(start_bounds.left() + px(2.0), start_bounds.center().y);
    let drag_end = point(end_bounds.right() - px(2.0), end_bounds.center().y);

    h.visual_cx
        .simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    let selected = h.read(|pane| pane.selected_text());
    assert!(selected.contains("Reply before compaction"));
    assert!(selected.contains("Reply after compaction"));
    assert!(!selected.contains("Conversation compacted"));
}

#[gpui::test]
async fn jump_to_search_hit_resolves_user_assistant_and_notice_rows(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-search-jump", "NiuMaDev");

    let items = vec![
        user_item("u-1", 1, "Initial question about search", 1_000),
        assistant_item(
            "a-1",
            1,
            "Detailed answer mentioning TestFlight",
            false,
            1_100,
        ),
        TranscriptItem::Notice(Box::new(NoticeItem {
            id: TranscriptItemId::from("n-1"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_type: NoticeType::General,
            message: "Build notice warning".to_string(),
            created_at_ms: 1_200,
        })),
    ];

    h.apply_items(items, ChatPhase::Ready);

    h.update(|pane, cx| {
        assert!(pane.jump_to_search_hit(&TranscriptItemId::from("u-1"), Some(1), cx));
        assert!(pane.jump_to_search_hit(&TranscriptItemId::from("a-1"), Some(1), cx));
        assert!(pane.jump_to_search_hit(&TranscriptItemId::from("n-1"), Some(1), cx));
        assert!(!pane.jump_to_search_hit(&TranscriptItemId::from("missing-item"), Some(99), cx));
    });
}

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
async fn streaming_work_group_collapses_multiline_tool_title_and_constrains_header(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-streaming-multiline-title", "NiuMaDev");
    let multiline_title = "Run \"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe\" -Command \"@'\nimport os, glob, json\nprint('hello')\"";

    h.apply_items(
        vec![
            user_item("u1", 1, "Run diagnostic script", 1_750_000_000_000),
            tool_item(
                "t1",
                1,
                ToolCallType::Execute,
                ToolCallStatus::InProgress,
                multiline_title,
                None,
                1_750_000_001_000,
            ),
        ],
        ChatPhase::Prompting,
    );

    let work_key = h.read(|pane| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) => {
                    assert!(wg.streaming, "work group must be streaming");
                    assert!(
                        !wg.focus_label.contains('\n') && !wg.focus_label.contains('\r'),
                        "streaming work group focus_label must be single-line: {:?}",
                        wg.focus_label
                    );
                    assert!(
                        wg.focus_label.contains("import os, glob, json"),
                        "collapsed focus_label must retain subsequent line content: {:?}",
                        wg.focus_label
                    );

                    for group in &wg.semantic_groups {
                        for step in &group.steps {
                            if let WorkStep::Command { summary, .. } = step {
                                assert!(
                                    !summary.contains('\n') && !summary.contains('\r'),
                                    "command step summary must be single-line: {summary:?}"
                                );
                            }
                        }
                    }

                    Some(wg.key.clone())
                }
                _ => None,
            })
            .expect("streaming work group row")
    });

    let root_bounds = h
        .bounds(&format!("work-group-root:{work_key}"))
        .expect("streaming work group root bounds");
    let header_bounds = h
        .bounds(&format!("work-group-header:{work_key}"))
        .expect("streaming work group header bounds");
    assert!(
        header_bounds.right() <= root_bounds.right() + px(0.5),
        "streaming work group header must stay within root bounds (header={header_bounds:?}, root={root_bounds:?})"
    );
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
