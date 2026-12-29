use std::sync::Arc;

use gpui::{SharedString, TestAppContext};
use nmd_chat_ui::{ChatViewEvent, clear_math_cache};
use nmd_protocol::chat::ChatPhase;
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
