use std::sync::Arc;

use gpui::{
    Modifiers, MouseButton, MouseDownEvent, MouseExitEvent, MouseUpEvent, ScrollDelta, ScrollEvent,
    ScrollSource, SharedString, TestAppContext, TouchPhase, WindowAppearance, point, px,
};
use nmd_chat_ui::{ChatViewEvent, TABLE_RESIZE_MIN_COL_WIDTH, clear_math_cache};
use nmd_protocol::chat::ChatPhase;
use nmd_ui::Theme;
use parking_lot::Mutex;

use super::common::{ChatViewHarness, assistant_item, user_item};

#[gpui::test]
fn chat_view_renders_upgraded_markdown_tables_footnotes_linked_images_and_code_scroll(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-markdown-upgrades", "Workspace");

    let opened_urls: Arc<Mutex<Vec<SharedString>>> = Arc::new(Mutex::new(Vec::new()));
    let urls_for_sub = Arc::clone(&opened_urls);

    h.subscribe(move |event| {
        if let ChatViewEvent::OpenUrl(url) = event {
            urls_for_sub.lock().push(url.clone());
        }
    });

    let tiny_png_data = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";
    let long_code = format!("const LONG_LINE: &str = \"{}\";", "x".repeat(220));

    let markdown = format!(
        "See [`chat_view.rs`](https://example.com/chat) and **[bold](https://example.com/bold)** or https://rust-lang.org[^ref].\n\n\
        | ColA | ColB | ColC | ColD | ColE | ColF |\n\
        | :--- | :---: | ---: | :--- | :---: | ---: |\n\
        | one | two | 3 | four | five | 6 |\n\n\
        [![Banner](https://example.com/banner.png)](https://example.com/banner-target)\n\n\
        [![Local]({tiny_png_data})](https://example.com/local-target)\n\n\
        ```rust\n{long_code}\n```\n\n\
        [^ref]: Verified footnote explanation."
    );

    h.apply_items(
        vec![
            user_item("u1", 1, "Show rich markdown", 1_000),
            assistant_item("a1", 1, &markdown, false, 2_000),
        ],
        ChatPhase::Ready,
    );

    assert!(h.bounds("assistant-a1-table-1").is_some());
    assert!(h.bounds("assistant-a1-footnotes-5").is_some());
    h.click("assistant-a1-ext-img-2");
    h.click("assistant-a1-img-link-3");

    assert_eq!(
        *opened_urls.lock(),
        vec![
            SharedString::from("https://example.com/banner-target"),
            SharedString::from("https://example.com/local-target"),
        ]
    );
}

#[gpui::test]
async fn chat_view_renders_latex_math_blocks_without_redundant_redraws(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-latex-math", "NiuMaDev");
    h.visual_cx.update(|_window, cx| clear_math_cache(cx));

    let items = vec![assistant_item(
        "a-math",
        1,
        concat!(
            "Inline $E = mc^2$ and display:\n\n",
            "$$\n\\sum_{i=1}^n i = \\frac{n(n+1)}{2}\n$$\n\n",
            "\\[\n\\int_0^1 x^2\\,dx = \\frac{1}{3}\n\\]\n\n",
            "$$\n\\nonexistentcmd{1}\n$$"
        ),
        false,
        1_000,
    )];

    h.apply_items(items, ChatPhase::Ready);

    // Both valid display formulas render as math cards and the invalid one falls back cleanly.
    assert!(
        h.bounds("assistant-a-math-math-card-1").is_some(),
        "first display math block should render into a math card"
    );
    assert!(
        h.bounds("assistant-a-math-math-card-2").is_some(),
        "second display math block should render into a math card"
    );
    assert!(
        h.bounds("assistant-a-math-math-fallback-3").is_some(),
        "invalid LaTeX block should render fallback banner"
    );

    // Warm cache must not trigger any additional background dispatches or redraws.
    let settled_renders = h.read(|pane| pane.render_count());
    h.visual_cx.run_until_parked();
    let after_idle_renders = h.read(|pane| pane.render_count());
    assert_eq!(
        after_idle_renders, settled_renders,
        "warm math cache must not cause redundant GPUI redraws"
    );
    h.visual_cx.update(|_window, cx| clear_math_cache(cx));
}

#[gpui::test]
async fn chat_view_renders_inline_math_flow_with_find_and_zero_extra_redraws(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-inline-math", "NiuMaDev");
    h.visual_cx.update(|_window, cx| clear_math_cache(cx));

    let items = vec![assistant_item(
        "a-inline",
        1,
        concat!(
            "## 能量公式 $E = mc^2$\n\n",
            "中文混排测试：当 $x > 0$ 时，分式 $\\frac{a + b}{c + d}$ 与 \\( \\alpha + \\beta \\) ",
            "以及 **加粗**、`code`、[链接](https://example.com) 和异常公式 $\\badmacro{1}$ 同行排版。\n\n",
            "| 名称 | 表达式 |\n| --- | --- |\n| 爱因斯坦 | $E = mc^2$ |"
        ),
        false,
        1_000,
    )];

    h.apply_items(items, ChatPhase::Ready);

    // Find bar locates inline math matches across headings and table cells.
    h.pane.update_in(h.visual_cx, |pane, window, cx| {
        pane.open_find(window, cx);
        pane.set_find_query("mc^2", cx);
    });
    h.visual_cx.run_until_parked();

    h.update(|pane, cx| {
        assert_eq!(pane.find_match_count(), 2);
        assert_eq!(pane.find_active_index(), Some(0));
        pane.close_find(cx);
    });

    h.visual_cx.run_until_parked();

    // Warm inline math cache must not schedule any background jobs or redraws when idle.
    let settled_renders = h.read(|pane| pane.render_count());
    h.visual_cx.run_until_parked();
    let after_idle_renders = h.read(|pane| pane.render_count());
    assert_eq!(
        after_idle_renders, settled_renders,
        "warm inline math cache must not trigger extra GPUI redraws"
    );
    h.visual_cx.update(|_window, cx| clear_math_cache(cx));
}

#[gpui::test]
fn wide_markdown_table_and_code_block_mount_horizontal_scroll_containers_without_redraw_churn(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-wide-table-code", "NiuMaDev");
    h.visual_cx
        .update(|_window, cx| Theme::init(cx, WindowAppearance::Dark));

    let long_code_line = "let very_long_identifier_for_horizontal_scroll_testing = ".to_string()
        + &"segment_".repeat(28)
        + "end;";

    let md = format!(
        concat!(
            "| # | Column A Description | Column B Description | Col C | Col D | Col E | Col F | Col G | Col H | Col I |\n",
            "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
            "| 1 | Long explanation text A | Long explanation text B | 100 | 200 | 300 | 400 | 500 | 600 | 700 |\n\n",
            "```rust\n{}\n```\n\n",
            "```text\nshort line\n```"
        ),
        long_code_line
    );

    h.apply_items(
        vec![assistant_item("a-wide", 1, &md, false, 1_000)],
        ChatPhase::Ready,
    );

    let table_scroll_bounds = h
        .bounds("assistant-a-wide-table-0-scroll")
        .expect("wide table HorizontalScrollArea must be mounted");
    let code_wrapped_bounds = h
        .bounds("assistant-a-wide-code-1-scroll")
        .expect("wide code block body must be mounted");
    let short_code_bounds = h
        .bounds("assistant-a-wide-code-2-scroll")
        .expect("short code block body must be mounted");

    assert!(
        h.bounds("assistant-a-wide-code-1-wrap").is_some(),
        "wide code block header wrap toggle button must be mounted"
    );

    assert!(f32::from(table_scroll_bounds.size.width) > 100.0);
    assert!(f32::from(code_wrapped_bounds.size.width) > 100.0);
    assert!(
        f32::from(code_wrapped_bounds.size.height)
            > f32::from(short_code_bounds.size.height) + 24.0,
        "code blocks must wrap by default so a long single line spans multiple lines (wrapped={} vs short={})",
        f32::from(code_wrapped_bounds.size.height),
        f32::from(short_code_bounds.size.height)
    );

    // Turning off word wrap on the wide code block mounts its horizontal scrollbar container.
    h.click("assistant-a-wide-code-1-wrap");
    let code_scroll_bounds = h
        .bounds("assistant-a-wide-code-1-scroll")
        .expect("unwrapped wide code block HorizontalScrollArea must be mounted");
    let short_code_after_toggle = h
        .bounds("assistant-a-wide-code-2-scroll")
        .expect("short code block body must stay mounted");

    assert!(
        f32::from(code_scroll_bounds.size.height)
            > f32::from(short_code_after_toggle.size.height) + 6.0,
        "unwrapped wide code block must activate horizontal scrollbar track reservation (unwrapped={} vs short={})",
        f32::from(code_scroll_bounds.size.height),
        f32::from(short_code_after_toggle.size.height)
    );
    assert!(
        f32::from(code_scroll_bounds.size.height) < f32::from(code_wrapped_bounds.size.height),
        "unwrapped single-line code block must be shorter than its multi-line wrapped height (unwrapped={} vs wrapped={})",
        f32::from(code_scroll_bounds.size.height),
        f32::from(code_wrapped_bounds.size.height)
    );

    // Settled frames must not cause continuous redraws.
    let settled = h.read(|pane| pane.render_count());
    h.visual_cx.run_until_parked();

    assert_eq!(
        h.read(|pane| pane.render_count()),
        settled,
        "horizontal scrollbars in Markdown must not trigger idle redraw churn"
    );

    // Clicking the bottom scrollbar track and sending Shift + wheel on both table and code block
    // must run cleanly without panics or redraw storms.
    let table_track = point(
        table_scroll_bounds.right() - px(16.0),
        table_scroll_bounds.bottom() - px(6.0),
    );
    h.visual_cx
        .simulate_mouse_down(table_track, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(table_track, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    h.visual_cx.simulate_event(ScrollEvent {
        position: code_scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::none()
        },
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    h.visual_cx.run_until_parked();
    let after_interact = h.read(|pane| pane.render_count());
    h.visual_cx.run_until_parked();

    assert_eq!(
        h.read(|pane| pane.render_count()),
        after_interact,
        "after horizontal scroll interaction, ChatView must settle with zero extra redraws"
    );

    // Toggling word wrap back on restores the multi-line wrapped height.
    h.click("assistant-a-wide-code-1-wrap");
    let code_rewrapped_bounds = h
        .bounds("assistant-a-wide-code-1-scroll")
        .expect("rewrapped code block body must be mounted");

    assert!(
        (f32::from(code_rewrapped_bounds.size.height) - f32::from(code_wrapped_bounds.size.height))
            .abs()
            <= 1.0,
        "re-enabling word wrap must restore wrapped height (got {} vs {})",
        f32::from(code_rewrapped_bounds.size.height),
        f32::from(code_wrapped_bounds.size.height)
    );
}

#[gpui::test]
fn markdown_table_column_drag_resize_scroll_overflow_and_double_click_reset(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-table-col-resize", "NiuMaDev");

    let md = concat!(
        "| # | Feature Description | Implementation Notes |\n",
        "| ---: | --- | --- |\n",
        "| 1 | Interactive column resizing lets readers widen long descriptions or narrow short columns on demand without reflow jitter | Keeps horizontal scroll synergy active |\n",
        "| 2 | Double clicking any column boundary quickly restores default automatic column sizing | Preserves text selection isolation |"
    );

    h.apply_items(
        vec![assistant_item("a-resize", 1, md, false, 1_000)],
        ChatPhase::Ready,
    );

    const TABLE_KEY: &str = "assistant-a-resize-table-0";
    const COL0_KEY: &str = "assistant-a-resize-table-0-col-0";
    const COL1_KEY: &str = "assistant-a-resize-table-0-col-1";
    const COL2_KEY: &str = "assistant-a-resize-table-0-col-2";
    const SCROLL_KEY: &str = "assistant-a-resize-table-0-scroll";

    let col0_initial = h.bounds(COL0_KEY).expect("col 0 initial bounds");
    let col1_initial = h.bounds(COL1_KEY).expect("col 1 initial bounds");
    let table_card_initial = h.bounds(TABLE_KEY).expect("table card initial bounds");

    // 1. Drag divider 1 from the body row region (below the header) rightward by +260px.
    let body_divider_y = col1_initial.bottom() + px(18.0);
    let drag_start = point(col1_initial.right(), body_divider_y);
    let drag_mid = point(col1_initial.right() + px(130.0), body_divider_y);
    let drag_end = point(col1_initial.right() + px(260.0), body_divider_y);

    h.visual_cx
        .simulate_mouse_move(drag_start, None, Modifiers::none());
    h.visual_cx
        .simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_move(drag_mid, Some(MouseButton::Left), Modifiers::none());
    h.visual_cx
        .simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    let col0_after_widen = h.bounds(COL0_KEY).expect("col 0 bounds after widen");
    let col1_after_widen = h.bounds(COL1_KEY).expect("col 1 bounds after widen");
    let col2_after_widen = h.bounds(COL2_KEY).expect("col 2 bounds after widen");
    let scroll_after_widen = h
        .bounds(SCROLL_KEY)
        .expect("table scroll bounds after widen");

    assert!(
        (f32::from(col1_after_widen.size.width) - (f32::from(col1_initial.size.width) + 260.0))
            .abs()
            <= 2.0,
        "dragging divider 1 by +260px must widen col 1 1:1 with zero initial jump (initial={}, after={})",
        f32::from(col1_initial.size.width),
        f32::from(col1_after_widen.size.width)
    );
    assert!(
        (f32::from(col0_after_widen.size.width) - f32::from(col0_initial.size.width)).abs() <= 1.0,
        "column to the left of dragged divider must not drift (initial={}, after={})",
        f32::from(col0_initial.size.width),
        f32::from(col0_after_widen.size.width)
    );
    assert!(
        f32::from(col2_after_widen.right()) > f32::from(scroll_after_widen.right()) + 100.0,
        "widening column past container width must overflow HorizontalScrollArea (col2_right={} vs viewport_right={})",
        f32::from(col2_after_widen.right()),
        f32::from(scroll_after_widen.right())
    );
    assert!(
        h.read(|p| p.selected_text().is_empty()),
        "dragging table column divider must never trigger ChatView text selection"
    );

    // Clicking the horizontal scrollbar track scrolls the widened table right, then back left.
    let track_right = point(
        scroll_after_widen.right() - px(16.0),
        scroll_after_widen.bottom() - px(6.0),
    );
    h.visual_cx
        .simulate_mouse_down(track_right, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(track_right, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();
    let col1_scrolled_right = h
        .bounds(COL1_KEY)
        .expect("col 1 bounds while scrolled right");

    assert!(
        f32::from(col1_scrolled_right.origin.x) < f32::from(col1_after_widen.origin.x) - 40.0,
        "clicking horizontal scrollbar track must scroll widened table right (before={}, after={})",
        f32::from(col1_after_widen.origin.x),
        f32::from(col1_scrolled_right.origin.x)
    );

    let track_left = point(
        scroll_after_widen.left() + px(16.0),
        scroll_after_widen.bottom() - px(6.0),
    );
    h.visual_cx
        .simulate_mouse_down(track_left, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(track_left, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    // 2. Drag divider 1 far left to verify the 48px minimum column width clamp and row remeasure.
    let col1_before_narrow = h.bounds(COL1_KEY).expect("col 1 bounds before narrow");
    let narrow_start = point(col1_before_narrow.right(), col1_before_narrow.center().y);
    let narrow_end = point(
        col1_before_narrow.right() - px(700.0),
        col1_before_narrow.center().y,
    );

    h.visual_cx
        .simulate_mouse_down(narrow_start, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_move(narrow_end, Some(MouseButton::Left), Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(narrow_end, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    let col1_narrow = h.bounds(COL1_KEY).expect("col 1 bounds after narrow");
    let table_card_narrow = h.bounds(TABLE_KEY).expect("table card bounds after narrow");

    assert!(
        (f32::from(col1_narrow.size.width) - TABLE_RESIZE_MIN_COL_WIDTH).abs() <= 1.0,
        "narrowing col 1 must clamp cleanly at {}px, got {}",
        TABLE_RESIZE_MIN_COL_WIDTH,
        f32::from(col1_narrow.size.width)
    );
    assert!(
        f32::from(table_card_narrow.size.height) > f32::from(table_card_initial.size.height) + 20.0,
        "narrowing a prose column must remeasure table row taller for wrapped lines (initial={}, narrow={})",
        f32::from(table_card_initial.size.height),
        f32::from(table_card_narrow.size.height)
    );
    assert!(
        h.read(|p| p.selected_text().is_empty()),
        "narrowing table column must not trigger text selection"
    );

    // 3. Double-clicking divider 1 (at a visible Y even when the tall wrapped header scrolled
    // above the viewport) resets the table back to default automatic column widths without
    // triggering ChatView's double-click word selection.
    let visible_reset_y = col1_narrow
        .center()
        .y
        .max(px(40.0))
        .min(table_card_narrow.bottom() - px(24.0));
    let reset_pos = point(col1_narrow.right(), visible_reset_y);

    h.visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: reset_pos,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    h.visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: reset_pos,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    h.visual_cx.run_until_parked();
    let col1_reset = h
        .bounds(COL1_KEY)
        .expect("col 1 bounds after double-click reset");

    assert!(
        (f32::from(col1_reset.size.width) - f32::from(col1_initial.size.width)).abs() <= 2.0,
        "double-clicking the only resized column divider must restore default auto width (initial={}, reset={})",
        f32::from(col1_initial.size.width),
        f32::from(col1_reset.size.width)
    );
    assert!(
        h.read(|p| p.selected_text().is_empty()),
        "double-clicking a table column divider must never trigger word selection"
    );

    // 4. Releasing mouse outside the window (MouseMove with pressed_button = None) ends drag cleanly,
    // and settled hover/exit incurs zero idle redraws.
    let stray_start = point(col1_reset.right(), col1_reset.center().y);
    h.visual_cx
        .simulate_mouse_down(stray_start, MouseButton::Left, Modifiers::none());

    h.visual_cx.simulate_mouse_move(
        point(stray_start.x + px(40.0), stray_start.y),
        Some(MouseButton::Left),
        Modifiers::none(),
    );

    h.visual_cx.simulate_mouse_move(
        point(stray_start.x + px(120.0), stray_start.y),
        None,
        Modifiers::none(),
    );

    h.visual_cx.simulate_mouse_move(
        point(stray_start.x + px(220.0), stray_start.y),
        None,
        Modifiers::none(),
    );

    h.visual_cx.simulate_event(MouseExitEvent {
        position: point(px(-10.0), px(-10.0)),
        pressed_button: None,
        modifiers: Modifiers::none(),
    });

    h.visual_cx.run_until_parked();
    let col1_after_released_move = h
        .bounds(COL1_KEY)
        .expect("col 1 bounds after released move");

    assert!(
        (f32::from(col1_after_released_move.size.width)
            - (f32::from(col1_reset.size.width) + 40.0))
            .abs()
            <= 2.0,
        "MouseMove with released left button must end drag instead of continuing to resize (expected ~{}, got {})",
        f32::from(col1_reset.size.width) + 40.0,
        f32::from(col1_after_released_move.size.width)
    );

    let settled_renders = h.read(|p| p.render_count());
    h.visual_cx.run_until_parked();

    assert_eq!(
        h.read(|p| p.render_count()),
        settled_renders,
        "settled table after column resize and mouse exit must incur zero idle redraws"
    );
}

#[gpui::test]
fn markdown_table_column_resize_persists_across_virtualized_scroll_and_single_col_reset(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-table-resize-scroll-persist", "NiuMaDev");
    h.visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    let table_md = concat!(
        "| ID | Summary | Details |\n",
        "| ---: | --- | --- |\n",
        "| 1 | Short summary column | Extra details column for scroll persistence check |"
    );
    let mut items = vec![assistant_item("a-top-table", 1, table_md, false, 1_000)];

    for idx in 2..=36u32 {
        let body = format!(
            "Turn {idx} filler paragraph line 1.\n\nTurn {idx} filler paragraph line 2 with enough vertical height to push turn 1 well outside the virtualized list overdraw."
        );

        items.push(assistant_item(
            &format!("a-fill-{idx}"),
            idx,
            &body,
            false,
            1_000 + u64::from(idx) * 10,
        ));
    }

    h.apply_items(items, ChatPhase::Ready);
    h.update(|pane, cx| pane.scroll_to_top(cx));
    h.visual_cx.run_until_parked();

    const TABLE_KEY: &str = "assistant-a-top-table-table-0";
    const COL0_KEY: &str = "assistant-a-top-table-table-0-col-0";
    const COL1_KEY: &str = "assistant-a-top-table-table-0-col-1";

    let col0_initial = h.bounds(COL0_KEY).expect("top table col 0 must be mounted");
    let col1_initial = h.bounds(COL1_KEY).expect("top table col 1 must be mounted");

    // Resize both column 0 (+60px) and column 1 (+80px).
    let d0_start = point(col0_initial.right(), col0_initial.center().y);
    let d0_end = point(col0_initial.right() + px(60.0), col0_initial.center().y);
    h.visual_cx
        .simulate_mouse_down(d0_start, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_move(d0_end, Some(MouseButton::Left), Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(d0_end, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    let col1_mid = h
        .bounds(COL1_KEY)
        .expect("col 1 bounds after resizing col 0");
    let d1_start = point(col1_mid.right(), col1_mid.center().y);
    let d1_end = point(col1_mid.right() + px(80.0), col1_mid.center().y);
    h.visual_cx
        .simulate_mouse_down(d1_start, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_move(d1_end, Some(MouseButton::Left), Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(d1_end, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    let col0_resized = h.bounds(COL0_KEY).expect("col 0 resized bounds");
    let col1_resized = h.bounds(COL1_KEY).expect("col 1 resized bounds");

    assert!(
        (f32::from(col0_resized.size.width) - (f32::from(col0_initial.size.width) + 60.0)).abs()
            <= 2.0
    );
    assert!(
        (f32::from(col1_resized.size.width) - (f32::from(col1_mid.size.width) + 80.0)).abs() <= 2.0
    );

    // Scroll all the way to the bottom so turn 1 is evicted from the virtualized list viewport.
    h.update(|pane, cx| pane.scroll_to_bottom(cx));
    h.visual_cx.run_until_parked();
    assert!(
        h.bounds(TABLE_KEY).is_none(),
        "top table must be evicted from virtualized list when scrolled to bottom"
    );

    // Scroll back to the top and confirm both resized column widths survived eviction.
    h.update(|pane, cx| pane.scroll_to_top(cx));
    h.visual_cx.run_until_parked();
    let col0_returned = h
        .bounds(COL0_KEY)
        .expect("col 0 bounds after scrolling back to top");
    let col1_returned = h
        .bounds(COL1_KEY)
        .expect("col 1 bounds after scrolling back to top");

    assert!(
        (f32::from(col0_returned.size.width) - f32::from(col0_resized.size.width)).abs() <= 1.0,
        "col 0 custom width must persist across virtualized scroll eviction"
    );
    assert!(
        (f32::from(col1_returned.size.width) - f32::from(col1_resized.size.width)).abs() <= 1.0,
        "col 1 custom width must persist across virtualized scroll eviction"
    );

    // Double-click divider 1 only: col 1 resets while col 0 keeps its custom width.
    let reset_d1 = point(col1_returned.right(), col1_returned.center().y);

    h.visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: reset_d1,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    h.visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: reset_d1,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    h.visual_cx.run_until_parked();
    let col0_after_d1_reset = h.bounds(COL0_KEY).expect("col 0 after resetting col 1");
    let col1_after_d1_reset = h.bounds(COL1_KEY).expect("col 1 after resetting col 1");

    assert!(
        (f32::from(col0_after_d1_reset.size.width) - f32::from(col0_resized.size.width)).abs()
            <= 1.0,
        "resetting col 1 must keep col 0's customized width"
    );
    assert!(
        f32::from(col1_after_d1_reset.size.width) < f32::from(col1_resized.size.width) - 50.0,
        "resetting col 1 must shrink it back to its default estimated width (resized={}, reset={})",
        f32::from(col1_resized.size.width),
        f32::from(col1_after_d1_reset.size.width)
    );

    // Double-click divider 0 (the last remaining customized column): entire table restores auto-flex.
    let reset_d0 = point(col0_after_d1_reset.right(), col0_after_d1_reset.center().y);

    h.visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: reset_d0,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    h.visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: reset_d0,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    h.visual_cx.run_until_parked();
    let col0_final = h
        .bounds(COL0_KEY)
        .expect("col 0 after resetting all columns");
    let col1_final = h
        .bounds(COL1_KEY)
        .expect("col 1 after resetting all columns");

    assert!(
        (f32::from(col0_final.size.width) - f32::from(col0_initial.size.width)).abs() <= 2.0,
        "resetting last customized column must restore col 0 auto width (initial={}, final={})",
        f32::from(col0_initial.size.width),
        f32::from(col0_final.size.width)
    );
    assert!(
        (f32::from(col1_final.size.width) - f32::from(col1_initial.size.width)).abs() <= 2.0,
        "resetting last customized column must restore col 1 auto-flex width (initial={}, final={})",
        f32::from(col1_initial.size.width),
        f32::from(col1_final.size.width)
    );
}
