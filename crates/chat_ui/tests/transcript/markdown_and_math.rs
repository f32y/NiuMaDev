use gpui::TestAppContext;
use nmd_chat_ui::clear_math_cache;
use nmd_protocol::chat::ChatPhase;

use super::common::{ChatViewHarness, assistant_item};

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
