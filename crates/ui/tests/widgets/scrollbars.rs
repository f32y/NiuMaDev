use std::cell::Cell;
use std::time::Duration;

use gpui::{
    Context, InteractiveElement, IntoElement, Modifiers, MouseButton, MouseExitEvent,
    ParentElement, Render, ScrollDelta, ScrollEvent, ScrollHandle, ScrollSource, SharedString,
    StatefulInteractiveElement, Styled, StyledText, TestAppContext, TouchPhase, VisualTestContext,
    Window, WindowAppearance, div, point, px,
};
use nmd_ui::{HorizontalScrollArea, ScrollArea, Scrollbar};

struct AutoHideScrollbarTestView {
    scroll_handle: ScrollHandle,
}

struct NarrowScrollbarTestView {
    scroll_handle: ScrollHandle,
    height_px: f32,
}

impl Render for NarrowScrollbarTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .w(px(200.0))
            .h(px(self.height_px))
            .child(
                div()
                    .id("narrow-scroll-area")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(div().w_full().h(px(400.0))),
            )
            .child(Scrollbar::vertical(self.scroll_handle.clone()))
    }
}

#[gpui::test]
fn scrollbar_handles_zero_and_narrow_track_bounds_without_panicking(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let (view, visual_cx) = cx.add_window_view(|_window, _cx| NarrowScrollbarTestView {
        scroll_handle: ScrollHandle::new(),
        height_px: 0.0,
    });

    // Zero-height overflowing container previously panicked with clamp(28.0, 1.0).
    visual_cx.run_until_parked();

    // Narrow track shorter than MIN_THUMB_LENGTH + insets (36px) must also render safely.
    view.update(visual_cx, |this, cx| {
        this.height_px = 20.0;
        cx.notify();
    });
    visual_cx.run_until_parked();
}

impl Render for AutoHideScrollbarTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id("auto-hide-scroll-area")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(div().w_full().h(px(1600.0))),
            )
            .child(
                Scrollbar::vertical(self.scroll_handle.clone())
                    .auto_hide(Scrollbar::DEFAULT_AUTO_HIDE_DELAY),
            )
    }
}

#[gpui::test]
fn auto_hide_scrollbar_fades_on_scroll_and_hover_with_timeout(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let (_view, visual_cx) = cx.add_window_view(|_window, _cx| AutoHideScrollbarTestView {
        scroll_handle: ScrollHandle::new(),
    });
    visual_cx.run_until_parked();
    let viewport = visual_cx.update(|window, _| window.viewport_size());

    let thumb_alpha = |vcx: &mut VisualTestContext| -> Option<f32> {
        vcx.update(|window, _| {
            let scale = window.scale_factor();
            let expected_width = 6.0 * scale;
            let min_right = (f32::from(viewport.width) - 6.0) * scale;

            window
                .painted_quads()
                .iter()
                .find(|q| {
                    (q.bounds.size.width.0 - expected_width).abs() < 1.0
                        && q.bounds.right().0 >= min_right
                })
                .and_then(|q| q.background.as_solid().map(|color| color.a))
        })
    };

    let advance_frames = |vcx: &mut VisualTestContext, count: usize, step_ms: u64| {
        for _ in 0..count {
            vcx.background_executor
                .advance_clock(Duration::from_millis(step_ms));
            let _ = vcx.update(|window, cx| window.simulate_next_frame(cx));
            vcx.run_until_parked();
        }
    };

    // Hidden by default with zero idle frames.
    assert_eq!(thumb_alpha(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // Wheel scrolling fades the scrollbar in smoothly to full idle alpha.
    visual_cx.simulate_event(ScrollEvent {
        position: point(px(120.0), px(120.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();
    advance_frames(visual_cx, 1, 50);
    let mid_fade_in = thumb_alpha(visual_cx).expect("scrollbar should fade in after scroll");
    advance_frames(visual_cx, 4, 50);

    let settled_scroll_alpha = thumb_alpha(visual_cx).expect("scrollbar settled visible");
    assert!(
        mid_fade_in > 0.0 && mid_fade_in < settled_scroll_alpha,
        "scrollbar should ramp up smoothly during fade-in ({mid_fade_in} vs {settled_scroll_alpha})"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // Still visible before 2s timeout, then smoothly fades out once 2s elapses.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1500));
    visual_cx.run_until_parked();
    assert_eq!(thumb_alpha(visual_cx), Some(settled_scroll_alpha));
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(300));
    visual_cx.run_until_parked();

    // Even mid-fade, pacing uses a single deduplicated timer instead of busy-waiting on_next_frame.
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
    advance_frames(visual_cx, 1, 70);
    let mid_fade_out = thumb_alpha(visual_cx).expect("scrollbar should still be fading out");
    assert!(
        mid_fade_out > 0.0 && mid_fade_out < settled_scroll_alpha,
        "scrollbar should fade out smoothly ({mid_fade_out} vs {settled_scroll_alpha})"
    );
    advance_frames(visual_cx, 6, 70);

    assert_eq!(
        thumb_alpha(visual_cx),
        None,
        "scrollbar must hide completely after fade-out finishes"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // Hovering the right-edge track reveals the scrollbar and keeps it visible beyond 2s.
    let track_pos = point(viewport.width - px(5.0), px(120.0));
    visual_cx.simulate_mouse_move(track_pos, None, Modifiers::none());
    visual_cx.run_until_parked();
    advance_frames(visual_cx, 5, 45);
    let hover_alpha = thumb_alpha(visual_cx).expect("scrollbar visible while hovered");
    assert!(hover_alpha >= settled_scroll_alpha);
    visual_cx
        .background_executor
        .advance_clock(Duration::from_secs(3));
    visual_cx.run_until_parked();

    assert_eq!(
        thumb_alpha(visual_cx),
        Some(hover_alpha),
        "scrollbar must stay visible while hovered"
    );

    // Leaving the window starts the 2s auto-hide timeout and fades out cleanly.
    visual_cx.simulate_event(MouseExitEvent {
        position: point(viewport.width + px(10.0), px(120.0)),
        modifiers: Modifiers::default(),
        pressed_button: None,
    });

    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(2100));
    visual_cx.run_until_parked();
    advance_frames(visual_cx, 8, 60);
    assert_eq!(thumb_alpha(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
}

struct ScrollOnlyScrollbarTestView {
    scroll_handle: ScrollHandle,
}

impl Render for ScrollOnlyScrollbarTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id("scroll-only-area")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(div().w_full().h(px(1600.0))),
            )
            .child(
                Scrollbar::vertical(self.scroll_handle.clone())
                    .thumb_edge_inset(px(1.0))
                    .auto_hide(Duration::from_secs(1))
                    .reveal_on_hover(false),
            )
    }
}

#[gpui::test]
fn scroll_only_scrollbar_respects_edge_inset_ignores_hidden_hover_and_holds_hover_while_visible(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let (view, visual_cx) = cx.add_window_view(|_window, _cx| ScrollOnlyScrollbarTestView {
        scroll_handle: ScrollHandle::new(),
    });
    visual_cx.run_until_parked();
    let viewport = visual_cx.update(|window, _| window.viewport_size());

    let thumb_quad = |vcx: &mut VisualTestContext| -> Option<(f32, f32, f32)> {
        vcx.update(|window, _| {
            let scale = window.scale_factor();
            let expected_width = 6.0 * scale;
            let min_right = (f32::from(viewport.width) - 4.0) * scale;

            window
                .painted_quads()
                .iter()
                .find(|q| {
                    (q.bounds.size.width.0 - expected_width).abs() < 1.0
                        && q.bounds.right().0 >= min_right
                })
                .and_then(|q| {
                    q.background
                        .as_solid()
                        .map(|color| (q.bounds.left().0, q.bounds.right().0, color.a))
                })
        })
    };

    let advance_frames = |vcx: &mut VisualTestContext, count: usize, step_ms: u64| {
        for _ in 0..count {
            vcx.background_executor
                .advance_clock(Duration::from_millis(step_ms));
            let _ = vcx.update(|window, cx| window.simulate_next_frame(cx));
            vcx.run_until_parked();
        }
    };

    // 1. Hidden at rest with zero idle frames.
    assert_eq!(thumb_quad(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // 2. Hovering or clicking the hidden right-edge track must neither reveal nor jump scroll.
    let track_pos = point(viewport.width - px(4.0), px(220.0));
    visual_cx.simulate_mouse_move(track_pos, None, Modifiers::none());
    visual_cx.run_until_parked();
    advance_frames(visual_cx, 4, 50);

    assert_eq!(
        thumb_quad(visual_cx),
        None,
        "hovering hidden track must not reveal scroll-only scrollbar"
    );

    visual_cx.simulate_click(track_pos, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |v, _| v.scroll_handle.offset().y),
        px(0.0),
        "clicking hidden track must not intercept clicks or jump scroll"
    );
    assert_eq!(thumb_quad(visual_cx), None);

    // 3. Wheel scrolling fades the thumb in smoothly at the 1px right edge inset.
    visual_cx.simulate_event(ScrollEvent {
        position: point(px(120.0), px(120.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();
    advance_frames(visual_cx, 1, 50);
    let (_, _, mid_fade_in) = thumb_quad(visual_cx).expect("thumb fades in after scroll");
    advance_frames(visual_cx, 4, 50);

    let (thumb_left, thumb_right, settled_alpha) =
        thumb_quad(visual_cx).expect("thumb settled visible");
    let scale = visual_cx.update(|window, _| window.scale_factor());

    assert!(
        mid_fade_in > 0.0 && mid_fade_in < settled_alpha,
        "thumb should ramp smoothly during fade-in ({mid_fade_in} vs {settled_alpha})"
    );
    assert!(
        (thumb_right - (f32::from(viewport.width) - 1.0) * scale).abs() < 1.0,
        "thumb right edge should respect 1px inset (got {thumb_right}, viewport={})",
        f32::from(viewport.width) * scale
    );
    assert!(
        (thumb_left - (f32::from(viewport.width) - 7.0) * scale).abs() < 1.0,
        "thumb left edge should match 1px inset + 6px width"
    );

    // 4. Hovering while already visible holds the thumb open beyond the 1s delay.
    visual_cx.simulate_mouse_move(track_pos, None, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1500));
    visual_cx.run_until_parked();
    let (_, _, hover_alpha) =
        thumb_quad(visual_cx).expect("hovering an already-visible thumb must hold it open");
    assert!(hover_alpha >= settled_alpha);

    // 5. Leaving the track starts the 1s timeout, then smoothly fades out to hidden.
    visual_cx.simulate_mouse_move(point(px(80.0), px(120.0)), None, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(750));
    visual_cx.run_until_parked();
    assert!(
        thumb_quad(visual_cx).is_some(),
        "thumb should stay visible before 1s inactivity timeout expires"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(350));
    visual_cx.run_until_parked();
    advance_frames(visual_cx, 1, 70);
    let (_, _, mid_fade_out) = thumb_quad(visual_cx).expect("thumb should still be fading out");
    assert!(
        mid_fade_out > 0.0 && mid_fade_out < settled_alpha,
        "thumb should fade out smoothly ({mid_fade_out} vs {settled_alpha})"
    );

    advance_frames(visual_cx, 6, 70);
    assert_eq!(thumb_quad(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // 6. Once hidden again, sweeping across the track does not pop the scrollbar back in.
    visual_cx.simulate_mouse_move(track_pos, None, Modifiers::none());
    visual_cx.run_until_parked();
    advance_frames(visual_cx, 3, 50);
    assert_eq!(thumb_quad(visual_cx), None);
}

#[gpui::test]
fn horizontal_scroll_area_supports_scrollbar_drag_track_click_and_shift_wheel(
    cx: &mut TestAppContext,
) {
    struct HorizontalHost {
        wide_handle: ScrollHandle,
        fit_handle: ScrollHandle,
        render_count: Cell<usize>,
    }

    impl Render for HorizontalHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.render_count.set(self.render_count.get() + 1);

            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .w(px(300.0))
                .child(
                    HorizontalScrollArea::new("test-wide-hscroll")
                        .handle(self.wide_handle.clone())
                        .debug_selector(|| "test-wide-hscroll".to_string())
                        .child(div().w(px(800.0)).h(px(48.0)).child("wide content")),
                )
                .child(
                    HorizontalScrollArea::new("test-fit-hscroll")
                        .handle(self.fit_handle.clone())
                        .debug_selector(|| "test-fit-hscroll".to_string())
                        .child(div().w(px(180.0)).h(px(48.0)).child("fit content")),
                )
        }
    }

    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let wide_handle = ScrollHandle::new();
    let fit_handle = ScrollHandle::new();

    let (view, visual_cx) = cx.add_window_view(|_window, _cx| HorizontalHost {
        wide_handle: wide_handle.clone(),
        fit_handle: fit_handle.clone(),
        render_count: Cell::new(0),
    });
    visual_cx.run_until_parked();

    let max_x = f32::from(wide_handle.max_offset().x);
    assert!(
        max_x >= 490.0,
        "800px content inside 300px viewport should overflow horizontally by ~500px, got {max_x}"
    );
    assert!(
        f32::from(fit_handle.max_offset().x) <= 0.5,
        "180px content inside 300px viewport must not overflow horizontally"
    );

    let wide_bounds = visual_cx
        .debug_bounds("test-wide-hscroll")
        .expect("wide HorizontalScrollArea bounds");
    let fit_bounds = visual_cx
        .debug_bounds("test-fit-hscroll")
        .expect("fit HorizontalScrollArea bounds");
    assert!(
        f32::from(wide_bounds.size.height) > f32::from(fit_bounds.size.height),
        "overflowing HorizontalScrollArea should reserve bottom scrollbar track height while non-overflowing stays compact"
    );

    // Steady-state idle frames must not keep redrawing.
    let settled_renders = view.read_with(visual_cx, |h, _| h.render_count.get());
    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |h, _| h.render_count.get()),
        settled_renders,
        "settled HorizontalScrollArea must incur zero idle redraws"
    );

    // 1. Clicking near the right side of the horizontal scrollbar track scrolls right.
    let track_y = wide_bounds.bottom() - px(6.0);
    let track_right = point(wide_bounds.right() - px(16.0), track_y);
    visual_cx.simulate_mouse_down(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    let after_right_click_x = -f32::from(wide_handle.offset().x);
    assert!(
        after_right_click_x > max_x * 0.6,
        "clicking right end of horizontal scrollbar track must scroll right, got {after_right_click_x} / {max_x}"
    );

    // 2. Dragging the thumb leftwards scrolls back toward the left edge.
    let drag_start = point(wide_bounds.right() - px(24.0), track_y);
    let drag_end = point(wide_bounds.left() + px(16.0), track_y);
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    let after_drag_left_x = -f32::from(wide_handle.offset().x);
    assert!(
        after_drag_left_x <= 24.0,
        "dragging horizontal thumb back to left should return near 0, got {after_drag_left_x}"
    );

    // 3. Shift + vertical wheel scrolls horizontally when OS reports vertical delta only.
    visual_cx.simulate_event(ScrollEvent {
        position: wide_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::none()
        },
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();
    let after_shift_wheel_x = -f32::from(wide_handle.offset().x);
    assert!(
        after_shift_wheel_x >= 100.0,
        "Shift + vertical wheel must scroll horizontally, got {after_shift_wheel_x}"
    );
}

#[gpui::test]
fn horizontal_scroll_area_measures_nowrap_text_overflow_and_preserves_wrapping_min_width(
    cx: &mut TestAppContext,
) {
    struct LayoutModesHost {
        wide_code_handle: ScrollHandle,
        short_code_handle: ScrollHandle,
        table_handle: ScrollHandle,
        wide_code: SharedString,
        long_cell: SharedString,
    }

    impl Render for LayoutModesHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .w(px(300.0))
                .child(
                    HorizontalScrollArea::new("test-wide-code-hscroll")
                        .handle(self.wide_code_handle.clone())
                        .debug_selector(|| "test-wide-code-hscroll".to_string())
                        .child(
                            div()
                                .min_w_full()
                                .whitespace_nowrap()
                                .px(px(12.0))
                                .py(px(10.0))
                                .child(StyledText::new(self.wide_code.clone())),
                        ),
                )
                .child(
                    HorizontalScrollArea::new("test-short-code-hscroll")
                        .handle(self.short_code_handle.clone())
                        .debug_selector(|| "test-short-code-hscroll".to_string())
                        .child(
                            div()
                                .min_w_full()
                                .whitespace_nowrap()
                                .px(px(12.0))
                                .py(px(10.0))
                                .child(StyledText::new("short")),
                        ),
                )
                .child(
                    HorizontalScrollArea::new("test-table-min-w-hscroll")
                        .handle(self.table_handle.clone())
                        .debug_selector(|| "test-table-min-w-hscroll".to_string())
                        .child(
                            div().flex().flex_col().w_full().min_w(px(500.0)).child(
                                div()
                                    .w_full()
                                    .child(StyledText::new(self.long_cell.clone())),
                            ),
                        ),
                )
        }
    }

    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let wide_code_handle = ScrollHandle::new();
    let short_code_handle = ScrollHandle::new();
    let table_handle = ScrollHandle::new();
    let wide_code = SharedString::from("0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_".repeat(8));
    let long_cell = SharedString::from(
        "wrapping table cell text that must stay within min_w instead of expanding to max-content "
            .repeat(6),
    );

    let (_view, visual_cx) = cx.add_window_view(|_window, _cx| LayoutModesHost {
        wide_code_handle: wide_code_handle.clone(),
        short_code_handle: short_code_handle.clone(),
        table_handle: table_handle.clone(),
        wide_code,
        long_cell,
    });
    visual_cx.run_until_parked();

    let code_max_x = f32::from(wide_code_handle.max_offset().x);
    let short_max_x = f32::from(short_code_handle.max_offset().x);
    let table_max_x = f32::from(table_handle.max_offset().x);

    assert!(
        code_max_x > 200.0,
        "wide nowrap code block must report horizontal overflow, got max_offset.x = {code_max_x}"
    );
    assert!(
        short_max_x <= 0.5,
        "short nowrap code block must not overflow horizontally, got max_offset.x = {short_max_x}"
    );
    assert!(
        (190.0..=210.0).contains(&table_max_x),
        "table with w_full().min_w(500) inside 300px viewport must overflow by ~200px without expanding to max-content, got {table_max_x}"
    );

    let wide_code_bounds = visual_cx
        .debug_bounds("test-wide-code-hscroll")
        .expect("wide code HorizontalScrollArea bounds");
    let short_code_bounds = visual_cx
        .debug_bounds("test-short-code-hscroll")
        .expect("short code HorizontalScrollArea bounds");

    assert!(
        f32::from(wide_code_bounds.size.height) > f32::from(short_code_bounds.size.height) + 6.0,
        "overflowing code block must reserve bottom scrollbar track height (wide={} vs short={})",
        f32::from(wide_code_bounds.size.height),
        f32::from(short_code_bounds.size.height)
    );

    let track_right = point(
        wide_code_bounds.right() - px(16.0),
        wide_code_bounds.bottom() - px(6.0),
    );
    visual_cx.simulate_mouse_down(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        -f32::from(wide_code_handle.offset().x) > code_max_x * 0.5,
        "clicking code block horizontal scrollbar track must scroll right"
    );
}

#[gpui::test]
fn scroll_area_keyed_auto_height_clamps_to_max_h_scrolls_and_avoids_idle_redraws(
    cx: &mut TestAppContext,
) {
    struct VerticalScrollHost {
        overflow_handle: ScrollHandle,
        fit_handle: ScrollHandle,
        render_count: Cell<usize>,
    }

    impl Render for VerticalScrollHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.render_count.set(self.render_count.get() + 1);

            let overflow_rows = (0..10).map(|idx| {
                div()
                    .w_full()
                    .h(px(30.0))
                    .flex_shrink_0()
                    .child(format!("overflow row {idx}"))
            });

            let keyed_rows = (0..8).map(|idx| {
                div()
                    .w_full()
                    .h(px(30.0))
                    .flex_shrink_0()
                    .child(format!("keyed row {idx}"))
            });

            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .w(px(300.0))
                .child(
                    ScrollArea::keyed("test-vscroll-overflow")
                        .handle(self.overflow_handle.clone())
                        .debug_selector(|| "test-vscroll-overflow".to_string())
                        .max_h(px(120.0))
                        .p(px(8.0))
                        .children(overflow_rows),
                )
                .child(
                    ScrollArea::keyed("test-vscroll-fit")
                        .handle(self.fit_handle.clone())
                        .debug_selector(|| "test-vscroll-fit".to_string())
                        .max_h(px(120.0))
                        .p(px(8.0))
                        .child(div().w_full().h(px(30.0)).child("single row")),
                )
                .child(
                    ScrollArea::keyed("test-vscroll-keyed-only")
                        .debug_selector(|| "test-vscroll-keyed-only".to_string())
                        .max_h(px(100.0))
                        .children(keyed_rows),
                )
        }
    }

    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let overflow_handle = ScrollHandle::new();
    let fit_handle = ScrollHandle::new();

    let (view, visual_cx) = cx.add_window_view(|_window, _cx| VerticalScrollHost {
        overflow_handle: overflow_handle.clone(),
        fit_handle: fit_handle.clone(),
        render_count: Cell::new(0),
    });
    visual_cx.run_until_parked();

    let overflow_bounds = visual_cx
        .debug_bounds("test-vscroll-overflow")
        .expect("overflowing keyed ScrollArea bounds");
    let fit_bounds = visual_cx
        .debug_bounds("test-vscroll-fit")
        .expect("fitting keyed ScrollArea bounds");
    let keyed_only_bounds = visual_cx
        .debug_bounds("test-vscroll-keyed-only")
        .expect("internal-handle keyed ScrollArea bounds");

    assert!(
        (f32::from(overflow_bounds.size.height) - 120.0).abs() <= 1.0,
        "overflowing ScrollArea::keyed must clamp to max_h(120), got {}",
        f32::from(overflow_bounds.size.height)
    );
    assert!(
        (40.0..=56.0).contains(&f32::from(fit_bounds.size.height)),
        "fitting ScrollArea::keyed must size to natural content height (~46px) without collapsing or stretching, got {}",
        f32::from(fit_bounds.size.height)
    );
    assert!(
        (f32::from(keyed_only_bounds.size.height) - 100.0).abs() <= 1.0,
        "internal-handle ScrollArea::keyed must clamp to max_h(100), got {}",
        f32::from(keyed_only_bounds.size.height)
    );

    let max_y = f32::from(overflow_handle.max_offset().y);
    assert!(
        max_y >= 180.0,
        "10x30px rows in 120px ScrollArea::keyed must report vertical overflow, got max_offset.y = {max_y}"
    );
    assert!(
        f32::from(fit_handle.max_offset().y) <= 0.5,
        "fitting ScrollArea::keyed must not overflow vertically, got max_offset.y = {}",
        f32::from(fit_handle.max_offset().y)
    );

    let settled_renders = view.read_with(visual_cx, |v, _| v.render_count.get());
    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |v, _| v.render_count.get()),
        settled_renders,
        "settled ScrollArea::keyed instances must incur zero idle redraws"
    );

    // Clicking the bottom of the vertical scrollbar track must scroll down independently.
    let track_bottom = point(
        overflow_bounds.right() - px(6.0),
        overflow_bounds.bottom() - px(12.0),
    );
    visual_cx.simulate_mouse_down(track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let scrolled_y = -f32::from(overflow_handle.offset().y);
    assert!(
        scrolled_y > max_y * 0.5,
        "clicking vertical scrollbar track must scroll down (offset={scrolled_y}, max={max_y})"
    );
    assert!(
        f32::from(fit_handle.offset().y).abs() <= 0.5,
        "scrolling one ScrollArea::keyed must not affect sibling instances"
    );

    // Clicking the internal-handle sibling's vertical track must run cleanly without redraw churn.
    let keyed_track_bottom = point(
        keyed_only_bounds.right() - px(6.0),
        keyed_only_bounds.bottom() - px(12.0),
    );
    visual_cx.simulate_mouse_down(keyed_track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(keyed_track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    let after_interact = view.read_with(visual_cx, |v, _| v.render_count.get());
    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |v, _| v.render_count.get()),
        after_interact,
        "ScrollArea::keyed must settle with zero extra redraws after scrollbar interaction"
    );
}
