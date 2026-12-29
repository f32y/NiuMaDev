use gpui::{
    Bounds, ClipboardItem, Context, Entity, Modifiers, MouseButton, Pixels, Point, Render,
    TestAppContext, VisualTestContext, Window, WindowAppearance, WindowHandle, px, size,
};
use nmd_ui::TextInputView;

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

pub(super) fn mount_text_input(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Context<TextInputView>) -> TextInputView,
) -> (Entity<TextInputView>, &mut VisualTestContext) {
    init_light_view(cx, |_window, cx| build(cx))
}

pub(super) fn require_bounds(
    visual_cx: &mut VisualTestContext,
    selector: &'static str,
) -> Bounds<Pixels> {
    visual_cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing debug bounds for {selector}"))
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

pub(super) fn press_keys(visual_cx: &mut VisualTestContext, keys: &str) {
    visual_cx.simulate_keystrokes(keys);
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
