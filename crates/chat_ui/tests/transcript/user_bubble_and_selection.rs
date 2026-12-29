use gpui::{Modifiers, MouseButton, TestAppContext, point, px};
use nmd_protocol::chat::ChatPhase;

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
