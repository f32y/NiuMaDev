use std::cell::Cell;
use std::time::Duration;

use gpui::{
    Context, InteractiveElement, IntoElement, Modifiers, MouseButton, MouseExitEvent,
    ParentElement, Pixels, Render, ScrollHandle, StatefulInteractiveElement, Styled,
    TestAppContext, VisualTestContext, Window, div, point, px,
};
use nmd_ui::{
    ContextMenu, ContextMenuItem, HorizontalScrollArea, Scrollbar, Select, SelectOption, v_stack,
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
