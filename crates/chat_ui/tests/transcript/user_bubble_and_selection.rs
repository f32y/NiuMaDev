use std::time::Duration;

use gpui::{Modifiers, MouseButton, TestAppContext, point, px};
use nmd_i18n::{ResolvedLocale, translate_for};
use nmd_protocol::chat::{ChatPhase, TranscriptItem, UserMessageItem};

use super::common::{ChatViewHarness, assistant_item, user_item};

#[gpui::test]
async fn unpressed_mouse_move_never_fabricates_or_extends_selection(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-released-move-selection", "NiuMaDev");

    h.apply_items(
        vec![
            user_item("u1", 1, "Question", 1_000),
            assistant_item(
                "a1",
                1,
                "Alpha beta gamma delta epsilon.\n\nZeta eta theta iota kappa.",
                false,
                1_500,
            ),
        ],
        ChatPhase::Ready,
    );

    let first_para = h
        .read(|p| p.segment_bounds(1, 0))
        .expect("first paragraph bounds");
    let second_para = h
        .read(|p| p.segment_bounds(1, 1))
        .expect("second paragraph bounds");

    // Case 1: MouseDown without any dragged selection, followed by an unpressed MouseMove
    // (as if MouseUp were lost) must clear the pending drag instead of selecting text.
    h.visual_cx
        .simulate_mouse_down(first_para.center(), MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    h.visual_cx
        .simulate_mouse_move(second_para.center(), None, Modifiers::none());
    h.visual_cx.run_until_parked();

    assert_eq!(
        h.read(|p| p.selected_text()),
        "",
        "unpressed MouseMove after an undragged MouseDown must not create a text selection"
    );

    // Case 2: A real drag within paragraph 1, followed by an unpressed MouseMove onto
    // paragraph 2 (lost MouseUp) must preserve the dragged selection without extending it
    // into paragraph 2.
    let drag_start = point(first_para.left() + px(2.0), first_para.center().y);
    let drag_mid = point(first_para.left() + px(50.0), first_para.center().y);
    h.visual_cx
        .simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_move(drag_mid, Some(MouseButton::Left), Modifiers::none());
    h.visual_cx.run_until_parked();

    let before_release_move = h.read(|p| p.selected_text());
    assert!(
        !before_release_move.is_empty(),
        "real drag must produce a non-empty selection"
    );
    assert!(
        !before_release_move.contains("Zeta"),
        "real drag stayed in first paragraph"
    );

    h.visual_cx
        .simulate_mouse_move(second_para.center(), None, Modifiers::none());
    h.visual_cx.run_until_parked();

    assert_eq!(
        h.read(|p| p.selected_text()),
        before_release_move,
        "unpressed MouseMove must preserve existing drag selection without extending to cursor"
    );
}

#[gpui::test]
fn user_bubble_clamps_wrapped_single_paragraph_without_newlines_and_toggles_expand(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-user-bubble-clamp", "NiuMaDev");

    let seven_lines = (1..=7)
        .map(|i| format!("Line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let eight_lines = (1..=8)
        .map(|i| format!("Line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    // Zero newline characters: must wrap across ~12+ visual lines inside the 75% bubble width.
    let single_long_paragraph = "word_segment ".repeat(110).trim().to_string();
    assert!(!single_long_paragraph.contains('\n'));

    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-seven".into(),
            turn: 1,
            text: seven_lines,
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms: 1_750_000_000_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-eight".into(),
            turn: 2,
            text: eight_lines,
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms: 1_750_000_001_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-wrap".into(),
            turn: 3,
            text: single_long_paragraph,
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms: 1_750_000_002_000,
        })),
    ];

    h.apply_items(items, ChatPhase::Ready);

    // Initial settled render must schedule zero idle animation frames.
    let initial_frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    h.visual_cx.run_until_parked();
    assert_eq!(
        initial_frames, 0,
        "initial collapsed user bubbles must not request idle animation frames"
    );

    // 1. Exactly 7 lines: must NOT collapse and must NOT render an expand button.
    let seven_bubble = h
        .bounds("user-bubble:user-u-seven")
        .expect("7-line user bubble must render");

    assert!(
        h.bounds("user-bubble-expand:user-u-seven").is_none(),
        "7-line user bubble must not show Show more button"
    );
    assert!(
        h.bounds("user-bubble-collapse:user-u-seven").is_none(),
        "7-line user bubble must not show Collapse button"
    );

    // 2. 8 newline-separated lines: must collapse to 7 lines + bottom Show more button.
    let eight_collapsed_bubble = h
        .bounds("user-bubble:user-u-eight")
        .expect("8-line user bubble must render");
    let eight_expand_btn = h
        .bounds("user-bubble-expand:user-u-eight")
        .expect("8-line user bubble must render Show more button");

    assert!(
        eight_expand_btn.bottom() <= eight_collapsed_bubble.bottom()
            && eight_expand_btn.top() >= eight_collapsed_bubble.top(),
        "Show more button ({eight_expand_btn:?}) must sit inside 8-line bubble ({eight_collapsed_bubble:?})"
    );

    // 3. Single continuous paragraph with ZERO newlines: must auto-detect >7 wrapped lines.
    let wrap_collapsed_bubble = h
        .bounds("user-bubble:user-u-wrap")
        .expect("wrapped single-paragraph user bubble must render");

    assert!(
        h.bounds("user-bubble-expand:user-u-wrap").is_some(),
        "single-paragraph user bubble exceeding 7 wrapped lines must show Show more button"
    );

    assert!(
        (f32::from(wrap_collapsed_bubble.size.height)
            - f32::from(eight_collapsed_bubble.size.height))
        .abs()
            <= 2.0,
        "collapsed 7-line height must match regardless of whether overflow came from wrapping ({:?}) or newlines ({:?})",
        wrap_collapsed_bubble.size.height,
        eight_collapsed_bubble.size.height
    );
    assert!(
        wrap_collapsed_bubble.size.height > seven_bubble.size.height,
        "collapsed bubble includes bottom toggle bar height above plain 7-line bubble"
    );

    // 4. Clicking Show more animates smoothly on a critically damped spring and switches button to Collapse.
    h.click("user-bubble-expand:user-u-wrap");
    assert!(
        h.read(|p| p.selected_text().is_empty()),
        "clicking Show more must not start a phantom text selection"
    );
    assert!(
        h.bounds("user-bubble-expand:user-u-wrap").is_none(),
        "Show more button must be replaced by Collapse after expanding"
    );

    // Mid-flight (~45ms): spring schedules animation frames and height lies strictly between collapsed and full.
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));
    let mid_expand_frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    h.visual_cx.run_until_parked();
    assert!(
        mid_expand_frames > 0,
        "expanding user bubble must schedule animation frames while transitioning"
    );

    let wrap_mid_expand_bubble = h
        .bounds("user-bubble:user-u-wrap")
        .expect("mid-expand user bubble bounds");

    // Settle expand spring (~300ms total): reaches full expanded height and stops scheduling frames.
    h.settle_collapse();

    let idle_after_expand = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        idle_after_expand, 0,
        "settled expanded user bubble must schedule zero idle animation frames"
    );

    let wrap_expanded_bubble = h
        .bounds("user-bubble:user-u-wrap")
        .expect("expanded user bubble bounds");
    assert!(
        h.bounds("user-bubble-collapse:user-u-wrap").is_some(),
        "expanded user bubble must switch button to Collapse"
    );

    assert!(
        wrap_mid_expand_bubble.size.height > wrap_collapsed_bubble.size.height
            && wrap_mid_expand_bubble.size.height < wrap_expanded_bubble.size.height,
        "mid-expand height ({:?}) must interpolate smoothly between collapsed ({:?}) and expanded ({:?})",
        wrap_mid_expand_bubble.size.height,
        wrap_collapsed_bubble.size.height,
        wrap_expanded_bubble.size.height
    );
    assert!(
        f32::from(wrap_expanded_bubble.size.height - wrap_collapsed_bubble.size.height) > 60.0,
        "expanding wrapped bubble must substantially increase height: collapsed={:?}, expanded={:?}",
        wrap_collapsed_bubble.size.height,
        wrap_expanded_bubble.size.height
    );

    // 5. Clicking Collapse animates smoothly back to the exact 7-line collapsed height and stops ticking.
    h.click("user-bubble-collapse:user-u-wrap");
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(35));
    let mid_collapse_frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    h.visual_cx.run_until_parked();
    assert!(
        mid_collapse_frames > 0,
        "collapsing user bubble must schedule animation frames while transitioning"
    );

    let wrap_mid_collapse_bubble = h
        .bounds("user-bubble:user-u-wrap")
        .expect("mid-collapse user bubble bounds");

    h.settle_collapse();

    let idle_after_collapse = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        idle_after_collapse, 0,
        "settled re-collapsed user bubble must schedule zero idle animation frames"
    );
    let wrap_recollapsed_bubble = h
        .bounds("user-bubble:user-u-wrap")
        .expect("re-collapsed user bubble bounds");

    assert!(
        wrap_mid_collapse_bubble.size.height < wrap_expanded_bubble.size.height
            && wrap_mid_collapse_bubble.size.height > wrap_recollapsed_bubble.size.height,
        "mid-collapse height ({:?}) must interpolate smoothly between expanded ({:?}) and collapsed ({:?})",
        wrap_mid_collapse_bubble.size.height,
        wrap_expanded_bubble.size.height,
        wrap_recollapsed_bubble.size.height
    );
    assert!(
        h.bounds("user-bubble-expand:user-u-wrap").is_some(),
        "re-collapsed bubble must restore Show more button"
    );
    assert!(
        (f32::from(wrap_recollapsed_bubble.size.height)
            - f32::from(wrap_collapsed_bubble.size.height))
        .abs()
            <= 1.0,
        "re-collapsed height ({:?}) must match original collapsed height ({:?})",
        wrap_recollapsed_bubble.size.height,
        wrap_collapsed_bubble.size.height
    );
}

#[gpui::test]
fn user_bubble_collapsed_clips_selection_bounds_and_auto_expands_on_find(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-user-bubble-find", "NiuMaDev");

    // Verify exact zh-CN and en toggle labels.
    assert_eq!(
        translate_for(ResolvedLocale::ZhCn, "chat.show_more").as_ref(),
        "显示更多"
    );
    assert_eq!(
        translate_for(ResolvedLocale::ZhCn, "chat.collapse_content").as_ref(),
        "收起内容"
    );
    assert_eq!(
        translate_for(ResolvedLocale::En, "chat.show_more").as_ref(),
        "Show more"
    );
    assert_eq!(
        translate_for(ResolvedLocale::En, "chat.collapse_content").as_ref(),
        "Show less"
    );

    let mut lines: Vec<String> = (1..=14).map(|i| format!("User line number {i}")).collect();
    lines[12] = "User line 13 HIDDEN_NEEDLE_LINE_13".to_string();

    let items = vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-find".into(),
        turn: 1,
        text: lines.join("\n"),
        attachments: Vec::new(),
        references: None,
        async_question_replies: None,
        created_at_ms: 1_750_000_000_000,
    }))];

    h.apply_items(items, ChatPhase::Ready);
    h.advance_frames(1, 0);

    let collapsed_bubble = h
        .bounds("user-bubble:user-u-find")
        .expect("collapsed user bubble bounds");

    let expand_btn = h
        .bounds("user-bubble-expand:user-u-find")
        .expect("14-line user bubble must start collapsed");
    let seg_bounds = h
        .read(|p| p.segment_bounds(0, 0))
        .expect("collapsed user text segment must register visible bounds");
    assert!(
        seg_bounds.bottom() <= expand_btn.top(),
        "collapsed text selection bounds ({seg_bounds:?}) must stay strictly above Show more button ({expand_btn:?})"
    );

    // Searching for hidden line 13 must match and auto-expand the user bubble.
    h.pane.update_in(h.visual_cx, |pane, window, cx| {
        pane.open_find(window, cx);
        pane.set_find_query("HIDDEN_NEEDLE_LINE_13", cx);
    });
    h.visual_cx.run_until_parked();
    h.settle_collapse();

    assert_eq!(
        h.read(|p| p.find_match_count()),
        1,
        "Find must locate hidden match inside collapsed user bubble"
    );

    let expanded_bubble = h
        .bounds("user-bubble:user-u-find")
        .expect("auto-expanded user bubble bounds");

    assert!(
        h.bounds("user-bubble-collapse:user-u-find").is_some(),
        "activating Find match in collapsed user bubble must auto-expand it"
    );
    assert!(
        f32::from(expanded_bubble.size.height - collapsed_bubble.size.height) > 100.0,
        "auto-expanded 14-line bubble ({:?}) must be much taller than collapsed 7-line bubble ({:?})",
        expanded_bubble.size.height,
        collapsed_bubble.size.height
    );
}
