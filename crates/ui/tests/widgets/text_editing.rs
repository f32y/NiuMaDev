use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    AppContext, ClipboardEntry, ClipboardItem, Context, Edges, Entity, EntityInputHandler, Image,
    ImageFormat, InteractiveElement, IntoElement, Modifiers, MouseButton, OperatingSystem,
    ParentElement, Render, Styled, TestAppContext, VisualTestContext, Window, WindowAppearance,
    div, point, px, size,
};
use nmd_ui::{SubmitShortcut, TextAreaEvent, TextAreaView, TextInputEvent, TextInputView};

#[gpui::test]
fn text_input_supports_cjk_emoji_utf16_ime_and_unmark(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let (view, visual_cx) = cx.add_window_view(|_window, cx| TextInputView::new(cx).value("A🙂Z"));
    visual_cx.run_until_parked();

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
fn text_input_strips_newlines_and_emits_clear_change(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let changes: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let changes_clone = Rc::clone(&changes);
    let (view, visual_cx) =
        cx.add_window_view(|_window, cx| TextInputView::new(cx).search().placeholder("Search..."));

    visual_cx.update(|_window, cx| {
        cx.subscribe(&view, move |_entity, event: &TextInputEvent, _cx| {
            if let TextInputEvent::Changed(value) = event {
                changes_clone.borrow_mut().push(value.to_string());
            }
        })
        .detach();
    });

    view.update_in(visual_cx, |input, window, cx| {
        input.replace_text_in_range(None, "line1\nline2", window, cx);
        assert_eq!(input.text(), "line1 line2");
        input.clear(window, cx);
        assert_eq!(input.text(), "");
    });

    assert_eq!(changes.borrow().as_slice(), &["line1 line2", ""]);
}

#[gpui::test]
fn text_area_preserves_multiline_ime_and_handles_submit_shortcut(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let (view, visual_cx) = cx.add_window_view(|_window, cx| {
        TextAreaView::new(cx)
            .submit_shortcut(SubmitShortcut::CmdEnter)
            .placeholder("Prompt...")
    });
    visual_cx.run_until_parked();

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

struct InlineInputTestView {
    input: Entity<TextInputView>,
}

impl Render for InlineInputTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().flex().items_center().w(px(360.0)).h(px(44.0)).child(
            div()
                .debug_selector(|| "inline-input-slot".to_string())
                .min_w_0()
                .max_w_full()
                .child(self.input.clone()),
        )
    }
}

#[gpui::test]
fn text_input_inline_selects_all_and_sizes_to_content(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let input = cx.new(|cx| TextInputView::new(cx).inline().value("Hi"));
    let input_for_view = input.clone();

    let window = cx.open_window(size(px(420.0), px(80.0)), |_window, _cx| {
        InlineInputTestView {
            input: input_for_view,
        }
    });
    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);
    visual_cx.run_until_parked();

    let short_bounds = visual_cx
        .debug_bounds("inline-input-slot")
        .expect("inline input bounds for short text");
    assert_eq!(short_bounds.size.height, px(26.0));
    assert!(
        short_bounds.size.width < px(140.0),
        "short inline input should hug its text width, got {:?}",
        short_bounds.size.width
    );

    input.update_in(&mut visual_cx, |view, window, cx| {
        view.set_text("Windows UI Display Issues", window, cx);
        view.select_all_text(window, cx);
        assert_eq!(view.selected_text(), Some("Windows UI Display Issues"));
    });

    visual_cx.run_until_parked();
    let medium_bounds = visual_cx
        .debug_bounds("inline-input-slot")
        .expect("inline input bounds for medium text");

    assert!(
        medium_bounds.size.width > short_bounds.size.width && medium_bounds.size.width < px(360.0),
        "inline input should grow to fit medium text without filling parent: short={:?}, medium={:?}",
        short_bounds.size.width,
        medium_bounds.size.width
    );

    input.update_in(&mut visual_cx, |view, window, cx| {
        view.replace_text_in_range(None, "Updated Title", window, cx);
        assert_eq!(view.text(), "Updated Title");
        assert_eq!(view.selected_text(), None);

        view.set_text(
            "A very long conversation title that exceeds the parent container width by far",
            window,
            cx,
        );
    });

    visual_cx.run_until_parked();
    let long_bounds = visual_cx
        .debug_bounds("inline-input-slot")
        .expect("inline input bounds for long text");

    assert!(
        long_bounds.size.width <= px(360.0),
        "long inline input must clamp to parent width, got {:?}",
        long_bounds.size.width
    );
}

struct InputContextMenuHost {
    input: Entity<TextInputView>,
    masked_input: Entity<TextInputView>,
    area: Entity<TextAreaView>,
}

impl Render for InputContextMenuHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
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
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let pasted_media_count = Rc::new(Cell::new(0usize));
    let media_counter = Rc::clone(&pasted_media_count);

    let (host, visual_cx) = cx.add_window_view(|_window, cx| {
        let input = cx.new(|cx| TextInputView::new(cx).value("hello world"));
        let masked_input = cx.new(|cx| TextInputView::new(cx).value("secret").masked(true));

        let area = cx.new(|cx| {
            TextAreaView::new(cx)
                .value("line one\nline two")
                .intercept_paste(|item| {
                    item.entries
                        .iter()
                        .any(|entry| matches!(entry, gpui::ClipboardEntry::Image(_)))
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
    visual_cx.run_until_parked();

    let input_entity = host.read_with(visual_cx, |h, _| h.input.clone());
    let masked_entity = host.read_with(visual_cx, |h, _| h.masked_input.clone());
    let area_entity = host.read_with(visual_cx, |h, _| h.area.clone());
    let input_bounds = visual_cx
        .debug_bounds("host-text-input")
        .expect("input bounds");

    // 1. Select "hello" in TextInputView, right-click preserves selection, Copy puts it in clipboard.
    input_entity.update_in(visual_cx, |input, window, cx| {
        input.set_selected_text_range(0..5, window, cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_down(input_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(input_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("text-input-context-menu").is_some(),
        "right-click must open TextInputView context menu"
    );
    assert_eq!(
        input_entity.read_with(visual_cx, |input, _| input
            .selected_text()
            .map(str::to_string)),
        Some("hello".to_string()),
        "right-click must keep existing selection intact"
    );

    let copy_bounds = visual_cx
        .debug_bounds("text-input-menu-copy")
        .expect("copy item bounds");
    visual_cx.simulate_mouse_down(copy_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(copy_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("text-input-context-menu").is_none());
    assert_eq!(
        visual_cx.update(|_window, cx| cx.read_from_clipboard().and_then(|item| item.text())),
        Some("hello".to_string())
    );

    // 2. Right-click again, Cut removes selected text, then Select All + Paste replaces content.
    visual_cx.simulate_mouse_down(input_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(input_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    let cut_bounds = visual_cx
        .debug_bounds("text-input-menu-cut")
        .expect("cut item bounds");
    visual_cx.simulate_mouse_down(cut_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(cut_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        input_entity.read_with(visual_cx, |input, _| input.text().to_string()),
        " world"
    );

    visual_cx.simulate_mouse_down(input_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(input_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    let select_all_bounds = visual_cx
        .debug_bounds("text-input-menu-select-all")
        .expect("select all item bounds");

    visual_cx.simulate_mouse_down(
        select_all_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        select_all_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert_eq!(
        input_entity.read_with(visual_cx, |input, _| input
            .selected_text()
            .map(str::to_string)),
        Some(" world".to_string())
    );

    visual_cx.update(|_window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("replaced".to_string()));
    });
    visual_cx.simulate_mouse_down(input_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(input_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    let paste_bounds = visual_cx
        .debug_bounds("text-input-menu-paste")
        .expect("paste item bounds");
    visual_cx.simulate_mouse_down(paste_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(paste_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        input_entity.read_with(visual_cx, |input, _| input.text().to_string()),
        "replaced"
    );

    // 3. Masked password TextInputView disables Cut and Copy so secret text cannot be copied.
    masked_entity.update_in(visual_cx, |input, window, cx| {
        input.select_all_text(window, cx);
    });
    visual_cx.run_until_parked();
    let masked_bounds = visual_cx
        .debug_bounds("host-masked-input")
        .expect("masked bounds");

    visual_cx.simulate_mouse_down(
        masked_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        masked_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    let masked_copy = visual_cx
        .debug_bounds("text-input-menu-copy")
        .expect("masked copy bounds");
    let masked_cut = visual_cx
        .debug_bounds("text-input-menu-cut")
        .expect("masked cut bounds");
    visual_cx.simulate_mouse_down(masked_copy.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(masked_copy.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_down(masked_cut.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(masked_cut.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|_window, cx| cx.read_from_clipboard().and_then(|item| item.text())),
        Some("replaced".to_string()),
        "masked copy must remain disabled"
    );
    assert_eq!(
        masked_entity.read_with(visual_cx, |input, _| input.text().to_string()),
        "secret",
        "masked cut must remain disabled"
    );

    // Clicking outside closes the masked input menu.
    visual_cx.simulate_mouse_down(
        point(px(4.0), px(4.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        point(px(4.0), px(4.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("text-input-context-menu").is_none());

    // 4. TextAreaView context menu supports Select All, Copy, and image Paste media interception.
    let area_bounds = visual_cx
        .debug_bounds("host-text-area")
        .expect("text area bounds");
    visual_cx.simulate_mouse_down(area_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(area_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("text-area-context-menu").is_some());
    let area_select_all = visual_cx
        .debug_bounds("text-area-menu-select-all")
        .expect("area select all bounds");

    visual_cx.simulate_mouse_down(
        area_select_all.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        area_select_all.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_down(area_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(area_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    let area_copy = visual_cx
        .debug_bounds("text-area-menu-copy")
        .expect("area copy bounds");
    visual_cx.simulate_mouse_down(area_copy.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(area_copy.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|_window, cx| cx.read_from_clipboard().and_then(|item| item.text())),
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

    visual_cx.simulate_mouse_down(area_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(area_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    let area_paste = visual_cx
        .debug_bounds("text-area-menu-paste")
        .expect("area paste bounds");
    visual_cx.simulate_mouse_down(area_paste.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(area_paste.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pasted_media_count.get(),
        1,
        "TextAreaView context menu Paste must route clipboard images through PasteClipboard"
    );
    assert_eq!(
        area_entity.read_with(visual_cx, |area, _| area.text().to_string()),
        "line one\nline two"
    );
}

#[gpui::test]
fn text_area_supports_extended_navigation_selection_and_deletion_shortcuts(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let is_mac = cx.update(|cx| cx.platform_info().os == OperatingSystem::Mac);

    let (view, visual_cx) = cx.add_window_view(|_window, cx| {
        TextAreaView::new(cx)
            .min_lines(2)
            .max_lines(3)
            .placeholder("Prompt...")
    });
    visual_cx.run_until_parked();

    view.update_in(visual_cx, |area, window, cx| {
        window.focus(&gpui::Focusable::focus_handle(area, cx), cx);
        area.set_text(
            "alpha beta\ngamma delta\nepsilon zeta\neta theta",
            window,
            cx,
        );
    });

    visual_cx.run_until_parked();

    // Shift+Home selects to line start, then Shift+Up extends across lines.
    visual_cx.simulate_keystrokes("shift-home");
    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |area, _| area
            .selected_text()
            .map(str::to_string)),
        Some("eta theta".to_string())
    );

    visual_cx.simulate_keystrokes("shift-up");
    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |area, _| area
            .selected_text()
            .map(str::to_string)),
        Some("epsilon zeta\neta theta".to_string())
    );

    // PageUp moves upward by a page toward the top, and PageDown moves back down.
    visual_cx.simulate_keystrokes("pageup");
    visual_cx.run_until_parked();
    let after_page_up = view.read_with(visual_cx, |area, _| area.cursor_offset());
    assert!(
        after_page_up < "alpha beta\ngamma delta".len(),
        "pageup should move cursor into the upper lines, got offset {after_page_up}"
    );

    visual_cx.simulate_keystrokes("pagedown");
    visual_cx.run_until_parked();
    let after_page_down = view.read_with(visual_cx, |area, _| area.cursor_offset());
    assert!(
        after_page_down > after_page_up,
        "pagedown should move cursor downward from {after_page_up}, got {after_page_down}"
    );

    // Shift+Backspace and Shift+Delete delete like Backspace and Delete.
    view.update_in(visual_cx, |area, window, cx| {
        area.set_text("abcd", window, cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("shift-backspace");
    visual_cx.run_until_parked();
    assert_eq!(
        view.read_with(visual_cx, |area, _| area.text().to_string()),
        "abc"
    );
    visual_cx.simulate_keystrokes("home shift-delete");
    visual_cx.run_until_parked();
    assert_eq!(
        view.read_with(visual_cx, |area, _| area.text().to_string()),
        "bc"
    );

    // Platform word, line, and document shortcuts.
    view.update_in(visual_cx, |area, window, cx| {
        area.set_text("one two\nthree four", window, cx);
    });
    visual_cx.run_until_parked();

    if is_mac {
        visual_cx.simulate_keystrokes("cmd-up");
        visual_cx.run_until_parked();
        assert_eq!(view.read_with(visual_cx, |area, _| area.cursor_offset()), 0);
        visual_cx.simulate_keystrokes("alt-shift-right");
        visual_cx.run_until_parked();

        assert_eq!(
            view.read_with(visual_cx, |area, _| area
                .selected_text()
                .map(str::to_string)),
            Some("one".to_string())
        );

        visual_cx.simulate_keystrokes("cmd-down");
        visual_cx.run_until_parked();
        assert_eq!(
            view.read_with(visual_cx, |area, _| area.cursor_offset()),
            "one two\nthree four".len()
        );
        visual_cx.simulate_keystrokes("alt-backspace");
        visual_cx.run_until_parked();
        assert_eq!(
            view.read_with(visual_cx, |area, _| area.text().to_string()),
            "one two\nthree "
        );

        visual_cx.simulate_keystrokes("cmd-backspace");
        visual_cx.run_until_parked();
        assert_eq!(
            view.read_with(visual_cx, |area, _| area.text().to_string()),
            "one two\n"
        );

        visual_cx.simulate_keystrokes("cmd-up ctrl-f ctrl-f ctrl-k");
        visual_cx.run_until_parked();
        assert_eq!(
            view.read_with(visual_cx, |area, _| area.text().to_string()),
            "on\n"
        );
        visual_cx.simulate_keystrokes("ctrl-a ctrl-shift-e");
        visual_cx.run_until_parked();

        assert_eq!(
            view.read_with(visual_cx, |area, _| area
                .selected_text()
                .map(str::to_string)),
            Some("on".to_string())
        );

        visual_cx.simulate_keystrokes("cmd-right ctrl-h");
        visual_cx.run_until_parked();
        assert_eq!(
            view.read_with(visual_cx, |area, _| area.text().to_string()),
            "o\n"
        );
    } else {
        visual_cx.simulate_keystrokes("ctrl-home ctrl-shift-right");
        visual_cx.run_until_parked();

        assert_eq!(
            view.read_with(visual_cx, |area, _| area
                .selected_text()
                .map(str::to_string)),
            Some("one".to_string())
        );

        visual_cx.simulate_keystrokes("ctrl-end ctrl-backspace");
        visual_cx.run_until_parked();
        assert_eq!(
            view.read_with(visual_cx, |area, _| area.text().to_string()),
            "one two\nthree "
        );
    }
}

#[gpui::test]
fn text_input_supports_word_and_line_editing_shortcuts(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let is_mac = cx.update(|cx| cx.platform_info().os == OperatingSystem::Mac);
    let (view, visual_cx) =
        cx.add_window_view(|_window, cx| TextInputView::new(cx).value("foo bar baz"));
    visual_cx.run_until_parked();
    view.update_in(visual_cx, |input, window, cx| {
        window.focus(&gpui::Focusable::focus_handle(input, cx), cx);
    });
    visual_cx.run_until_parked();

    if is_mac {
        visual_cx.simulate_keystrokes("alt-left alt-shift-left");
        visual_cx.run_until_parked();

        assert_eq!(
            view.read_with(visual_cx, |input, _| input
                .selected_text()
                .map(str::to_string)),
            Some("bar ".to_string())
        );

        visual_cx.simulate_keystrokes("cmd-right alt-backspace");
        visual_cx.run_until_parked();
        assert_eq!(
            view.read_with(visual_cx, |input, _| input.text().to_string()),
            "foo bar "
        );
        visual_cx.simulate_keystrokes("cmd-left alt-delete");
        visual_cx.run_until_parked();
        assert_eq!(
            view.read_with(visual_cx, |input, _| input.text().to_string()),
            " bar "
        );
    } else {
        visual_cx.simulate_keystrokes("ctrl-left ctrl-shift-left");
        visual_cx.run_until_parked();

        assert_eq!(
            view.read_with(visual_cx, |input, _| input
                .selected_text()
                .map(str::to_string)),
            Some("bar ".to_string())
        );

        visual_cx.simulate_keystrokes("ctrl-end ctrl-backspace");
        visual_cx.run_until_parked();
        assert_eq!(
            view.read_with(visual_cx, |input, _| input.text().to_string()),
            "foo bar "
        );
    }
}

#[gpui::test]
fn text_area_auto_scrolls_cursor_on_edit_and_supports_overflow_scrollbar(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let (view, visual_cx) = cx.add_window_view(|_window, cx| {
        TextAreaView::new(cx)
            .frameless(true)
            .min_lines(2)
            .max_lines(3)
            .placeholder("Prompt...")
    });
    visual_cx.run_until_parked();
    view.update_in(visual_cx, |area, window, cx| {
        window.focus(&gpui::Focusable::focus_handle(area, cx), cx);
    });
    visual_cx.run_until_parked();

    let scroll_metrics = |visual_cx: &mut VisualTestContext| {
        view.read_with(visual_cx, |area, _| {
            let handle = area.scroll_handle();
            (
                -f32::from(handle.offset().y),
                f32::from(handle.max_offset().y),
                area.cursor_offset(),
            )
        })
    };

    // Within max_lines (3), content is not scrollable.
    let (scroll_y, max_scroll_y, _) = scroll_metrics(visual_cx);
    assert!(
        max_scroll_y <= 0.5 && scroll_y <= 0.5,
        "empty textarea should not be scrollable: scroll={scroll_y}, max={max_scroll_y}"
    );

    // 1. Shift+Enter newlines past max_lines must auto-scroll all the way to max_scroll
    //    (including pad_bottom so the last line is never clipped).
    for line in 1..=6 {
        visual_cx.simulate_input(&format!("line {line}"));
        if line < 6 {
            visual_cx.simulate_keystrokes("shift-enter");
        }
        visual_cx.run_until_parked();
    }

    let (scroll_y, max_scroll_y, cursor_at_end) = scroll_metrics(visual_cx);
    assert!(
        max_scroll_y >= 55.0,
        "6 lines in a 3-line max_lines textarea should overflow by ~3 lines (60px), got max={max_scroll_y}"
    );
    assert!(
        (scroll_y - max_scroll_y).abs() <= 1.0,
        "typing and Shift+Enter at the end must scroll to the bottom including pad_bottom: scroll={scroll_y}, max={max_scroll_y}"
    );

    // 2. IME composition (replace_and_mark_text_in_range) on a new overflowing line also follows cursor.
    visual_cx.simulate_keystrokes("shift-enter");
    visual_cx.run_until_parked();

    view.update_in(visual_cx, |area, window, cx| {
        gpui::EntityInputHandler::replace_and_mark_text_in_range(
            area,
            None,
            "中文输入",
            None,
            window,
            cx,
        );
    });

    visual_cx.run_until_parked();
    let (ime_scroll_y, ime_max_scroll_y, ime_cursor) = scroll_metrics(visual_cx);
    assert!(
        ime_max_scroll_y > max_scroll_y + 15.0,
        "adding a 7th line should grow max_scroll: prev={max_scroll_y}, next={ime_max_scroll_y}"
    );
    assert!(
        (ime_scroll_y - ime_max_scroll_y).abs() <= 1.0,
        "IME input on overflowing bottom line must keep cursor in view: scroll={ime_scroll_y}, max={ime_max_scroll_y}"
    );
    assert!(ime_cursor > cursor_at_end);

    // 3. Clicking near the top of the overflow scrollbar scrolls up without moving cursor or selecting text.
    let scrollbar_bounds = visual_cx
        .debug_bounds("nmd-textarea-scrollbar")
        .expect("overflowing textarea should expose scrollbar bounds");
    let top_track_point = gpui::point(
        scrollbar_bounds.center().x,
        scrollbar_bounds.top() + px(8.0),
    );
    visual_cx.simulate_mouse_down(top_track_point, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(top_track_point, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let (after_track_scroll_y, _, cursor_after_scrollbar_click) = scroll_metrics(visual_cx);
    assert!(
        after_track_scroll_y < 5.0,
        "clicking top of scrollbar track should scroll back to top, got scroll={after_track_scroll_y}"
    );
    assert_eq!(
        cursor_after_scrollbar_click, ime_cursor,
        "interacting with the scrollbar must not steal or move the text cursor"
    );

    assert_eq!(
        view.read_with(visual_cx, |area, _| area
            .selected_text()
            .map(str::to_string)),
        None,
        "clicking the scrollbar must not start a text selection"
    );

    // 4. Typing while scrolled away at the top brings the bottom cursor back into view.
    visual_cx.simulate_input("!");
    visual_cx.run_until_parked();
    let (refocused_scroll_y, refocused_max_scroll_y, _) = scroll_metrics(visual_cx);
    assert!(
        (refocused_scroll_y - refocused_max_scroll_y).abs() <= 1.0,
        "typing while scrolled away must bring the cursor back into view: scroll={refocused_scroll_y}, max={refocused_max_scroll_y}"
    );

    // 5. Clearing resets scroll and jumping from 1 line to 8 lines via paste scrolls to bottom.
    view.update_in(visual_cx, |area, window, cx| {
        area.clear(window, cx);
    });
    visual_cx.run_until_parked();
    let (cleared_scroll_y, cleared_max_scroll_y, _) = scroll_metrics(visual_cx);
    assert!(
        cleared_scroll_y <= 0.5 && cleared_max_scroll_y <= 0.5,
        "clear() should reset scroll offset and non-scrollable height: scroll={cleared_scroll_y}, max={cleared_max_scroll_y}"
    );

    let paste_key = visual_cx.update(|_window, cx| {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
            "p1\np2\np3\np4\np5\np6\np7\np8".to_string(),
        ));

        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd-v"
        } else {
            "ctrl-v"
        }
    });
    visual_cx.simulate_keystrokes(paste_key);
    visual_cx.run_until_parked();

    let (pasted_scroll_y, pasted_max_scroll_y, _) = scroll_metrics(visual_cx);
    assert!(
        pasted_max_scroll_y >= 95.0,
        "pasting 8 lines into max_lines(3) should overflow by ~5 lines (100px), got max={pasted_max_scroll_y}"
    );
    assert!(
        (pasted_scroll_y - pasted_max_scroll_y).abs() <= 1.0,
        "pasting overflowing text from empty state must scroll to bottom: scroll={pasted_scroll_y}, max={pasted_max_scroll_y}"
    );
}

#[gpui::test]
fn text_area_content_padding_applies_to_desired_height_layout_and_scroll(cx: &mut TestAppContext) {
    struct CompactHost {
        area: Entity<TextAreaView>,
        render_count: Cell<usize>,
    }

    impl Render for CompactHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.render_count.set(self.render_count.get() + 1);

            div().w(px(280.0)).child(
                div()
                    .debug_selector(|| "compact-textarea-host".to_string())
                    .w_full()
                    .child(self.area.clone()),
            )
        }
    }

    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let (host, visual_cx) = cx.add_window_view(|_window, cx| {
        let area = cx.new(|cx| {
            TextAreaView::new(cx)
                .frameless(true)
                .content_padding(Edges {
                    top: px(4.0),
                    right: px(10.0),
                    bottom: px(4.0),
                    left: px(4.0),
                })
                .min_lines(1)
                .max_lines(3)
                .placeholder("Ask a side question...")
        });

        CompactHost {
            area,
            render_count: Cell::new(0),
        }
    });
    visual_cx.run_until_parked();

    let area = host.read_with(visual_cx, |h, _| h.area.clone());
    let desired_single = area.read_with(visual_cx, |a, _| f32::from(a.desired_height()));
    assert!(
        (desired_single - 28.0).abs() <= 0.5,
        "single-line compact textarea desired_height should be 28px (4+20+4), got {desired_single}"
    );

    let host_bounds = visual_cx
        .debug_bounds("compact-textarea-host")
        .expect("compact textarea host bounds");
    let text_bounds = area
        .read_with(visual_cx, |a, _| a.text_bounds())
        .expect("compact textarea painted text bounds");
    let top_pad = f32::from(text_bounds.top() - host_bounds.top());
    let bottom_pad = f32::from(host_bounds.bottom() - text_bounds.bottom());
    assert!(
        (top_pad - 4.0).abs() <= 0.5 && (bottom_pad - 4.0).abs() <= 0.5,
        "custom symmetric content_padding must yield 4px top/bottom margins (top={top_pad}, bottom={bottom_pad})"
    );

    let settled = host.read_with(visual_cx, |h, _| h.render_count.get());
    visual_cx.run_until_parked();

    assert_eq!(
        host.read_with(visual_cx, |h, _| h.render_count.get()),
        settled,
        "settled TextAreaView with content_padding must incur zero idle redraws"
    );

    // Overflow past max_lines (3) must clamp desired_height to 68px (3*20+8) and scroll to end.
    area.update_in(visual_cx, |a, window, cx| {
        window.focus(&gpui::Focusable::focus_handle(a, cx), cx);
    });
    visual_cx.run_until_parked();

    for line in 1..=5 {
        visual_cx.simulate_input(&format!("line {line}"));
        if line < 5 {
            visual_cx.simulate_keystrokes("shift-enter");
        }
        visual_cx.run_until_parked();
    }

    let (desired_overflow, scroll_y, max_scroll_y) = area.read_with(visual_cx, |a, _| {
        let handle = a.scroll_handle();
        (
            f32::from(a.desired_height()),
            -f32::from(handle.offset().y),
            f32::from(handle.max_offset().y),
        )
    });

    assert!(
        (desired_overflow - 68.0).abs() <= 0.5,
        "3-line max compact textarea desired_height should clamp to 68px, got {desired_overflow}"
    );
    assert!(
        max_scroll_y >= 35.0 && (scroll_y - max_scroll_y).abs() <= 1.0,
        "overflowing compact textarea must auto-scroll to bottom including pad_bottom: scroll={scroll_y}, max={max_scroll_y}"
    );
}

#[gpui::test]
fn text_area_boundary_navigation_respects_visual_lines_selection_and_ime(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
    let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    let events_sink = Rc::clone(&events);

    let (view, visual_cx) = cx.add_window_view(|_window, cx| {
        let area = cx.new(|cx| TextAreaView::new(cx).min_lines(2).max_lines(4));

        cx.subscribe(&area, move |_this, _area, event: &TextAreaEvent, _cx| {
            let label = match event {
                TextAreaEvent::UpAtEmpty => "up_empty",
                TextAreaEvent::UpAtTop => "up_top",
                TextAreaEvent::DownAtBottom => "down_bottom",
                _ => return,
            };

            events_sink.borrow_mut().push(label);
        })
        .detach();

        struct NarrowHost {
            area: Entity<TextAreaView>,
        }

        impl Render for NarrowHost {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(160.0)).child(self.area.clone())
            }
        }

        NarrowHost { area }
    });
    let area = view.read_with(visual_cx, |host, _| host.area.clone());

    visual_cx.run_until_parked();
    area.update_in(visual_cx, |area, window, cx| {
        window.focus(&gpui::Focusable::focus_handle(area, cx), cx);
        area.set_boundary_navigation_capture(true, true);
    });
    visual_cx.run_until_parked();

    // 1. Empty buffer emits UpAtEmpty (not UpAtTop).
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(events.borrow().as_slice(), &["up_empty"]);
    events.borrow_mut().clear();

    // 2. Soft-wrapped single paragraph: Up from the bottom visual row moves up a visual row
    //    before emitting UpAtTop on the first visual row.
    let wrapped_paragraph =
        "one two three four five six seven eight nine ten eleven twelve thirteen fourteen";
    area.update_in(visual_cx, |area, window, cx| {
        area.set_text(wrapped_paragraph, window, cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();
    assert_eq!(events.borrow().as_slice(), &["down_bottom"]);
    events.borrow_mut().clear();

    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert!(
        events.borrow().is_empty(),
        "Up from a lower visual row of a soft-wrapped paragraph must move vertically first"
    );

    // Move to the start of the wrapped paragraph; now Up must emit UpAtTop.
    area.update_in(visual_cx, |area, window, cx| {
        area.set_text_with_cursor(wrapped_paragraph, true, Some(window), cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(events.borrow().as_slice(), &["up_top"]);
    events.borrow_mut().clear();

    // 3. Explicit multiline text: Up from line 2 moves to line 1 first, next Up emits UpAtTop.
    area.update_in(visual_cx, |area, window, cx| {
        area.set_text("line one\nline two", window, cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert!(events.borrow().is_empty());
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(events.borrow().as_slice(), &["up_top"]);
    events.borrow_mut().clear();

    // 4. Non-empty selection suppresses boundary events.
    visual_cx.simulate_keystrokes("shift-right");
    visual_cx.run_until_parked();
    assert!(area.read_with(visual_cx, |a, _| a.selected_text().is_some()));
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert!(
        events.borrow().is_empty(),
        "Up with an active selection must not emit UpAtTop"
    );

    // 5. Active IME composition suppresses boundary events.
    area.update_in(visual_cx, |area, window, cx| {
        area.set_text("", window, cx);
        gpui::EntityInputHandler::replace_and_mark_text_in_range(
            area, None, "nihao", None, window, cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("up");
    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();
    assert!(
        events.borrow().is_empty(),
        "IME marked text must suppress UpAtTop and DownAtBottom"
    );

    // 6. Disabling boundary capture restores normal vertical movement without boundary events.
    area.update_in(visual_cx, |area, window, cx| {
        area.set_boundary_navigation_capture(false, false);
        area.set_text("hello world", window, cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert!(events.borrow().is_empty());
    assert_eq!(area.read_with(visual_cx, |a, _| a.cursor_offset()), 0);

    // 7. Immediate Up after set_text_with_cursor(..., cursor_at_start = true) before paint
    //    uses logical-line fallback and still emits UpAtTop cleanly.
    area.update_in(visual_cx, |area, window, cx| {
        area.set_boundary_navigation_capture(true, true);
        area.set_text_with_cursor("first line\nsecond line", true, Some(window), cx);
    });
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(events.borrow().as_slice(), &["up_top"]);
}
