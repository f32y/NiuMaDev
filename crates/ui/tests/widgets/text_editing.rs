use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AppContext, ClipboardEntry, ClipboardItem, Context, Entity, EntityInputHandler, Image,
    ImageFormat, InteractiveElement, IntoElement, MouseButton, ParentElement, Render, Styled,
    TestAppContext, VisualTestContext, Window, div, point, px,
};
use nmd_ui::{SubmitShortcut, TextAreaEvent, TextAreaView, TextInputView, v_stack};

use super::common::{
    click_point, click_selector, clipboard_text, init_light_view, mount_text_input, require_bounds,
    right_click_bounds, set_clipboard_text,
};

fn area_text(area: &Entity<TextAreaView>, visual_cx: &VisualTestContext) -> String {
    area.read_with(visual_cx, |a, _| a.text().to_string())
}

fn input_text(input: &Entity<TextInputView>, visual_cx: &VisualTestContext) -> String {
    input.read_with(visual_cx, |i, _| i.text().to_string())
}

fn input_selected(input: &Entity<TextInputView>, visual_cx: &VisualTestContext) -> Option<String> {
    input.read_with(visual_cx, |i, _| i.selected_text().map(str::to_string))
}

#[gpui::test]
fn text_input_supports_cjk_emoji_utf16_ime_and_unmark(cx: &mut TestAppContext) {
    let (view, visual_cx) = mount_text_input(cx, |cx| TextInputView::new(cx).value("A🙂Z"));

    view.update_in(visual_cx, |input, window, cx| {
        assert_eq!(input.text_length_utf16(window, cx), Some(4));
        input.replace_and_mark_text_in_range(Some(1..3), "nihao", Some(0..5), window, cx);
        assert_eq!(input.text(), "AnihaoZ");
        assert_eq!(input.marked_text_range(window, cx), Some(1..6));
        input.replace_and_mark_text_in_range(None, "你好", Some(2..2), window, cx);
        assert_eq!(input.text(), "A你好Z");
        assert_eq!(input.marked_text_range(window, cx), Some(1..3));

        input.replace_text_in_range(None, "你好世界", window, cx);
        assert_eq!(input.text(), "A你好世界Z");
        assert_eq!(input.marked_text_range(window, cx), None);
        let mut adjusted = None;
        let slice = input.text_for_range(1..5, &mut adjusted, window, cx);
        assert_eq!(slice.as_deref(), Some("你好世界"));
        assert_eq!(adjusted, Some(1..5));
    });
}

#[gpui::test]
fn text_area_preserves_multiline_ime_and_handles_submit_shortcut(cx: &mut TestAppContext) {
    let (view, visual_cx) = init_light_view(cx, |_window, cx| {
        TextAreaView::new(cx)
            .submit_shortcut(SubmitShortcut::CmdEnter)
            .placeholder("Prompt...")
    });

    view.update_in(visual_cx, |area, window, cx| {
        area.replace_text_in_range(None, "第一行\n第二行", window, cx);
        assert_eq!(area.text(), "第一行\n第二行");
        area.replace_and_mark_text_in_range(None, "测试", Some(2..2), window, cx);
        assert_eq!(area.text(), "第一行\n第二行测试");
        assert!(area.marked_text_range(window, cx).is_some());
        area.unmark_text(window, cx);
        assert_eq!(area.marked_text_range(window, cx), None);
    });
}

struct InputContextMenuHost {
    input: Entity<TextInputView>,
    masked_input: Entity<TextInputView>,
    area: Entity<TextAreaView>,
}

impl Render for InputContextMenuHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_stack(16.0)
            .p(px(24.0))
            .size_full()
            .child(
                div()
                    .debug_selector(|| "host-text-input".to_string())
                    .w(px(320.0))
                    .child(self.input.clone()),
            )
            .child(
                div()
                    .debug_selector(|| "host-masked-input".to_string())
                    .w(px(320.0))
                    .child(self.masked_input.clone()),
            )
            .child(
                div()
                    .debug_selector(|| "host-text-area".to_string())
                    .w(px(320.0))
                    .child(self.area.clone()),
            )
    }
}

#[gpui::test]
fn text_input_and_text_area_context_menus_support_edit_actions_and_masking(
    cx: &mut TestAppContext,
) {
    let pasted_media_count = Rc::new(Cell::new(0usize));
    let media_counter = Rc::clone(&pasted_media_count);

    let (host, visual_cx) = init_light_view(cx, |_window, cx| {
        let input = cx.new(|cx| TextInputView::new(cx).value("hello world"));
        let masked_input = cx.new(|cx| TextInputView::new(cx).value("secret").masked(true));

        let area = cx.new(|cx| {
            TextAreaView::new(cx)
                .value("line one\nline two")
                .intercept_paste(|item| {
                    item.entries
                        .iter()
                        .any(|entry| matches!(entry, ClipboardEntry::Image(_)))
                })
        });

        cx.subscribe(&area, move |_this, _area, event: &TextAreaEvent, _cx| {
            if matches!(event, TextAreaEvent::PasteIntercepted(_)) {
                media_counter.set(media_counter.get() + 1);
            }
        })
        .detach();

        InputContextMenuHost {
            input,
            masked_input,
            area,
        }
    });

    let input_entity = host.read_with(visual_cx, |h, _| h.input.clone());
    let masked_entity = host.read_with(visual_cx, |h, _| h.masked_input.clone());
    let area_entity = host.read_with(visual_cx, |h, _| h.area.clone());
    let input_bounds = require_bounds(visual_cx, "host-text-input");

    // 1. Select "hello" in TextInputView, right-click preserves selection, Copy puts it in clipboard.
    input_entity.update_in(visual_cx, |input, window, cx| {
        input.set_selected_text_range(0..5, window, cx);
    });
    visual_cx.run_until_parked();

    right_click_bounds(visual_cx, input_bounds);
    assert!(
        visual_cx.debug_bounds("text-input-context-menu").is_some(),
        "right-click must open TextInputView context menu"
    );
    assert_eq!(
        input_selected(&input_entity, visual_cx),
        Some("hello".to_string()),
        "right-click must keep existing selection intact"
    );

    click_selector(visual_cx, "text-input-menu-copy");
    assert!(visual_cx.debug_bounds("text-input-context-menu").is_none());
    assert_eq!(clipboard_text(visual_cx), Some("hello".to_string()));

    // 2. Right-click again, Cut removes selected text, then Select All + Paste replaces content.
    right_click_bounds(visual_cx, input_bounds);
    click_selector(visual_cx, "text-input-menu-cut");
    assert_eq!(input_text(&input_entity, visual_cx), " world");

    right_click_bounds(visual_cx, input_bounds);
    click_selector(visual_cx, "text-input-menu-select-all");
    assert_eq!(
        input_selected(&input_entity, visual_cx),
        Some(" world".to_string())
    );

    set_clipboard_text(visual_cx, "replaced");
    right_click_bounds(visual_cx, input_bounds);
    click_selector(visual_cx, "text-input-menu-paste");
    assert_eq!(input_text(&input_entity, visual_cx), "replaced");

    // 3. Masked password TextInputView disables Cut and Copy so secret text cannot be copied.
    masked_entity.update_in(visual_cx, |input, window, cx| {
        input.select_all_text(window, cx);
    });
    visual_cx.run_until_parked();

    let masked_bounds = require_bounds(visual_cx, "host-masked-input");
    right_click_bounds(visual_cx, masked_bounds);
    click_selector(visual_cx, "text-input-menu-copy");
    click_selector(visual_cx, "text-input-menu-cut");

    assert_eq!(
        clipboard_text(visual_cx),
        Some("replaced".to_string()),
        "masked copy must remain disabled"
    );
    assert_eq!(
        input_text(&masked_entity, visual_cx),
        "secret",
        "masked cut must remain disabled"
    );

    // Clicking outside closes the masked input menu.
    click_point(visual_cx, point(px(4.0), px(4.0)), MouseButton::Left);
    assert!(visual_cx.debug_bounds("text-input-context-menu").is_none());

    // 4. TextAreaView context menu supports Select All, Copy, and image Paste media interception.
    let area_bounds = require_bounds(visual_cx, "host-text-area");
    right_click_bounds(visual_cx, area_bounds);
    assert!(visual_cx.debug_bounds("text-area-context-menu").is_some());
    click_selector(visual_cx, "text-area-menu-select-all");

    right_click_bounds(visual_cx, area_bounds);
    click_selector(visual_cx, "text-area-menu-copy");
    assert_eq!(
        clipboard_text(visual_cx),
        Some("line one\nline two".to_string())
    );

    visual_cx.update(|_window, cx| {
        cx.write_to_clipboard(ClipboardItem {
            entries: vec![ClipboardEntry::Image(Image::from_bytes(
                ImageFormat::Png,
                vec![1, 2, 3, 4],
            ))],
        });
    });

    right_click_bounds(visual_cx, area_bounds);
    click_selector(visual_cx, "text-area-menu-paste");

    assert_eq!(
        pasted_media_count.get(),
        1,
        "TextAreaView context menu Paste must route clipboard images through PasteClipboard"
    );
    assert_eq!(area_text(&area_entity, visual_cx), "line one\nline two");
}
