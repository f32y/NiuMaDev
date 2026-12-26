use std::time::Duration;

use gpui::{
    Bounds, ClipboardItem, Context, Entity, Focusable, Modifiers, MouseButton, Pixels, Point,
    Render, ScrollDelta, ScrollEvent, ScrollSource, TestAppContext, TouchPhase, VisualTestContext,
    Window, WindowAppearance, WindowHandle, px, size,
};
use nmd_ui::{TextAreaView, TextInputView};

fn init_window<V: Render + 'static>(
    cx: &mut TestAppContext,
    appearance: WindowAppearance,
    width: f32,
    height: f32,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
) -> (WindowHandle<V>, VisualTestContext) {
    cx.update(|cx| nmd_ui::init(cx, appearance));
    let window = cx.open_window(size(px(width), px(height)), build);
    let visual_cx = VisualTestContext::from_window(window.into(), cx);
    visual_cx.run_until_parked();
    (window, visual_cx)
}

pub(super) fn init_light_window<V: Render + 'static>(
    cx: &mut TestAppContext,
    width: f32,
    height: f32,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
) -> (WindowHandle<V>, VisualTestContext) {
    init_window(cx, WindowAppearance::Light, width, height, build)
}

pub(super) fn init_dark_window<V: Render + 'static>(
    cx: &mut TestAppContext,
    width: f32,
    height: f32,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
) -> (WindowHandle<V>, VisualTestContext) {
    init_window(cx, WindowAppearance::Dark, width, height, build)
}

pub(super) fn init_light_view<V: Render + 'static>(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
) -> (Entity<V>, &mut VisualTestContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let (view, visual_cx) = cx.add_window_view(build);
    visual_cx.run_until_parked();
    (view, visual_cx)
}

pub(super) fn focus_entity<V: Focusable + 'static>(
    view: &Entity<V>,
    visual_cx: &mut VisualTestContext,
) {
    view.update_in(visual_cx, |entity, window, cx| {
        window.focus(&Focusable::focus_handle(entity, cx), cx);
    });
    visual_cx.run_until_parked();
}

pub(super) fn mount_text_input(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Context<TextInputView>) -> TextInputView,
) -> (Entity<TextInputView>, &mut VisualTestContext) {
    init_light_view(cx, |_window, cx| build(cx))
}

pub(super) fn mount_focused_text_input(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Context<TextInputView>) -> TextInputView,
) -> (Entity<TextInputView>, &mut VisualTestContext) {
    let (view, visual_cx) = mount_text_input(cx, build);
    focus_entity(&view, visual_cx);
    (view, visual_cx)
}

pub(super) fn mount_focused_text_area(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Context<TextAreaView>) -> TextAreaView,
) -> (Entity<TextAreaView>, &mut VisualTestContext) {
    let (view, visual_cx) = init_light_view(cx, |_window, cx| build(cx));
    focus_entity(&view, visual_cx);
    (view, visual_cx)
}

pub(super) fn update_view<V: Render + 'static>(
    window: WindowHandle<V>,
    visual_cx: &mut VisualTestContext,
    mutate: impl FnOnce(&mut V, &mut Context<V>),
) {
    window
        .update(visual_cx, |view, _window, cx| {
            mutate(view, cx);
            cx.notify();
        })
        .expect("update test view");

    visual_cx.run_until_parked();
}

pub(super) fn advance_clock(visual_cx: &mut VisualTestContext, duration: Duration) {
    visual_cx.background_executor.advance_clock(duration);
    visual_cx.run_until_parked();
}

pub(super) fn step_frame_duration(visual_cx: &mut VisualTestContext, duration: Duration) -> usize {
    visual_cx.background_executor.advance_clock(duration);
    let frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    frames
}

pub(super) fn step_frame(visual_cx: &mut VisualTestContext, ms: u64) -> usize {
    step_frame_duration(visual_cx, Duration::from_millis(ms))
}

pub(super) fn settle_frames(visual_cx: &mut VisualTestContext, step_ms: u64, steps: usize) {
    for _ in 0..steps {
        let _ = step_frame(visual_cx, step_ms);
    }
}

pub(super) fn assert_idle_frames(visual_cx: &mut VisualTestContext, msg: &str) {
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "{msg}"
    );
}

pub(super) fn require_bounds(
    visual_cx: &mut VisualTestContext,
    selector: &'static str,
) -> Bounds<Pixels> {
    visual_cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing debug bounds for {selector}"))
}

pub(super) fn bounds_x(visual_cx: &mut VisualTestContext, selector: &'static str) -> f32 {
    f32::from(require_bounds(visual_cx, selector).origin.x)
}

pub(super) fn bounds_h(visual_cx: &mut VisualTestContext, selector: &'static str) -> f32 {
    f32::from(require_bounds(visual_cx, selector).size.height)
}

pub(super) fn click_point(
    visual_cx: &mut VisualTestContext,
    pos: Point<Pixels>,
    button: MouseButton,
) {
    visual_cx.simulate_mouse_down(pos, button, Modifiers::none());
    visual_cx.simulate_mouse_up(pos, button, Modifiers::none());
    visual_cx.run_until_parked();
}

pub(super) fn click_bounds(visual_cx: &mut VisualTestContext, bounds: Bounds<Pixels>) {
    click_point(visual_cx, bounds.center(), MouseButton::Left);
}

pub(super) fn right_click_bounds(visual_cx: &mut VisualTestContext, bounds: Bounds<Pixels>) {
    click_point(visual_cx, bounds.center(), MouseButton::Right);
}

pub(super) fn click_selector(visual_cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = require_bounds(visual_cx, selector);
    click_bounds(visual_cx, bounds);
}

pub(super) fn mouse_down_selector(visual_cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = require_bounds(visual_cx, selector);
    visual_cx.simulate_mouse_down(bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
}

pub(super) fn mouse_move(visual_cx: &mut VisualTestContext, pos: Point<Pixels>) {
    visual_cx.simulate_mouse_move(pos, None, Modifiers::none());
    visual_cx.run_until_parked();
}

#[allow(dead_code)]
pub(super) fn mouse_move_bounds(visual_cx: &mut VisualTestContext, bounds: Bounds<Pixels>) {
    mouse_move(visual_cx, bounds.center());
}

pub(super) fn drag_points(
    visual_cx: &mut VisualTestContext,
    start: Point<Pixels>,
    end: Point<Pixels>,
) {
    visual_cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
}

pub(super) fn scroll_wheel(
    visual_cx: &mut VisualTestContext,
    position: Point<Pixels>,
    delta: Point<Pixels>,
    modifiers: Modifiers,
) {
    visual_cx.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Pixels(delta),
        modifiers,
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();
}

pub(super) fn press_keys(visual_cx: &mut VisualTestContext, keys: &str) {
    visual_cx.simulate_keystrokes(keys);
    visual_cx.run_until_parked();
}

pub(super) fn type_text(visual_cx: &mut VisualTestContext, text: &str) {
    visual_cx.simulate_input(text);
    visual_cx.run_until_parked();
}

pub(super) fn clipboard_text(visual_cx: &mut VisualTestContext) -> Option<String> {
    visual_cx.update(|_window, cx| cx.read_from_clipboard().and_then(|item| item.text()))
}

pub(super) fn set_clipboard_text(visual_cx: &mut VisualTestContext, text: &str) {
    visual_cx.update(|_window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
    });
}
