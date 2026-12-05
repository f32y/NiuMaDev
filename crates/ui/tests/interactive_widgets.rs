use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{AppContext, EntityInputHandler, TestAppContext, WindowAppearance, div};
use nmt_protocol::state::ResolvedLocale;
use nmt_ui::{
    MAX_TOASTS, OverlayHost, OverlayLayer, SubmitShortcut, TextAreaView, TextInputEvent,
    TextInputView, ToastQueue, ToastTone,
};

#[gpui::test]
fn text_input_supports_cjk_emoji_utf16_ime_and_unmark(cx: &mut TestAppContext) {
    cx.update(|cx| nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En));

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
    cx.update(|cx| nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En));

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
    cx.update(|cx| nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En));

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

#[gpui::test]
fn toast_queue_caps_capacity_and_dismisses_entries(cx: &mut TestAppContext) {
    let queue = cx.new(|_| ToastQueue::new());

    queue.update(cx, |q, cx| {
        for index in 0..(MAX_TOASTS + 2) {
            q.push_with_duration(
                ToastTone::Info,
                format!("Toast {index}"),
                None,
                Duration::ZERO,
                cx,
            );
        }

        assert_eq!(q.entries().len(), MAX_TOASTS);
        assert_eq!(
            q.entries().front().map(|e| e.title.as_ref()),
            Some("Toast 2")
        );

        let first_id = q.entries().front().expect("toast exists").id;

        q.dismiss(first_id, cx);

        assert_eq!(q.entries().len(), MAX_TOASTS - 1);

        q.clear(cx);

        assert!(q.is_empty());
    });
}

#[test]
fn overlay_layer_priorities_are_strictly_ordered_and_host_tracks_slots() {
    let layers = [
        OverlayLayer::Select,
        OverlayLayer::Popover,
        OverlayLayer::ContextMenu,
        OverlayLayer::Dialog,
        OverlayLayer::Lightbox,
        OverlayLayer::Confirm,
        OverlayLayer::Toast,
    ];

    for pair in layers.windows(2) {
        assert!(pair[0].priority() < pair[1].priority());
    }

    let empty = OverlayHost::new();

    assert!(empty.is_empty());

    let populated = empty
        .mount(OverlayLayer::Dialog, div())
        .mount_deferred(OverlayLayer::Popover, div());

    assert!(!populated.is_empty());
}
