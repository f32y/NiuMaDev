use std::sync::Arc;
use std::time::Duration;

use gpui::{Modifiers, SharedString, TestAppContext, WindowAppearance};
use nmd_base::id::{ChatId, TranscriptItemId};
use nmd_chat_ui::{
    ChatView, ChatViewEvent, ForkBannerInfo, INITIAL_VISIBLE_DIFF_LINES, PreparedRow,
    clear_diff_shaped_line_cache, clear_highlight_cache, diff_shaped_line_cache_len,
    highlight_cache_stats, is_highlight_engine_loaded,
};
use nmd_i18n::ResolvedLocale;
use nmd_protocol::chat::{
    ChatPatch, ChatPhase, ChatSnapshot, PlanStep, PlanStepStatus, ToolCallStatus, ToolCallType,
    ToolDiff, ToolDiffChangeType, TranscriptItem, TurnOutcome, TurnStatusItem, ViewCursor, ViewOp,
    ViewSlotPatch, ViewSlots,
};
use nmd_protocol::state::ChatWidthPreference;
use parking_lot::Mutex;

use super::common::{
    assistant_item, click_debug, mount_chat_view, tool_item, turn_status_item, user_item,
};

#[gpui::test]
async fn diff_card_caps_initial_lines_at_160_expands_and_copies_patch(cx: &mut TestAppContext) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-diff-card", "NiuMaDev");

    let copied = Arc::new(Mutex::new(Vec::<String>::new()));
    let copied_clone = Arc::clone(&copied);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event: &ChatViewEvent, _cx| {
            if let ChatViewEvent::CopyText(text) = event {
                copied_clone.lock().push(text.to_string());
            }
        })
        .detach();
    });

    let added_lines: Vec<String> = (1..=220)
        .map(|n| format!("pub fn line_{n}() {{}}"))
        .collect();

    let large_diff = ToolDiff {
        path: "src/large.rs".to_string(),
        old_text: None,
        new_text: added_lines.join("\n"),
        change_type: Some(ToolDiffChangeType::Added),
        truncated: None,
        precomputed: None,
    };

    let small_diff = ToolDiff {
        path: "src/small.rs".to_string(),
        old_text: Some("pub fn old_name() {}\n".to_string()),
        new_text: "pub fn new_name() {}\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                items: vec![
                    user_item("u1", 1, "Generate large file", 1_750_000_000_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Create src/large.rs",
                        Some(vec![large_diff, small_diff]),
                        1_750_000_001_000,
                    ),
                    assistant_item("a1", 1, "Done.", false, 1_750_000_002_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Large Diff".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let footer_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.key.clone()),
                _ => None,
            })
            .expect("turn footer key")
    });
    assert_eq!(footer_key.as_ref(), "turn-footer-1");

    // Review button opens both the TurnDiffSummary and every file DiffCard.
    pane.update(visual_cx, |pane, cx| {
        pane.review_diff_footer(footer_key.clone(), cx);
    });
    visual_cx.run_until_parked();

    // Advance the CollapsibleReveal spring to settled open height.
    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    assert_eq!(INITIAL_VISIBLE_DIFF_LINES, 160);
    assert!(
        visual_cx
            .debug_bounds("diff-card:turn-footer-1-file-0")
            .is_some(),
        "DiffCard must mount when TurnDiffSummary file is expanded"
    );

    let expand_bounds = visual_cx
        .debug_bounds("diff-expand:turn-footer-1-file-0")
        .expect("diff expand bar must appear for diffs over 160 lines");
    click_debug(visual_cx, "diff-copy:turn-footer-1-file-1");

    {
        let patches = copied.lock();
        assert_eq!(patches.len(), 1);
        assert!(patches[0].contains("--- a/src/small.rs"));
        assert!(patches[0].contains("+++ b/src/small.rs"));
        assert!(patches[0].contains("-pub fn old_name() {}"));
        assert!(patches[0].contains("+pub fn new_name() {}"));
    }

    visual_cx.simulate_click(expand_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("diff-collapse:turn-footer-1-file-0")
            .is_some(),
        "clicking expand must reveal all diff lines and swap to collapse bar"
    );
}

#[gpui::test]
fn diff_body_culls_offscreen_lines_and_reuses_shaped_line_cache(cx: &mut TestAppContext) {
    clear_diff_shaped_line_cache();
    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Dark);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });
    let chat_id = ChatId::from("chat-diff-culling");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let lines: Vec<String> = (1..=600)
        .map(|idx| format!("pub const ROW_{idx:04}: usize = {idx};"))
        .collect();

    let huge_diff = ToolDiff {
        path: "src/culled_diff.rs".to_string(),
        old_text: None,
        new_text: lines.join("\n"),
        change_type: Some(ToolDiffChangeType::Added),
        truncated: None,
        precomputed: None,
    };

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                items: vec![
                    user_item("u1", 1, "Add 600 constants", 1_750_000_000_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Write src/culled_diff.rs",
                        Some(vec![huge_diff]),
                        1_750_000_001_000,
                    ),
                    assistant_item("a1", 1, "Added 600 rows.", false, 1_750_000_002_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Culling".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let footer_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.key.clone()),
                _ => None,
            })
            .expect("footer key")
    });

    pane.update(visual_cx, |pane, cx| {
        pane.review_diff_footer(footer_key.clone(), cx);
        pane.toggle_diff_body(SharedString::from(format!("{footer_key}-file-0")), cx);
    });
    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    // Clear the cache once settled so we measure a single steady-state paint of the 600-line diff.
    visual_cx.update(|window, cx| {
        clear_diff_shaped_line_cache();
        window.refresh();
        window.simulate_next_frame(cx);
    });

    visual_cx.run_until_parked();
    let painted_count = visual_cx.update(|_window, _cx| diff_shaped_line_cache_len());
    assert!(
        painted_count > 0 && painted_count <= 80,
        "viewport culling must shape only visible rows of a 600-line diff, shaped {painted_count}"
    );

    visual_cx.update(|window, cx| {
        window.refresh();
        window.simulate_next_frame(cx);
    });
    visual_cx.run_until_parked();
    let after_repaint = visual_cx.update(|_window, _cx| diff_shaped_line_cache_len());
    assert_eq!(
        after_repaint, painted_count,
        "subsequent repaint at same scroll offset must reuse cached ShapedLines"
    );
}

#[gpui::test]
async fn chat_view_lazy_highlights_closed_code_blocks_and_diffs_in_background(
    cx: &mut TestAppContext,
) {
    cx.background_executor.allow_parking();
    clear_highlight_cache();
    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Dark);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });
    let chat_id = ChatId::from("chat-syntax-highlight");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let diff = ToolDiff {
        path: "src/highlight_target.rs".to_string(),
        old_text: Some("pub fn old_value() -> i32 { 1 }\n".to_string()),
        new_text: "pub fn new_value() -> i32 { 42 }\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };

    let markdown = "Here is the snippet:\n\n```rust\npub fn answer() -> u32 {\n    42\n}\n```";

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                items: vec![
                    user_item("u1", 1, "Show Rust code", 1_750_000_000_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Edit src/highlight_target.rs",
                        Some(vec![diff]),
                        1_750_000_001_000,
                    ),
                    assistant_item("a1", 1, markdown, false, 1_750_000_002_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Syntax".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let footer_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.key.clone()),
                _ => None,
            })
            .expect("footer key")
    });

    pane.update(visual_cx, |pane, cx| {
        pane.review_diff_footer(footer_key, cx);
    });

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if is_highlight_engine_loaded() && highlight_cache_stats().entries >= 2 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        is_highlight_engine_loaded(),
        "background syntect engine must load lazily on first closed code block/diff"
    );
    assert!(
        highlight_cache_stats().entries >= 2,
        "both closed Rust code block and expanded Rust DiffCard must populate highlight cache"
    );
}

#[gpui::test]
async fn chat_view_docks_plan_bar_only_when_inline_plan_card_scrolls_out_of_view(
    cx: &mut TestAppContext,
) {
    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-plan-dock", "NiuMaDev");

    let docked_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let docked_sink = Arc::clone(&docked_events);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::PlanDockedChanged { docked, .. } = event {
                docked_sink.lock().push(*docked);
            }
        })
        .detach();
    });

    let plan = vec![
        PlanStep {
            content: "Analyze task".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Stream long response".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
    ];

    let mut items = Vec::new();

    for turn in 1..=10u32 {
        items.push(user_item(
            &format!("u-{turn}"),
            turn,
            &format!("History prompt {turn}"),
            1000 + u64::from(turn) * 100,
        ));

        items.push(assistant_item(
            &format!("a-{turn}"),
            turn,
            &format!("History reply {turn}\n\nParagraph two for spacing.\n\nParagraph three."),
            false,
            1050 + u64::from(turn) * 100,
        ));
    }

    items.push(user_item("u-latest", 11, "Latest prompt", 5000));
    items.push(assistant_item("a-latest", 11, "Short reply.", true, 5100));
    let total_items = items.len();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: total_items,
                    total_items,
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Plan Dock".to_string(),
                    plan,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("inline-plan-card").is_some(),
        "inline PlanCard must be visible initially"
    );
    assert!(
        !pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must stay undocked while inline PlanCard is in view"
    );

    // Push a long response that scrolls the inline PlanCard above the viewport.
    let long_chunk = (0..60)
        .map(|i| format!("\n\nStreaming paragraph {i}: detailed architecture notes and checks."))
        .collect::<String>();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![ViewOp::AppendText {
                    item_id: TranscriptItemId::from("a-latest"),
                    delta: long_chunk,
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();
    assert!(
        pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must dock once long output pushes inline PlanCard above the viewport"
    );

    // Scroll to the top of history so the inline PlanCard is below the viewport.
    pane.update(visual_cx, |pane, cx| {
        pane.scroll_to_top(cx);
    });
    visual_cx.run_until_parked();
    assert!(
        pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must remain docked when inline PlanCard is below the viewport"
    );

    // Completing all steps while still Prompting keeps the inline PlanCard and docked PlanBar live.
    let completed_plan = vec![
        PlanStep {
            content: "Analyze task".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Stream long response".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 2,
                to_revision: 3,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Plan(completed_plan.clone()),
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();
    assert!(
        pane.read_with(visual_cx, |pane, _| pane.inline_plan_row_index().is_some()),
        "inline PlanCard must stay mounted while the turn is still streaming"
    );
    assert!(
        pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must remain docked while scrolled away from an active turn's completed PlanCard"
    );

    // Settling the turn collapses the live PlanCard into a plan chip and undocks PlanBar.
    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 3,
                to_revision: 4,
                ops: vec![
                    ViewOp::SetStreaming {
                        item_id: TranscriptItemId::from("a-latest"),
                        streaming: false,
                    },
                    ViewOp::SpliceItems {
                        from_index: total_items,
                        delete_count: 0,
                        items: vec![TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                            id: TranscriptItemId::from("ts-latest"),
                            turn: 11,
                            status: TurnOutcome::Completed,
                            started_at_ms: 5000,
                            ended_at_ms: 5600,
                            duration_ms: 600,
                            plan: Some(completed_plan),
                            created_at_ms: 5600,
                        }))],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                    },
                ],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        pane.read_with(visual_cx, |pane, _| pane.inline_plan_row_index().is_none()),
        "inline PlanCard must unmount once the turn settles"
    );
    assert!(
        !pane.read_with(visual_cx, |pane, _| pane.is_plan_docked()),
        "PlanBar must undock once the turn settles"
    );
    assert!(
        docked_events.lock().as_slice() == [true, false],
        "expected PlanDockedChanged transitions [true, false], got {:?}",
        docked_events.lock().as_slice()
    );
}

#[gpui::test]
fn chat_view_fork_banner_renders_and_emits_open_parent_event(cx: &mut TestAppContext) {
    use nmd_ui::init as init_ui;

    cx.update(|cx| {
        init_ui(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });
    let parent_id = ChatId::from("parent-origin");
    let chat_id = ChatId::from("fork-child");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "Workspace",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let opened_parent: Arc<Mutex<Option<ChatId>>> = Arc::new(Mutex::new(None));
    let opened_for_sub = Arc::clone(&opened_parent);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenParentChat(id) = event {
                *opened_for_sub.lock() = Some(id.clone());
            }
        })
        .detach();
    });

    // Empty forked chat still renders the banner and Open parent button.
    pane.update(visual_cx, |pane, cx| {
        pane.set_fork_info(
            Some(ForkBannerInfo {
                parent_chat_id: parent_id.clone(),
                parent_title: Some(SharedString::from("Origin Thread")),
                parent_available: true,
                forked_from_turn: None,
                forked_from_item_id: None,
            }),
            cx,
        );
    });

    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());
    let open_btn = visual_cx
        .debug_bounds("fork-open-parent-btn")
        .expect("empty fork open parent button");
    visual_cx.simulate_click(open_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert_eq!(*opened_parent.lock(), Some(parent_id.clone()));

    // Populated forked chat renders banner, boundary divider, and reacts when parent is deleted.
    *opened_parent.lock() = None;

    pane.update(visual_cx, |pane, cx| {
        pane.set_fork_info(
            Some(ForkBannerInfo {
                parent_chat_id: parent_id.clone(),
                parent_title: Some(SharedString::from("Origin Thread")),
                parent_available: true,
                forked_from_turn: Some(1),
                forked_from_item_id: Some(TranscriptItemId::from("s1")),
            }),
            cx,
        );

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                items: vec![
                    user_item("u1", 1, "Inherited question", 1_000),
                    assistant_item("a1", 1, "Inherited answer", false, 2_000),
                    turn_status_item("s1", 1, TurnOutcome::Completed, 3_000),
                ],
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());
    assert!(visual_cx.debug_bounds("fork-boundary-divider").is_some());
    click_debug(visual_cx, "fork-open-parent-btn");
    assert_eq!(*opened_parent.lock(), Some(parent_id.clone()));

    // Deleted parent hides Open parent button while preserving the banner.
    pane.update(visual_cx, |pane, cx| {
        pane.set_fork_info(
            Some(ForkBannerInfo {
                parent_chat_id: parent_id.clone(),
                parent_title: None,
                parent_available: false,
                forked_from_turn: Some(1),
                forked_from_item_id: Some(TranscriptItemId::from("s1")),
            }),
            cx,
        );
    });

    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("fork-context-banner").is_some());
    assert!(visual_cx.debug_bounds("fork-open-parent-btn").is_none());
}

#[gpui::test]
fn chat_view_turn_diff_summary_paginates_beyond_20_files(cx: &mut TestAppContext) {
    use nmd_ui::init as init_ui;

    cx.update(|cx| {
        init_ui(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });
    let chat_id = ChatId::from("chat-diff-pagination");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "Workspace",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let diffs: Vec<ToolDiff> = (0..25)
        .map(|idx| ToolDiff {
            path: format!("src/mod_{idx:02}.rs"),
            old_text: Some(format!("pub fn f_{idx}() {{}}\n")),
            new_text: format!("pub fn f_{idx}() -> usize {{ {idx} }}\n"),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
        })
        .collect();

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                items: vec![
                    user_item("u1", 1, "Refactor 25 modules", 1_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Edit 25 files",
                        Some(diffs),
                        2_000,
                    ),
                    assistant_item("a1", 1, "Updated all 25 modules.", false, 3_000),
                    turn_status_item("s1", 1, TurnOutcome::Completed, 4_000),
                ],
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 4,
                    total_items: 4,
                },
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_diff_footer(SharedString::from("turn-footer-1"), cx);
    });
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("diff-file-row:turn-footer-1-file-0")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("diff-file-row:turn-footer-1-file-19")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("diff-file-row:turn-footer-1-file-20")
            .is_none()
    );

    click_debug(visual_cx, "diff-show-more:turn-footer-1");

    assert!(
        visual_cx
            .debug_bounds("diff-show-more:turn-footer-1")
            .is_none()
    );
    assert!(
        visual_cx
            .debug_bounds("diff-file-row:turn-footer-1-file-24")
            .is_some()
    );
}

#[gpui::test]
fn chat_view_turn_diff_rows_expose_hover_open_and_reveal_actions(cx: &mut TestAppContext) {
    use nmd_ui::init as init_ui;

    cx.update(|cx| {
        init_ui(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });
    let chat_id = ChatId::from("chat-diff-row-actions");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "Workspace",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let opened_files: Arc<Mutex<Vec<SharedString>>> = Arc::new(Mutex::new(Vec::new()));
    let revealed_files: Arc<Mutex<Vec<SharedString>>> = Arc::new(Mutex::new(Vec::new()));
    let opened_sub = Arc::clone(&opened_files);
    let revealed_sub = Arc::clone(&revealed_files);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| match event {
            ChatViewEvent::OpenFile(path) => opened_sub.lock().push(path.clone()),
            ChatViewEvent::RevealFile(path) => revealed_sub.lock().push(path.clone()),
            _ => {}
        })
        .detach();
    });

    let diffs = vec![
        ToolDiff {
            path: "src/app.rs".to_string(),
            old_text: Some("fn a() {}\n".to_string()),
            new_text: "fn a() -> usize { 1 }\n".to_string(),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
        },
        ToolDiff {
            path: "src/old.rs".to_string(),
            old_text: Some("fn legacy() {}\n".to_string()),
            new_text: String::new(),
            change_type: Some(ToolDiffChangeType::Deleted),
            truncated: None,
            precomputed: None,
        },
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                items: vec![
                    user_item("u1", 1, "Update app and delete old", 1_000),
                    tool_item(
                        "t1",
                        1,
                        ToolCallType::Edit,
                        ToolCallStatus::Completed,
                        "Edit files",
                        Some(diffs),
                        2_000,
                    ),
                    assistant_item("a1", 1, "Done.", false, 3_000),
                    turn_status_item("s1", 1, TurnOutcome::Completed, 4_000),
                ],
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 4,
                    total_items: 4,
                },
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_diff_footer(SharedString::from("turn-footer-1"), cx);
    });
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let open_edited = visual_cx
        .debug_bounds("diff-row-open:turn-footer-1-file-0")
        .expect("edited file open button");
    let reveal_edited = visual_cx
        .debug_bounds("diff-row-reveal:turn-footer-1-file-0")
        .expect("edited file reveal button");

    assert!(
        visual_cx
            .debug_bounds("diff-row-open:turn-footer-1-file-1")
            .is_none(),
        "deleted file must hide open file action"
    );

    let reveal_deleted = visual_cx
        .debug_bounds("diff-row-reveal:turn-footer-1-file-1")
        .expect("deleted file reveal button");
    visual_cx.simulate_click(open_edited.center(), Modifiers::none());
    visual_cx.simulate_click(reveal_edited.center(), Modifiers::none());
    visual_cx.simulate_click(reveal_deleted.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(*opened_files.lock(), vec![SharedString::from("src/app.rs")]);
    assert_eq!(
        *revealed_files.lock(),
        vec![
            SharedString::from("src/app.rs"),
            SharedString::from("src/old.rs"),
        ]
    );

    assert!(
        visual_cx
            .debug_bounds("diff-file-deleted:turn-footer-1-file-0")
            .is_none(),
        "edited file must not use deleted styling"
    );
    assert!(
        visual_cx
            .debug_bounds("diff-file-deleted:turn-footer-1-file-1")
            .is_some(),
        "deleted file must render with deleted styling"
    );

    assert!(
        visual_cx
            .debug_bounds("diff-file-reveal:turn-footer-1-file-0")
            .is_none(),
        "clicking quick actions must not expand the file row"
    );
}
