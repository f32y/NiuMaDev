use std::cell::Cell;
use std::time::Duration;

use gpui::{
    Context, InteractiveElement, IntoElement, Modifiers, MouseButton, MouseExitEvent,
    ParentElement, Pixels, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    StyledText, TestAppContext, VisualTestContext, Window, div, point, px,
};
use nmd_ui::{
    ContextMenu, ContextMenuItem, HorizontalScrollArea, HoverPopoverFrame, ModalDialog, ScrollArea,
    Scrollbar, Select, SelectOption, StyledExt, v_flex, v_stack,
};

use super::common::{
    advance_clock, assert_idle_frames, click_point, drag_points, init_light_view,
    init_light_window, mouse_move, require_bounds, scroll_wheel, settle_frames,
};

struct VerticalScrollbarTestView {
    id: &'static str,
    scroll_handle: ScrollHandle,
    edge_inset: Option<Pixels>,
    delay: Duration,
    reveal_on_hover: bool,
}

impl Render for VerticalScrollbarTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let mut bar = Scrollbar::vertical(self.scroll_handle.clone())
            .auto_hide(self.delay)
            .reveal_on_hover(self.reveal_on_hover);

        if let Some(inset) = self.edge_inset {
            bar = bar.thumb_edge_inset(inset);
        }

        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id(self.id)
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(div().w_full().h(px(1600.0))),
            )
            .child(bar)
    }
}

fn find_thumb_quad(
    visual_cx: &mut VisualTestContext,
    viewport_width: Pixels,
    right_margin: f32,
) -> Option<(f32, f32, f32)> {
    visual_cx.update(|window, _| {
        let scale = window.scale_factor();
        let expected_width = 6.0 * scale;
        let min_right = (f32::from(viewport_width) - right_margin) * scale;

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
    // Zero-height overflowing container previously panicked with clamp(28.0, 1.0).
    let (view, visual_cx) = init_light_view(cx, |_window, _cx| NarrowScrollbarTestView {
        scroll_handle: ScrollHandle::new(),
        height_px: 0.0,
    });

    // Narrow track shorter than MIN_THUMB_LENGTH + insets (36px) must also render safely.
    view.update(visual_cx, |this, cx| {
        this.height_px = 20.0;
        cx.notify();
    });
    visual_cx.run_until_parked();
}

#[gpui::test]
fn auto_hide_scrollbar_fades_on_scroll_and_hover_with_timeout(cx: &mut TestAppContext) {
    let (_view, visual_cx) = init_light_view(cx, |_window, _cx| VerticalScrollbarTestView {
        id: "auto-hide-scroll-area",
        scroll_handle: ScrollHandle::new(),
        edge_inset: None,
        delay: Scrollbar::DEFAULT_AUTO_HIDE_DELAY,
        reveal_on_hover: true,
    });
    let viewport = visual_cx.update(|window, _| window.viewport_size());
    let thumb_alpha = |vcx: &mut VisualTestContext| {
        find_thumb_quad(vcx, viewport.width, 6.0).map(|(_, _, alpha)| alpha)
    };

    // Hidden by default with zero idle frames.
    assert_eq!(thumb_alpha(visual_cx), None);
    assert_idle_frames(visual_cx, "hidden scrollbar must not schedule idle frames");

    // Wheel scrolling fades the scrollbar in smoothly to full idle alpha.
    scroll_wheel(
        visual_cx,
        point(px(120.0), px(120.0)),
        point(px(0.0), px(-120.0)),
        Modifiers::default(),
    );

    settle_frames(visual_cx, 50, 1);
    let mid_fade_in = thumb_alpha(visual_cx).expect("scrollbar should fade in after scroll");
    settle_frames(visual_cx, 50, 4);

    let settled_scroll_alpha = thumb_alpha(visual_cx).expect("scrollbar settled visible");
    assert!(
        mid_fade_in > 0.0 && mid_fade_in < settled_scroll_alpha,
        "scrollbar should ramp up smoothly during fade-in ({mid_fade_in} vs {settled_scroll_alpha})"
    );
    assert_idle_frames(visual_cx, "settled visible scrollbar must be idle");

    // Still visible before 2s timeout, then smoothly fades out once 2s elapses.
    advance_clock(visual_cx, Duration::from_millis(1500));
    assert_eq!(thumb_alpha(visual_cx), Some(settled_scroll_alpha));
    advance_clock(visual_cx, Duration::from_millis(300));

    // Even mid-fade, pacing uses a single deduplicated timer instead of busy-waiting on_next_frame.
    assert_idle_frames(visual_cx, "waiting fade timer must not busy-wait frames");
    settle_frames(visual_cx, 70, 1);
    let mid_fade_out = thumb_alpha(visual_cx).expect("scrollbar should still be fading out");
    assert!(
        mid_fade_out > 0.0 && mid_fade_out < settled_scroll_alpha,
        "scrollbar should fade out smoothly ({mid_fade_out} vs {settled_scroll_alpha})"
    );
    settle_frames(visual_cx, 70, 6);

    assert_eq!(
        thumb_alpha(visual_cx),
        None,
        "scrollbar must hide completely after fade-out finishes"
    );

    assert_idle_frames(visual_cx, "hidden scrollbar after fade-out must be idle");

    // Hovering the right-edge track reveals the scrollbar and keeps it visible beyond 2s.
    let track_pos = point(viewport.width - px(5.0), px(120.0));
    mouse_move(visual_cx, track_pos);
    settle_frames(visual_cx, 45, 5);
    let hover_alpha = thumb_alpha(visual_cx).expect("scrollbar visible while hovered");
    assert!(hover_alpha >= settled_scroll_alpha);
    advance_clock(visual_cx, Duration::from_secs(3));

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
    advance_clock(visual_cx, Duration::from_millis(2100));
    settle_frames(visual_cx, 60, 8);
    assert_eq!(thumb_alpha(visual_cx), None);
    assert_idle_frames(
        visual_cx,
        "scrollbar after mouse exit fade-out must be idle",
    );
}

#[gpui::test]
fn scroll_only_scrollbar_respects_edge_inset_ignores_hidden_hover_and_holds_hover_while_visible(
    cx: &mut TestAppContext,
) {
    let (view, visual_cx) = init_light_view(cx, |_window, _cx| VerticalScrollbarTestView {
        id: "scroll-only-area",
        scroll_handle: ScrollHandle::new(),
        edge_inset: Some(px(1.0)),
        delay: Duration::from_secs(1),
        reveal_on_hover: false,
    });
    let viewport = visual_cx.update(|window, _| window.viewport_size());
    let thumb_quad = |vcx: &mut VisualTestContext| find_thumb_quad(vcx, viewport.width, 4.0);

    // 1. Hidden at rest with zero idle frames.
    assert_eq!(thumb_quad(visual_cx), None);
    assert_idle_frames(visual_cx, "hidden scroll-only scrollbar must be idle");

    // 2. Hovering or clicking the hidden right-edge track must neither reveal nor jump scroll.
    let track_pos = point(viewport.width - px(4.0), px(220.0));
    mouse_move(visual_cx, track_pos);
    settle_frames(visual_cx, 50, 4);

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
    scroll_wheel(
        visual_cx,
        point(px(120.0), px(120.0)),
        point(px(0.0), px(-120.0)),
        Modifiers::default(),
    );

    settle_frames(visual_cx, 50, 1);
    let (_, _, mid_fade_in) = thumb_quad(visual_cx).expect("thumb fades in after scroll");
    settle_frames(visual_cx, 50, 4);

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
    mouse_move(visual_cx, track_pos);
    advance_clock(visual_cx, Duration::from_millis(1500));
    let (_, _, hover_alpha) =
        thumb_quad(visual_cx).expect("hovering an already-visible thumb must hold it open");
    assert!(hover_alpha >= settled_alpha);

    // 5. Leaving the track starts the 1s timeout, then smoothly fades out to hidden.
    mouse_move(visual_cx, point(px(80.0), px(120.0)));
    advance_clock(visual_cx, Duration::from_millis(750));
    assert!(
        thumb_quad(visual_cx).is_some(),
        "thumb should stay visible before 1s inactivity timeout expires"
    );

    advance_clock(visual_cx, Duration::from_millis(350));
    settle_frames(visual_cx, 70, 1);
    let (_, _, mid_fade_out) = thumb_quad(visual_cx).expect("thumb should still be fading out");
    assert!(
        mid_fade_out > 0.0 && mid_fade_out < settled_alpha,
        "thumb should fade out smoothly ({mid_fade_out} vs {settled_alpha})"
    );

    settle_frames(visual_cx, 70, 6);
    assert_eq!(thumb_quad(visual_cx), None);
    assert_idle_frames(
        visual_cx,
        "hidden scroll-only scrollbar after fade-out must be idle",
    );

    // 6. Once hidden again, sweeping across the track does not pop the scrollbar back in.
    mouse_move(visual_cx, track_pos);
    settle_frames(visual_cx, 50, 3);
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

            v_stack(12.0)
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

    let wide_handle = ScrollHandle::new();
    let fit_handle = ScrollHandle::new();

    let (view, visual_cx) = init_light_view(cx, |_window, _cx| HorizontalHost {
        wide_handle: wide_handle.clone(),
        fit_handle: fit_handle.clone(),
        render_count: Cell::new(0),
    });

    let max_x = f32::from(wide_handle.max_offset().x);
    assert!(
        max_x >= 490.0,
        "800px content inside 300px viewport should overflow horizontally by ~500px, got {max_x}"
    );
    assert!(
        f32::from(fit_handle.max_offset().x) <= 0.5,
        "180px content inside 300px viewport must not overflow horizontally"
    );

    let wide_bounds = require_bounds(visual_cx, "test-wide-hscroll");
    let fit_bounds = require_bounds(visual_cx, "test-fit-hscroll");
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

    click_point(
        visual_cx,
        point(wide_bounds.right() - px(16.0), track_y),
        MouseButton::Left,
    );

    let after_right_click_x = -f32::from(wide_handle.offset().x);
    assert!(
        after_right_click_x > max_x * 0.6,
        "clicking right end of horizontal scrollbar track must scroll right, got {after_right_click_x} / {max_x}"
    );

    // 2. Dragging the thumb leftwards scrolls back toward the left edge.
    drag_points(
        visual_cx,
        point(wide_bounds.right() - px(24.0), track_y),
        point(wide_bounds.left() + px(16.0), track_y),
    );

    let after_drag_left_x = -f32::from(wide_handle.offset().x);
    assert!(
        after_drag_left_x <= 24.0,
        "dragging horizontal thumb back to left should return near 0, got {after_drag_left_x}"
    );

    // 3. Shift + vertical wheel scrolls horizontally when OS reports vertical delta only.
    scroll_wheel(
        visual_cx,
        wide_bounds.center(),
        point(px(0.0), px(-120.0)),
        Modifiers {
            shift: true,
            ..Modifiers::none()
        },
    );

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
            v_stack(12.0)
                .w(px(300.0))
                .child(
                    HorizontalScrollArea::new("test-wide-code-hscroll")
                        .handle(self.wide_code_handle.clone())
                        .debug_selector(|| "test-wide-code-hscroll".to_string())
                        .child(
                            div()
                                .min_w_full()
                                .whitespace_nowrap()
                                .pad_xy(12.0, 10.0)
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
                                .pad_xy(12.0, 10.0)
                                .child(StyledText::new("short")),
                        ),
                )
                .child(
                    HorizontalScrollArea::new("test-table-min-w-hscroll")
                        .handle(self.table_handle.clone())
                        .debug_selector(|| "test-table-min-w-hscroll".to_string())
                        .child(
                            v_flex().w_full().min_w(px(500.0)).child(
                                div()
                                    .w_full()
                                    .child(StyledText::new(self.long_cell.clone())),
                            ),
                        ),
                )
        }
    }

    let wide_code_handle = ScrollHandle::new();
    let short_code_handle = ScrollHandle::new();
    let table_handle = ScrollHandle::new();
    let wide_code = SharedString::from("0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_".repeat(8));
    let long_cell = SharedString::from(
        "wrapping table cell text that must stay within min_w instead of expanding to max-content "
            .repeat(6),
    );

    let (_view, visual_cx) = init_light_view(cx, |_window, _cx| LayoutModesHost {
        wide_code_handle: wide_code_handle.clone(),
        short_code_handle: short_code_handle.clone(),
        table_handle: table_handle.clone(),
        wide_code,
        long_cell,
    });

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

    let wide_code_bounds = require_bounds(visual_cx, "test-wide-code-hscroll");
    let short_code_bounds = require_bounds(visual_cx, "test-short-code-hscroll");

    assert!(
        f32::from(wide_code_bounds.size.height) > f32::from(short_code_bounds.size.height) + 6.0,
        "overflowing code block must reserve bottom scrollbar track height (wide={} vs short={})",
        f32::from(wide_code_bounds.size.height),
        f32::from(short_code_bounds.size.height)
    );

    click_point(
        visual_cx,
        point(
            wide_code_bounds.right() - px(16.0),
            wide_code_bounds.bottom() - px(6.0),
        ),
        MouseButton::Left,
    );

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

            let make_rows = |prefix: &'static str, count: usize| {
                (0..count).map(move |idx| {
                    div()
                        .w_full()
                        .h(px(30.0))
                        .flex_shrink_0()
                        .child(format!("{prefix} row {idx}"))
                })
            };

            v_stack(12.0)
                .w(px(300.0))
                .child(
                    ScrollArea::bounded("test-vscroll-overflow", px(120.0))
                        .handle(self.overflow_handle.clone())
                        .debug_selector(|| "test-vscroll-overflow".to_string())
                        .p(px(8.0))
                        .children(make_rows("overflow", 10)),
                )
                .child(
                    ScrollArea::bounded("test-vscroll-fit", px(120.0))
                        .handle(self.fit_handle.clone())
                        .debug_selector(|| "test-vscroll-fit".to_string())
                        .p(px(8.0))
                        .child(div().w_full().h(px(30.0)).child("single row")),
                )
                .child(
                    ScrollArea::bounded("test-vscroll-keyed-only", px(100.0))
                        .debug_selector(|| "test-vscroll-keyed-only".to_string())
                        .children(make_rows("keyed", 8)),
                )
        }
    }

    let overflow_handle = ScrollHandle::new();
    let fit_handle = ScrollHandle::new();

    let (view, visual_cx) = init_light_view(cx, |_window, _cx| VerticalScrollHost {
        overflow_handle: overflow_handle.clone(),
        fit_handle: fit_handle.clone(),
        render_count: Cell::new(0),
    });

    let overflow_bounds = require_bounds(visual_cx, "test-vscroll-overflow");
    let fit_bounds = require_bounds(visual_cx, "test-vscroll-fit");
    let keyed_only_bounds = require_bounds(visual_cx, "test-vscroll-keyed-only");

    assert!(
        (f32::from(overflow_bounds.size.height) - 120.0).abs() <= 1.0,
        "overflowing ScrollArea::bounded must clamp to max_h(120), got {}",
        f32::from(overflow_bounds.size.height)
    );
    assert!(
        (40.0..=56.0).contains(&f32::from(fit_bounds.size.height)),
        "fitting ScrollArea::bounded must size to natural content height (~46px) without collapsing or stretching, got {}",
        f32::from(fit_bounds.size.height)
    );
    assert!(
        (f32::from(keyed_only_bounds.size.height) - 100.0).abs() <= 1.0,
        "internal-handle ScrollArea::bounded must clamp to max_h(100), got {}",
        f32::from(keyed_only_bounds.size.height)
    );

    let max_y = f32::from(overflow_handle.max_offset().y);
    assert!(
        max_y >= 180.0,
        "10x30px rows in 120px ScrollArea::bounded must report vertical overflow, got max_offset.y = {max_y}"
    );
    assert!(
        f32::from(fit_handle.max_offset().y) <= 0.5,
        "fitting ScrollArea::bounded must not overflow vertically, got max_offset.y = {}",
        f32::from(fit_handle.max_offset().y)
    );

    let settled_renders = view.read_with(visual_cx, |v, _| v.render_count.get());
    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |v, _| v.render_count.get()),
        settled_renders,
        "settled ScrollArea::bounded instances must incur zero idle redraws"
    );

    // Clicking the bottom of the vertical scrollbar track must scroll down independently.
    click_point(
        visual_cx,
        point(
            overflow_bounds.right() - px(6.0),
            overflow_bounds.bottom() - px(12.0),
        ),
        MouseButton::Left,
    );

    let scrolled_y = -f32::from(overflow_handle.offset().y);
    assert!(
        scrolled_y > max_y * 0.5,
        "clicking vertical scrollbar track must scroll down (offset={scrolled_y}, max={max_y})"
    );
    assert!(
        f32::from(fit_handle.offset().y).abs() <= 0.5,
        "scrolling one ScrollArea::bounded must not affect sibling instances"
    );

    // Clicking the internal-handle sibling's vertical track must run cleanly without redraw churn.
    click_point(
        visual_cx,
        point(
            keyed_only_bounds.right() - px(6.0),
            keyed_only_bounds.bottom() - px(12.0),
        ),
        MouseButton::Left,
    );

    let after_interact = view.read_with(visual_cx, |v, _| v.render_count.get());
    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |v, _| v.render_count.get()),
        after_interact,
        "ScrollArea::bounded must settle with zero extra redraws after scrollbar interaction"
    );
}

#[gpui::test]
fn scroll_area_fill_works_in_v_flex_and_block_parents_with_default_auto_hide(
    cx: &mut TestAppContext,
) {
    struct FillHost {
        flex_handle: ScrollHandle,
        block_handle: ScrollHandle,
    }

    impl Render for FillHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let make_rows = |prefix: &'static str| {
                (0..20).map(move |idx| {
                    div()
                        .w_full()
                        .h(px(30.0))
                        .flex_shrink_0()
                        .child(format!("{prefix} {idx}"))
                })
            };

            div()
                .flex()
                .gap(px(12.0))
                .size_full()
                .child(
                    v_flex()
                        .w(px(220.0))
                        .h(px(300.0))
                        .child(div().h(px(50.0)).flex_shrink_0().child("header"))
                        .child(div().h(px(40.0)).flex_shrink_0().child("tabs"))
                        .child(
                            ScrollArea::fill("test-fill-in-vflex")
                                .handle(self.flex_handle.clone())
                                .debug_selector(|| "test-fill-in-vflex".to_string())
                                .children(make_rows("flex")),
                        ),
                )
                .child(
                    div().w(px(220.0)).h(px(200.0)).child(
                        ScrollArea::fill("test-fill-in-block")
                            .handle(self.block_handle.clone())
                            .debug_selector(|| "test-fill-in-block".to_string())
                            .children(make_rows("block")),
                    ),
                )
        }
    }

    let flex_handle = ScrollHandle::new();
    let block_handle = ScrollHandle::new();
    let (_window, mut visual_cx) = init_light_window(cx, 500.0, 360.0, |_window, _cx| FillHost {
        flex_handle: flex_handle.clone(),
        block_handle: block_handle.clone(),
    });

    let flex_bounds = require_bounds(&mut visual_cx, "test-fill-in-vflex");
    let block_bounds = require_bounds(&mut visual_cx, "test-fill-in-block");

    assert!(
        (f32::from(flex_bounds.size.height) - 210.0).abs() <= 1.0,
        "ScrollArea::fill inside 300px v_flex with 50px+40px siblings must fill remaining 210px, got {}",
        f32::from(flex_bounds.size.height)
    );
    assert!(
        (f32::from(block_bounds.size.height) - 200.0).abs() <= 1.0,
        "ScrollArea::fill inside 200px block div must fill 200px, got {}",
        f32::from(block_bounds.size.height)
    );
    assert!(
        f32::from(flex_handle.max_offset().y) >= 380.0,
        "20x30px rows in 210px ScrollArea::fill must report vertical overflow, got {}",
        f32::from(flex_handle.max_offset().y)
    );
    assert!(
        f32::from(block_handle.max_offset().y) >= 390.0,
        "20x30px rows in 200px ScrollArea::fill must report vertical overflow, got {}",
        f32::from(block_handle.max_offset().y)
    );

    // Default ScrollArea auto-hides at rest with zero idle frames.
    assert_eq!(
        find_thumb_quad(&mut visual_cx, flex_bounds.right(), 10.0),
        None
    );
    assert_idle_frames(&mut visual_cx, "ScrollArea::fill must be idle at rest");

    // Scrolling reveals the thumb smoothly, then hides again after DEFAULT_AUTO_HIDE_DELAY.
    scroll_wheel(
        &mut visual_cx,
        flex_bounds.center(),
        point(px(0.0), px(-120.0)),
        Modifiers::default(),
    );

    assert!(
        -f32::from(flex_handle.offset().y) > 0.0,
        "wheel scroll must move ScrollArea::fill offset"
    );
    settle_frames(&mut visual_cx, 50, 5);
    assert!(
        find_thumb_quad(&mut visual_cx, flex_bounds.right(), 10.0).is_some(),
        "ScrollArea scrollbar must fade in on scroll"
    );
    advance_clock(&mut visual_cx, Duration::from_millis(2100));
    settle_frames(&mut visual_cx, 70, 7);

    assert_eq!(
        find_thumb_quad(&mut visual_cx, flex_bounds.right(), 10.0),
        None,
        "ScrollArea scrollbar must fade out after inactivity timeout"
    );

    assert_idle_frames(&mut visual_cx, "ScrollArea must return to zero idle frames");
}

#[gpui::test]
fn modal_scrollable_body_and_hover_popover_clamp_and_scroll_overflow(cx: &mut TestAppContext) {
    struct ContainersHost {
        modal_handle: ScrollHandle,
        tall_modal: bool,
    }

    impl Render for ContainersHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let row_count = if self.tall_modal { 24 } else { 2 };

            let rows = (0..row_count).map(|idx| {
                div()
                    .w_full()
                    .h(px(30.0))
                    .flex_shrink_0()
                    .child(format!("field {idx}"))
            });

            let mut hover = HoverPopoverFrame::new("test-tall-hover", "test-tall-hover-body")
                .max_body_height(px(140.0))
                .header_left(div().child("Header"));

            for idx in 0..12 {
                hover = hover.child(
                    div()
                        .h(px(28.0))
                        .flex_shrink_0()
                        .child(format!("row {idx}")),
                );
            }

            div().size_full().child(hover).child(
                ModalDialog::new("test-scroll-modal")
                    .width(px(420.0))
                    .title("Tall Form")
                    .subtitle("Viewport-safe scrollable body")
                    .body_scroll_handle(self.modal_handle.clone())
                    .body(v_stack(6.0).children(rows))
                    .footer(div().h(px(32.0)).child("Save")),
            )
        }
    }

    let modal_handle = ScrollHandle::new();

    let (window, mut visual_cx) =
        init_light_window(cx, 640.0, 420.0, |_window, _cx| ContainersHost {
            modal_handle: modal_handle.clone(),
            tall_modal: true,
        });

    let card_bounds = require_bounds(&mut visual_cx, "modal-card:test-scroll-modal");

    assert!(
        f32::from(card_bounds.size.height) <= 376.0,
        "tall scrollable ModalDialog must stay inside 420px viewport minus backdrop padding, got {}",
        f32::from(card_bounds.size.height)
    );
    assert!(
        f32::from(modal_handle.max_offset().y) >= 400.0,
        "tall ModalDialog scrollable_body must report vertical overflow, got {}",
        f32::from(modal_handle.max_offset().y)
    );

    let hover_bounds = require_bounds(&mut visual_cx, "test-tall-hover");

    assert!(
        f32::from(hover_bounds.size.height) <= 210.0,
        "HoverPopoverFrame with 140px max_body_height must clamp tall content, got {}",
        f32::from(hover_bounds.size.height)
    );

    // Switching to short content shrinks the modal snugly with zero overflow.
    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.tall_modal = false;
            cx.notify();
        })
        .unwrap();

    visual_cx.run_until_parked();

    let short_card_bounds = require_bounds(&mut visual_cx, "modal-card:test-scroll-modal");

    assert!(
        f32::from(short_card_bounds.size.height) < f32::from(card_bounds.size.height) - 40.0,
        "short scrollable ModalDialog must shrink to content instead of stretching ({} vs {})",
        f32::from(short_card_bounds.size.height),
        f32::from(card_bounds.size.height)
    );
    assert!(
        f32::from(modal_handle.max_offset().y) <= 0.5,
        "short ModalDialog body must not overflow"
    );
}

#[gpui::test]
fn select_and_context_menu_clamp_tall_lists_and_preserve_wide_label_width(cx: &mut TestAppContext) {
    struct MenusHost;

    impl Render for MenusHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let mut options: Vec<SelectOption> = (0..25)
                .map(|i| SelectOption::new(format!("Option {i}")))
                .collect();
            options[0] =
                SelectOption::new("Very Wide Select Option Label Beyond Default Minimum Width");

            let items: Vec<ContextMenuItem> = (0..25)
                .map(|i| {
                    let label = if i == 0 {
                        "Very Wide Context Menu Action Label Beyond Default Min Width".to_string()
                    } else {
                        format!("Action {i}")
                    };

                    ContextMenuItem::action(label, |_, _| {})
                })
                .collect();

            div()
                .size_full()
                .p(px(20.0))
                .child(Select::new("test-tall-select", options, 0, true).min_width(px(172.0)))
                .child(
                    ContextMenu::new("test-tall-context-menu", point(px(20.0), px(20.0)), items)
                        .min_width(px(196.0)),
                )
        }
    }

    let (_window, mut visual_cx) = init_light_window(cx, 900.0, 600.0, |_window, _cx| MenusHost);

    let select_bounds = require_bounds(&mut visual_cx, "select-menu:test-tall-select");
    let ctx_bounds = require_bounds(&mut visual_cx, "test-tall-context-menu");

    assert!(
        f32::from(select_bounds.size.height) <= 432.0,
        "25-option Select menu must clamp height to select cap, got {}",
        f32::from(select_bounds.size.height)
    );
    assert!(
        f32::from(select_bounds.size.width) > 220.0,
        "Select menu with wide label must expand beyond min_width(172), got {}",
        f32::from(select_bounds.size.width)
    );

    assert!(
        f32::from(ctx_bounds.size.height) <= 580.0,
        "25-item ContextMenu must clamp height to viewport height, got {}",
        f32::from(ctx_bounds.size.height)
    );
    assert!(
        f32::from(ctx_bounds.size.width) > 240.0,
        "ContextMenu with wide label must expand beyond min_width(196), got {}",
        f32::from(ctx_bounds.size.width)
    );
}
