use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AppContext, ClipboardEntry, ClipboardItem, Context, Edges, Entity, EntityInputHandler,
    FocusHandle, Image, ImageFormat, InteractiveElement, IntoElement, Modifiers, MouseButton,
    MouseExitEvent, OperatingSystem, ParentElement, Render, ScrollDelta, ScrollEvent, ScrollHandle,
    ScrollSource, SharedString, StatefulInteractiveElement, Styled, StyledText, TestAppContext,
    TouchPhase, VisualTestContext, Window, WindowAppearance, div, point, px, size,
};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Checkbox, CollapsibleReveal,
    ConfirmDialog, ConfirmTone, FileIcon, FileIconId, HorizontalScrollArea, MAX_TOASTS,
    ModalDialog, OverlayHost, OverlayLayer, OverlayMotion, Radio, ScrollArea, Scrollbar,
    SegmentOption, SegmentedControl, SettingRow, SubmitShortcut, TextAreaEvent, TextAreaView,
    TextInputEvent, TextInputView, ToastQueue, ToastTone, ToastViewport, ToggleSwitch,
    ValueStepper, clear_file_icon_cache, render_rotating_chevron,
};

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

struct OverlayLayoutTestView {
    show_modal: bool,
    toasts: Entity<ToastQueue>,
    underlying_clicks: Rc<Cell<usize>>,
}

impl Render for OverlayLayoutTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let clicks = Rc::clone(&self.underlying_clicks);

        let mut host = OverlayHost::new();

        if self.show_modal {
            host = host.mount(
                OverlayLayer::Dialog,
                ModalDialog::new("layout-test-modal")
                    .width(px(460.0))
                    .title("Add Workspace")
                    .body(div().child("Directory path")),
            );
        }

        host = host.mount(OverlayLayer::Toast, ToastViewport::new(self.toasts.clone()));

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .child(div().flex_1().size_full().child(
                div().id("underlying-target").size(px(120.0)).on_mouse_down(
                    MouseButton::Left,
                    move |_event, _window, _cx| {
                        clicks.set(clicks.get() + 1);
                    },
                ),
            ))
            .child(host)
    }
}

#[gpui::test]
fn overlay_host_preserves_full_window_bounds_for_modals_and_toasts(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let clicks = Rc::new(Cell::new(0));
    let toasts = cx.new(|_| ToastQueue::new());

    toasts.update(cx, |queue, cx| {
        queue.push_with_duration(
            ToastTone::Info,
            "Quick search",
            Some("Search across workspaces and conversations.".into()),
            Duration::ZERO,
            cx,
        );
    });

    let clicks_for_view = Rc::clone(&clicks);
    let toasts_for_view = toasts.clone();

    let window = cx.open_window(size(px(1000.0), px(700.0)), |_window, _cx| {
        OverlayLayoutTestView {
            show_modal: false,
            toasts: toasts_for_view,
            underlying_clicks: clicks_for_view,
        }
    });

    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);

    visual_cx.run_until_parked();

    let toast_bounds = visual_cx
        .debug_bounds("toast-viewport")
        .expect("toast viewport should be laid out");

    assert!(
        f32::from(toast_bounds.size.width) >= 320.0,
        "toast viewport must keep full card width, got {toast_bounds:?}"
    );
    assert!(
        f32::from(toast_bounds.origin.x) > 500.0,
        "toast viewport must be anchored on the right side, got {toast_bounds:?}"
    );
    assert!(
        f32::from(toast_bounds.origin.y) < 100.0,
        "toast viewport must be anchored at the top-right corner, got {toast_bounds:?}"
    );

    // Non-modal OverlayHost container must not intercept clicks destined for underlying panes.
    visual_cx.simulate_click(point(px(40.0), px(40.0)), Modifiers::none());

    assert_eq!(clicks.get(), 1);

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.show_modal = true;

            cx.notify();
        })
        .expect("show modal");

    visual_cx.run_until_parked();

    let modal_bounds = visual_cx
        .debug_bounds("modal-card:layout-test-modal")
        .expect("modal card should be laid out");

    assert!(
        f32::from(modal_bounds.size.width) >= 440.0,
        "modal dialog must keep full configured width, got {modal_bounds:?}"
    );
    assert!(
        f32::from(modal_bounds.origin.x) > 200.0,
        "modal dialog must be horizontally centered, got {modal_bounds:?}"
    );
}

struct ToggleSpringTestView {
    checked: bool,
}

impl Render for ToggleSpringTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .p(px(10.0))
            .child(ToggleSwitch::new("anim-toggle", self.checked))
    }
}

#[gpui::test]
fn toggle_switch_animates_thumb_transition_and_respects_reduce_motion(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let window = cx.open_window(size(px(200.0), px(100.0)), |_window, _cx| {
        ToggleSpringTestView { checked: false }
    });

    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);

    visual_cx.run_until_parked();

    let off_x = f32::from(
        visual_cx
            .debug_bounds("toggle-switch-thumb")
            .expect("thumb bounds")
            .origin
            .x,
    );

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.checked = true;

            cx.notify();
        })
        .expect("toggle on");

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));

    let frame_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        frame_callbacks > 0,
        "active toggle spring should schedule animation frames"
    );

    let mid_x = f32::from(
        visual_cx
            .debug_bounds("toggle-switch-thumb")
            .expect("mid-flight thumb bounds")
            .origin
            .x,
    );

    assert!(
        mid_x > off_x + 1.0 && mid_x < off_x + 15.0,
        "toggle thumb should animate mid-flight between {off_x} and {}, got {mid_x}",
        off_x + 16.0
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let settled_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        settled_callbacks, 0,
        "settled toggle spring must not schedule idle frames"
    );

    let on_x = f32::from(
        visual_cx
            .debug_bounds("toggle-switch-thumb")
            .expect("settled thumb bounds")
            .origin
            .x,
    );

    assert!(
        (on_x - (off_x + 16.0)).abs() < 0.5,
        "toggle thumb should settle at {}, got {on_x}",
        off_x + 16.0
    );

    // Enabling reduce_motion snaps directly to the target without intermediate motion.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.checked = false;

            cx.notify();
        })
        .expect("toggle off under reduce_motion");

    visual_cx.run_until_parked();

    let reduced_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        reduced_callbacks, 0,
        "reduce_motion must skip animation frames"
    );

    let snapped_x = f32::from(
        visual_cx
            .debug_bounds("toggle-switch-thumb")
            .expect("snapped thumb bounds")
            .origin
            .x,
    );

    assert!(
        (snapped_x - off_x).abs() < 0.5,
        "reduce_motion should snap thumb back to {off_x}, got {snapped_x}"
    );
}

struct ModalTransitionTestView {
    modal: AnimatedPresence<()>,
    underlying_clicks: Rc<Cell<usize>>,
}

impl Render for ModalTransitionTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let clicks = Rc::clone(&self.underlying_clicks);

        let mut host = OverlayHost::new();

        if let Some((_, is_open)) = self.modal.current() {
            host = host.mount(
                OverlayLayer::Dialog,
                ModalDialog::new("transition-test-modal")
                    .open(is_open)
                    .width(px(420.0))
                    .title("Transition Test")
                    .body(div().child("Scale and fade content")),
            );
        }

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .child(div().flex_1().size_full().child(
                div().id("underlying-button").size(px(100.0)).on_mouse_down(
                    MouseButton::Left,
                    move |_event, _window, _cx| {
                        clicks.set(clicks.get() + 1);
                    },
                ),
            ))
            .child(host)
    }
}

#[gpui::test]
fn modal_transition_animates_enter_exit_reopen_and_respects_reduce_motion(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let clicks = Rc::new(Cell::new(0));
    let clicks_for_view = Rc::clone(&clicks);

    let window = cx.open_window(size(px(900.0), px(640.0)), |_window, _cx| {
        ModalTransitionTestView {
            modal: AnimatedPresence::closed(),
            underlying_clicks: clicks_for_view,
        }
    });

    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("modal-card:transition-test-modal")
            .is_none()
    );

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.modal.open((), cx);
        })
        .expect("open modal");

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("modal-card:transition-test-modal")
            .is_some(),
        "opening modal must mount the dialog card"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let enter_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        enter_callbacks > 0,
        "modal entrance transition should schedule animation frames"
    );

    // Clicking the underlying button while open must be blocked by the modal backdrop.
    visual_cx.simulate_click(point(px(24.0), px(24.0)), Modifiers::none());

    assert_eq!(clicks.get(), 0);

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(450));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled modal entrance must not schedule idle frames"
    );

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.modal
                .close(OverlayMotion::DIALOG_EXIT_DURATION, |v| &mut v.modal, cx);
        })
        .expect("close modal");

    visual_cx.run_until_parked();

    let (still_open, still_mounted) = window
        .read_with(&visual_cx, |view, _| {
            (view.modal.is_open(), view.modal.is_mounted())
        })
        .expect("read modal presence");

    assert!(!still_open);
    assert!(
        still_mounted,
        "closing modal should stay mounted while playing its exit transition"
    );
    assert!(
        visual_cx
            .debug_bounds("modal-card:transition-test-modal")
            .is_some()
    );

    // Exiting modal backdrop must not block clicks to underlying panes.
    visual_cx.simulate_click(point(px(24.0), px(24.0)), Modifiers::none());

    assert_eq!(clicks.get(), 1);

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let exit_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        exit_callbacks > 0,
        "modal exit transition should schedule animation frames"
    );

    // Reopening mid-exit cancels the pending unmount timer.
    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.modal.open((), cx);
        })
        .expect("reopen modal mid-exit");

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(100));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let (reopened_open, reopened_mounted) = window
        .read_with(&visual_cx, |view, _| {
            (view.modal.is_open(), view.modal.is_mounted())
        })
        .expect("read reopened presence");

    assert!(reopened_open && reopened_mounted);

    // Cleanly close and wait past the exit window so the dialog unmounts.
    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.modal
                .close(OverlayMotion::DIALOG_EXIT_DURATION, |v| &mut v.modal, cx);
        })
        .expect("close modal cleanly");

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "unmounted modal must not leave pending animation frames"
    );

    let (final_open, final_mounted) = window
        .read_with(&visual_cx, |view, _| {
            (view.modal.is_open(), view.modal.is_mounted())
        })
        .expect("read final presence");

    assert!(!final_open);
    assert!(!final_mounted);
    assert!(
        visual_cx
            .debug_bounds("modal-card:transition-test-modal")
            .is_none()
    );

    // With reduce_motion enabled, opening snaps without frames and closing unmounts immediately.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.modal.open((), cx);
        })
        .expect("open under reduce_motion");

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must skip modal entrance frames"
    );

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.modal
                .close(OverlayMotion::DIALOG_EXIT_DURATION, |v| &mut v.modal, cx);
        })
        .expect("close under reduce_motion");

    visual_cx.run_until_parked();

    let reduced_mounted = window
        .read_with(&visual_cx, |view, _| view.modal.is_mounted())
        .expect("read reduced presence");

    assert!(
        !reduced_mounted,
        "reduce_motion must unmount closing modals immediately"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
}

#[gpui::test]
fn toast_queue_keeps_exiting_entry_until_exit_duration_and_snaps_under_reduce_motion(
    cx: &mut TestAppContext,
) {
    let queue = cx.new(|_| ToastQueue::new());

    let id = queue.update(cx, |q, cx| {
        q.push_with_duration(ToastTone::Info, "Saved", None, Duration::ZERO, cx)
    });

    queue.update(cx, |q, cx| q.dismiss(id, cx));

    cx.run_until_parked();

    queue.read_with(cx, |q, _| {
        assert!(q.is_empty());
        assert!(q.has_visible_entries());
    });

    cx.background_executor
        .advance_clock(OverlayMotion::TOAST_EXIT_DURATION + Duration::from_millis(20));

    cx.run_until_parked();

    queue.read_with(cx, |q, _| {
        assert!(!q.has_visible_entries());
    });

    cx.update(|cx| cx.set_reduce_motion(true));

    let id2 = queue.update(cx, |q, cx| {
        q.push_with_duration(ToastTone::Success, "Instant", None, Duration::ZERO, cx)
    });

    queue.update(cx, |q, cx| q.dismiss(id2, cx));

    queue.read_with(cx, |q, _| {
        assert!(!q.has_visible_entries());
    });
}

struct CheckboxSpringTestView {
    checked: bool,
}

impl Render for CheckboxSpringTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .p(px(12.0))
            .child(Checkbox::new("anim-checkbox", self.checked).label("Confirm"))
    }
}

#[gpui::test]
fn checkbox_animates_stroke_draw_in_and_respects_reduce_motion(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let window = cx.open_window(size(px(260.0), px(100.0)), |_window, _cx| {
        CheckboxSpringTestView { checked: false }
    });

    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("checkbox-mark").is_none());
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.checked = true;

            cx.notify();
        })
        .expect("check checkbox");

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(36));

    let check_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        check_frames > 0,
        "checking Checkbox should schedule spring animation frames"
    );
    assert!(
        visual_cx.debug_bounds("checkbox-mark").is_some(),
        "vector checkmark should appear while drawing in"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(450));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled Checkbox must not schedule idle frames"
    );
    assert!(visual_cx.debug_bounds("checkbox-mark").is_some());

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.checked = false;

            cx.notify();
        })
        .expect("uncheck checkbox");

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(36));

    let uncheck_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        uncheck_frames > 0,
        "unchecking Checkbox should schedule reverse spring frames"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(450));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
    assert!(visual_cx.debug_bounds("checkbox-mark").is_none());

    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.checked = true;

            cx.notify();
        })
        .expect("check under reduce_motion");

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must skip Checkbox animation frames"
    );
    assert!(visual_cx.debug_bounds("checkbox-mark").is_some());
}

struct RadioSpringTestView {
    selected: usize,
}

impl Render for RadioSpringTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .gap(px(16.0))
            .p(px(12.0))
            .child(Radio::new("anim-radio-0", "Default", self.selected == 0))
            .child(Radio::new("anim-radio-1", "Auto", self.selected == 1))
    }
}

#[gpui::test]
fn radio_animates_spring_dot_pop_and_respects_reduce_motion(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let window = cx.open_window(size(px(320.0), px(100.0)), |_window, _cx| {
        RadioSpringTestView { selected: 0 }
    });

    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
    assert!(visual_cx.debug_bounds("radio-dot").is_some());

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.selected = 1;

            cx.notify();
        })
        .expect("select second radio");

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(36));

    let frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        frames > 0,
        "switching Radio selection should schedule dot spring frames"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(450));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled Radio controls must not schedule idle frames"
    );

    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.selected = 0;

            cx.notify();
        })
        .expect("switch radio under reduce_motion");

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must skip Radio animation frames"
    );
}

struct SegmentedSpringTestView {
    selected: usize,
}

impl Render for SegmentedSpringTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().p(px(12.0)).child(SegmentedControl::new(
            "anim-seg",
            vec![
                SegmentOption::text("Enter"),
                SegmentOption::text("Cmd+Enter"),
            ],
            self.selected,
        ))
    }
}

#[gpui::test]
fn segmented_control_slides_and_resizes_pill_with_reduce_motion(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let window = cx.open_window(size(px(360.0), px(100.0)), |_window, _cx| {
        SegmentedSpringTestView { selected: 0 }
    });

    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "initial SegmentedControl mount must start settled"
    );

    let initial_pill = visual_cx
        .debug_bounds("segmented-pill:anim-seg")
        .expect("initial segmented pill bounds");

    let x0 = f32::from(initial_pill.origin.x);
    let w0 = f32::from(initial_pill.size.width);

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.selected = 1;

            cx.notify();
        })
        .expect("select second segment");

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(40));

    let frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        frames > 0,
        "switching SegmentedControl should schedule sliding pill frames"
    );

    let mid_pill = visual_cx
        .debug_bounds("segmented-pill:anim-seg")
        .expect("mid-flight segmented pill bounds");

    let mid_x = f32::from(mid_pill.origin.x);
    let mid_w = f32::from(mid_pill.size.width);

    assert!(
        mid_x > x0 + 2.0,
        "pill x should slide right mid-flight: x0={x0}, mid_x={mid_x}"
    );
    assert!(
        mid_w > w0 + 2.0,
        "pill width should expand mid-flight for wider label: w0={w0}, mid_w={mid_w}"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(450));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled SegmentedControl must not schedule idle frames"
    );

    let settled_pill = visual_cx
        .debug_bounds("segmented-pill:anim-seg")
        .expect("settled segmented pill bounds");

    let x1 = f32::from(settled_pill.origin.x);
    let w1 = f32::from(settled_pill.size.width);

    assert!(
        x1 > mid_x,
        "pill should finish sliding past mid_x={mid_x} to x1={x1}"
    );
    assert!(
        w1 > w0 + 10.0,
        "pill should match wider Cmd+Enter segment: w0={w0}, w1={w1}"
    );

    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.selected = 0;

            cx.notify();
        })
        .expect("switch segment under reduce_motion");

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must skip SegmentedControl animation frames"
    );

    let snapped_pill = visual_cx
        .debug_bounds("segmented-pill:anim-seg")
        .expect("snapped segmented pill bounds");

    assert!(
        (f32::from(snapped_pill.origin.x) - x0).abs() < 0.5,
        "reduce_motion must snap pill x back to {x0}, got {:?}",
        snapped_pill.origin.x
    );
    assert!(
        (f32::from(snapped_pill.size.width) - w0).abs() < 0.5,
        "reduce_motion must snap pill width back to {w0}, got {:?}",
        snapped_pill.size.width
    );
}

struct SegmentedStableWidthView {
    selected: usize,
}

impl Render for SegmentedStableWidthView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .justify_end()
            .w(px(520.0))
            .p(px(12.0))
            .child(SegmentedControl::new(
                "stable-seg",
                vec![
                    SegmentOption::text("Queue"),
                    SegmentOption::text("Send Immediately"),
                ],
                self.selected,
            ))
    }
}

#[gpui::test]
fn segmented_control_preserves_exact_bounds_when_active_option_changes(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let window = cx.add_window(|_window, _cx| SegmentedStableWidthView { selected: 0 });

    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);

    visual_cx.run_until_parked();

    let item0_before = visual_cx
        .debug_bounds("segmented-item:stable-seg:0")
        .expect("item 0 bounds before toggle");

    let item1_before = visual_cx
        .debug_bounds("segmented-item:stable-seg:1")
        .expect("item 1 bounds before toggle");

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.selected = 1;

            cx.notify();
        })
        .expect("toggle segmented selection");

    visual_cx.run_until_parked();

    let item0_after = visual_cx
        .debug_bounds("segmented-item:stable-seg:0")
        .expect("item 0 bounds after toggle");

    let item1_after = visual_cx
        .debug_bounds("segmented-item:stable-seg:1")
        .expect("item 1 bounds after toggle");

    assert_eq!(item0_before.origin.x, item0_after.origin.x);
    assert_eq!(item0_before.size.width, item0_after.size.width);
    assert_eq!(item1_before.origin.x, item1_after.origin.x);
    assert_eq!(item1_before.size.width, item1_after.size.width);
}

#[gpui::test]
fn collapsible_reveal_animates_expand_collapse_reopen_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    struct RevealHarness {
        disclosure: AnimatedDisclosureSet,
    }

    impl Render for RevealHarness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let key = SharedString::from("section-1");
            let is_open = self.disclosure.is_open(&key);
            let is_mounted = self.disclosure.is_mounted(&key);
            let initial_open = self.disclosure.initial_open(&key);

            let mut root = div().flex().flex_col().w(px(360.0)).p(px(16.0)).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(28.0))
                    .child("Section")
                    .child(render_rotating_chevron(
                        "reveal-test-chevron",
                        is_open,
                        px(12.0),
                        cx.theme().fg_muted,
                    )),
            );

            if is_mounted {
                let body = div()
                    .debug_selector(|| "reveal-test-body".to_string())
                    .w_full()
                    .h(px(120.0));

                root = root.child(
                    div()
                        .w_full()
                        .debug_selector(|| "reveal-test-wrapper".to_string())
                        .child(
                            CollapsibleReveal::new("reveal-test", is_open, body)
                                .initial_open(initial_open),
                        ),
                );
            }

            root
        }
    }

    let window = cx.add_window(|_window, _cx| RevealHarness {
        disclosure: AnimatedDisclosureSet::new(),
    });

    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("reveal-test-wrapper").is_none());

    // Open: starts at 0px height and animates smoothly to 120px.
    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.disclosure.toggle(
                SharedString::from("section-1"),
                |v| &mut v.disclosure,
                |_v, _key, _cx| {},
                cx,
            );

            cx.notify();
        })
        .expect("open collapsible");

    visual_cx.run_until_parked();

    let h0 = f32::from(
        visual_cx
            .debug_bounds("reveal-test-wrapper")
            .expect("frame 0 wrapper bounds")
            .size
            .height,
    );

    assert!(h0 <= 0.5, "open transition must start from 0px, got {h0}");

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(60));

    let enter_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        enter_callbacks > 0,
        "opening collapsible must schedule spring frames"
    );

    let mid_h = f32::from(
        visual_cx
            .debug_bounds("reveal-test-wrapper")
            .expect("mid-expand wrapper bounds")
            .size
            .height,
    );

    assert!(
        mid_h > 5.0 && mid_h < 115.0,
        "mid-expand height should be strictly between 0 and 120, got {mid_h}"
    );
    assert!(
        visual_cx.debug_bounds("reveal-test-body").is_some(),
        "body should be painted once reveal opens"
    );

    // Advance until settled open.
    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let settled_h = f32::from(
        visual_cx
            .debug_bounds("reveal-test-wrapper")
            .expect("settled wrapper bounds")
            .size
            .height,
    );

    assert!(
        (settled_h - 120.0).abs() < 1.0,
        "settled height must equal natural 120px, got {settled_h}"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled reveal must not schedule idle frames"
    );

    // Close: stays mounted mid-exit while height shrinks, then reverses smoothly on rapid reopen.
    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.disclosure.toggle(
                SharedString::from("section-1"),
                |v| &mut v.disclosure,
                |_v, _key, _cx| {},
                cx,
            );

            cx.notify();
        })
        .expect("close collapsible");

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(48));

    let exit_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(exit_callbacks > 0);

    let closing_h = f32::from(
        visual_cx
            .debug_bounds("reveal-test-wrapper")
            .expect("closing wrapper bounds")
            .size
            .height,
    );

    assert!(
        closing_h > 2.0 && closing_h < 115.0,
        "mid-collapse height should shrink smoothly, got {closing_h}"
    );

    // Rapid reopen mid-collapse cancels unmount and restores full height.
    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.disclosure.toggle(
                SharedString::from("section-1"),
                |v| &mut v.disclosure,
                |_v, _key, _cx| {},
                cx,
            );

            cx.notify();
        })
        .expect("reopen mid-collapse");

    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    let reopened_h = f32::from(
        visual_cx
            .debug_bounds("reveal-test-wrapper")
            .expect("reopened wrapper bounds")
            .size
            .height,
    );

    assert!(
        (reopened_h - 120.0).abs() < 1.0,
        "reopened height must return to 120px, got {reopened_h}"
    );

    // Close cleanly and wait past EXIT_DURATION so the body unmounts.
    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.disclosure.toggle(
                SharedString::from("section-1"),
                |v| &mut v.disclosure,
                |_v, _key, _cx| {},
                cx,
            );

            cx.notify();
        })
        .expect("close cleanly");

    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    assert!(
        visual_cx.debug_bounds("reveal-test-wrapper").is_none(),
        "collapsed reveal subtree must unmount after EXIT_DURATION"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled collapsed reveal and chevron must not schedule idle frames"
    );

    // Under reduce_motion, open and close snap immediately without frames or exit timers.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.disclosure.toggle(
                SharedString::from("section-1"),
                |v| &mut v.disclosure,
                |_v, _key, _cx| {},
                cx,
            );

            cx.notify();
        })
        .expect("open under reduce_motion");

    visual_cx.run_until_parked();

    let snapped_h = f32::from(
        visual_cx
            .debug_bounds("reveal-test-wrapper")
            .expect("snapped open bounds")
            .size
            .height,
    );

    assert!((snapped_h - 120.0).abs() < 1.0);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    window
        .update(&mut visual_cx, |view, _window, cx| {
            view.disclosure.toggle(
                SharedString::from("section-1"),
                |v| &mut v.disclosure,
                |_v, _key, _cx| {},
                cx,
            );

            cx.notify();
        })
        .expect("close under reduce_motion");

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("reveal-test-wrapper").is_none(),
        "reduce_motion close must unmount immediately"
    );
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

struct ConfirmDialogTestView {
    focus_handle: FocusHandle,
    tone: ConfirmTone,
    checked: bool,
    confirmed: Rc<Cell<usize>>,
    cancelled: Rc<Cell<usize>>,
}

impl Render for ConfirmDialogTestView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let confirmed = Rc::clone(&self.confirmed);
        let cancelled = Rc::clone(&self.cancelled);
        let entity = cx.entity().clone();

        let dialog = ConfirmDialog::new("test-confirm", "Confirm Action", "Proceed with change?")
            .tone(self.tone)
            .focus_handle(self.focus_handle.clone())
            .checkbox(
                "Don't ask again",
                self.checked,
                move |&next, _window, cx| {
                    entity.update(cx, |this, cx| {
                        this.checked = next;

                        cx.notify();
                    });
                },
            )
            .on_confirm(move |_window, _cx| {
                confirmed.set(confirmed.get() + 1);
            })
            .on_cancel(move |_window, _cx| {
                cancelled.set(cancelled.get() + 1);
            });

        div().size_full().child(dialog)
    }
}

#[gpui::test]
fn confirm_dialog_supports_tone_checkbox_platform_order_and_safe_enter_default(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let confirmed = Rc::new(Cell::new(0usize));
    let cancelled = Rc::new(Cell::new(0usize));
    let confirmed_ref = Rc::clone(&confirmed);
    let cancelled_ref = Rc::clone(&cancelled);

    let (view, visual_cx) = cx.add_window_view(move |window, cx| {
        let focus_handle = cx.focus_handle();

        window.focus(&focus_handle, cx);

        ConfirmDialogTestView {
            focus_handle,
            tone: ConfirmTone::Danger,
            checked: false,
            confirmed: confirmed_ref,
            cancelled: cancelled_ref,
        }
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("confirm-tone-icon:test-confirm")
            .is_some(),
        "Danger confirm dialog must render a semantic header icon"
    );

    let checkbox_bounds = visual_cx
        .debug_bounds("confirm-checkbox:test-confirm")
        .expect("checkbox bounds");

    visual_cx.simulate_click(checkbox_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(view.read_with(visual_cx, |v, _| v.checked));

    let ok_bounds = visual_cx
        .debug_bounds("confirm-ok:test-confirm")
        .expect("confirm button bounds");

    let cancel_bounds = visual_cx
        .debug_bounds("confirm-cancel:test-confirm")
        .expect("cancel button bounds");

    let os = visual_cx.update(|_window, cx| cx.platform_info().os);

    if os == OperatingSystem::Windows {
        assert!(
            ok_bounds.origin.x < cancel_bounds.origin.x,
            "Windows confirm dialogs place Confirm left of Cancel"
        );
    } else {
        assert!(
            cancel_bounds.origin.x < ok_bounds.origin.x,
            "macOS and Linux confirm dialogs place Cancel left of Confirm"
        );
    }

    // Danger dialogs default Enter to Cancel to avoid accidental deletion.
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    assert_eq!(confirmed.get(), 0);
    assert_eq!(cancelled.get(), 1);

    // Warning and Neutral dialogs confirm on Enter.
    view.update(visual_cx, |this, cx| {
        this.tone = ConfirmTone::Warning;

        cx.notify();
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("confirm-tone-icon:test-confirm")
            .is_some(),
        "Warning confirm dialog must render a semantic header icon"
    );

    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    assert_eq!(confirmed.get(), 1);
    assert_eq!(cancelled.get(), 1);
}

struct AutoHideScrollbarTestView {
    scroll_handle: ScrollHandle,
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
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let (view, visual_cx) = cx.add_window_view(|_window, _cx| NarrowScrollbarTestView {
        scroll_handle: ScrollHandle::new(),
        height_px: 0.0,
    });

    // Zero-height overflowing container previously panicked with clamp(28.0, 1.0).
    visual_cx.run_until_parked();

    // Narrow track shorter than MIN_THUMB_LENGTH + insets (36px) must also render safely.
    view.update(visual_cx, |this, cx| {
        this.height_px = 20.0;

        cx.notify();
    });

    visual_cx.run_until_parked();
}

impl Render for AutoHideScrollbarTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id("auto-hide-scroll-area")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(div().w_full().h(px(1600.0))),
            )
            .child(
                Scrollbar::vertical(self.scroll_handle.clone())
                    .auto_hide(Scrollbar::DEFAULT_AUTO_HIDE_DELAY),
            )
    }
}

#[gpui::test]
fn auto_hide_scrollbar_fades_on_scroll_and_hover_with_timeout(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let (_view, visual_cx) = cx.add_window_view(|_window, _cx| AutoHideScrollbarTestView {
        scroll_handle: ScrollHandle::new(),
    });

    visual_cx.run_until_parked();

    let viewport = visual_cx.update(|window, _| window.viewport_size());

    let thumb_alpha = |vcx: &mut VisualTestContext| -> Option<f32> {
        vcx.update(|window, _| {
            let scale = window.scale_factor();
            let expected_width = 6.0 * scale;
            let min_right = (f32::from(viewport.width) - 6.0) * scale;

            window
                .painted_quads()
                .iter()
                .find(|q| {
                    (q.bounds.size.width.0 - expected_width).abs() < 1.0
                        && q.bounds.right().0 >= min_right
                })
                .and_then(|q| q.background.as_solid().map(|color| color.a))
        })
    };

    let advance_frames = |vcx: &mut VisualTestContext, count: usize, step_ms: u64| {
        for _ in 0..count {
            vcx.background_executor
                .advance_clock(Duration::from_millis(step_ms));

            let _ = vcx.update(|window, cx| window.simulate_next_frame(cx));

            vcx.run_until_parked();
        }
    };

    // Hidden by default with zero idle frames.
    assert_eq!(thumb_alpha(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // Wheel scrolling fades the scrollbar in smoothly to full idle alpha.
    visual_cx.simulate_event(ScrollEvent {
        position: point(px(120.0), px(120.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    advance_frames(visual_cx, 1, 50);

    let mid_fade_in = thumb_alpha(visual_cx).expect("scrollbar should fade in after scroll");

    advance_frames(visual_cx, 4, 50);

    let settled_scroll_alpha = thumb_alpha(visual_cx).expect("scrollbar settled visible");

    assert!(
        mid_fade_in > 0.0 && mid_fade_in < settled_scroll_alpha,
        "scrollbar should ramp up smoothly during fade-in ({mid_fade_in} vs {settled_scroll_alpha})"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // Still visible before 2s timeout, then smoothly fades out once 2s elapses.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1500));

    visual_cx.run_until_parked();

    assert_eq!(thumb_alpha(visual_cx), Some(settled_scroll_alpha));

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(300));

    visual_cx.run_until_parked();

    // Even mid-fade, pacing uses a single deduplicated timer instead of busy-waiting on_next_frame.
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    advance_frames(visual_cx, 1, 70);

    let mid_fade_out = thumb_alpha(visual_cx).expect("scrollbar should still be fading out");

    assert!(
        mid_fade_out > 0.0 && mid_fade_out < settled_scroll_alpha,
        "scrollbar should fade out smoothly ({mid_fade_out} vs {settled_scroll_alpha})"
    );

    advance_frames(visual_cx, 6, 70);

    assert_eq!(
        thumb_alpha(visual_cx),
        None,
        "scrollbar must hide completely after fade-out finishes"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // Hovering the right-edge track reveals the scrollbar and keeps it visible beyond 2s.
    let track_pos = point(viewport.width - px(5.0), px(120.0));

    visual_cx.simulate_mouse_move(track_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    advance_frames(visual_cx, 5, 45);

    let hover_alpha = thumb_alpha(visual_cx).expect("scrollbar visible while hovered");

    assert!(hover_alpha >= settled_scroll_alpha);

    visual_cx
        .background_executor
        .advance_clock(Duration::from_secs(3));

    visual_cx.run_until_parked();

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

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(2100));

    visual_cx.run_until_parked();

    advance_frames(visual_cx, 8, 60);

    assert_eq!(thumb_alpha(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
}

struct ScrollOnlyScrollbarTestView {
    scroll_handle: ScrollHandle,
}

impl Render for ScrollOnlyScrollbarTestView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .id("scroll-only-area")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(div().w_full().h(px(1600.0))),
            )
            .child(
                Scrollbar::vertical(self.scroll_handle.clone())
                    .thumb_edge_inset(px(1.0))
                    .auto_hide(Duration::from_secs(1))
                    .reveal_on_hover(false),
            )
    }
}

#[gpui::test]
fn scroll_only_scrollbar_respects_edge_inset_ignores_hidden_hover_and_holds_hover_while_visible(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let (view, visual_cx) = cx.add_window_view(|_window, _cx| ScrollOnlyScrollbarTestView {
        scroll_handle: ScrollHandle::new(),
    });

    visual_cx.run_until_parked();

    let viewport = visual_cx.update(|window, _| window.viewport_size());

    let thumb_quad = |vcx: &mut VisualTestContext| -> Option<(f32, f32, f32)> {
        vcx.update(|window, _| {
            let scale = window.scale_factor();
            let expected_width = 6.0 * scale;
            let min_right = (f32::from(viewport.width) - 4.0) * scale;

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
    };

    let advance_frames = |vcx: &mut VisualTestContext, count: usize, step_ms: u64| {
        for _ in 0..count {
            vcx.background_executor
                .advance_clock(Duration::from_millis(step_ms));

            let _ = vcx.update(|window, cx| window.simulate_next_frame(cx));

            vcx.run_until_parked();
        }
    };

    // 1. Hidden at rest with zero idle frames.
    assert_eq!(thumb_quad(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // 2. Hovering or clicking the hidden right-edge track must neither reveal nor jump scroll.
    let track_pos = point(viewport.width - px(4.0), px(220.0));

    visual_cx.simulate_mouse_move(track_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    advance_frames(visual_cx, 4, 50);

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
    visual_cx.simulate_event(ScrollEvent {
        position: point(px(120.0), px(120.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

    advance_frames(visual_cx, 1, 50);

    let (_, _, mid_fade_in) = thumb_quad(visual_cx).expect("thumb fades in after scroll");

    advance_frames(visual_cx, 4, 50);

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
    visual_cx.simulate_mouse_move(track_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1500));

    visual_cx.run_until_parked();

    let (_, _, hover_alpha) =
        thumb_quad(visual_cx).expect("hovering an already-visible thumb must hold it open");

    assert!(hover_alpha >= settled_alpha);

    // 5. Leaving the track starts the 1s timeout, then smoothly fades out to hidden.
    visual_cx.simulate_mouse_move(point(px(80.0), px(120.0)), None, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(750));

    visual_cx.run_until_parked();

    assert!(
        thumb_quad(visual_cx).is_some(),
        "thumb should stay visible before 1s inactivity timeout expires"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(350));

    visual_cx.run_until_parked();

    advance_frames(visual_cx, 1, 70);

    let (_, _, mid_fade_out) = thumb_quad(visual_cx).expect("thumb should still be fading out");

    assert!(
        mid_fade_out > 0.0 && mid_fade_out < settled_alpha,
        "thumb should fade out smoothly ({mid_fade_out} vs {settled_alpha})"
    );

    advance_frames(visual_cx, 6, 70);

    assert_eq!(thumb_quad(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // 6. Once hidden again, sweeping across the track does not pop the scrollbar back in.
    visual_cx.simulate_mouse_move(track_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    advance_frames(visual_cx, 3, 50);

    assert_eq!(thumb_quad(visual_cx), None);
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
fn value_stepper_renders_reset_on_left_without_shifting_step_buttons(cx: &mut TestAppContext) {
    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    struct StepperHarness {
        value: i32,
    }

    impl Render for StepperHarness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let value = self.value;

            div().w(px(420.0)).child(
                SettingRow::new("Font size").control(
                    ValueStepper::new("test-stepper", format!("{value} px"))
                        .decrement_disabled(value <= 10)
                        .increment_disabled(value >= 20)
                        .on_decrement(cx.listener(|this, _ev, _window, cx| {
                            this.value -= 1;

                            cx.notify();
                        }))
                        .on_increment(cx.listener(|this, _ev, _window, cx| {
                            this.value += 1;

                            cx.notify();
                        }))
                        .show_reset(value != 14)
                        .on_reset(cx.listener(|this, _ev, _window, cx| {
                            this.value = 14;

                            cx.notify();
                        })),
                ),
            )
        }
    }

    let (view, visual_cx) = cx.add_window_view(|_window, _cx| StepperHarness { value: 14 });

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("test-stepper-reset").is_none());

    let dec_before = visual_cx
        .debug_bounds("test-stepper-dec")
        .expect("dec button bounds");

    let inc_before = visual_cx
        .debug_bounds("test-stepper-inc")
        .expect("inc button bounds");

    // Click `+` twice at the exact same screen coordinate: the second click must still hit `+`.
    let inc_center = inc_before.center();

    visual_cx.simulate_mouse_down(inc_center, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(inc_center, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(view.read_with(visual_cx, |v, _| v.value), 15);

    let reset_bounds = visual_cx
        .debug_bounds("test-stepper-reset")
        .expect("reset button should appear after value changes");

    let dec_after = visual_cx
        .debug_bounds("test-stepper-dec")
        .expect("dec button bounds after increment");

    let inc_after = visual_cx
        .debug_bounds("test-stepper-inc")
        .expect("inc button bounds after increment");

    assert!(reset_bounds.right() < dec_after.left());
    assert!((dec_after.origin.x - dec_before.origin.x).abs() < px(0.5));
    assert!((inc_after.origin.x - inc_before.origin.x).abs() < px(0.5));

    visual_cx.simulate_mouse_down(inc_center, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(inc_center, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(view.read_with(visual_cx, |v, _| v.value), 16);

    // Clicking reset restores the default and hides the reset button again.
    let reset_center = reset_bounds.center();

    visual_cx.simulate_mouse_down(reset_center, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(reset_center, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(view.read_with(visual_cx, |v, _| v.value), 14);
    assert!(visual_cx.debug_bounds("test-stepper-reset").is_none());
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

            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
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

    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let wide_handle = ScrollHandle::new();
    let fit_handle = ScrollHandle::new();

    let (view, visual_cx) = cx.add_window_view(|_window, _cx| HorizontalHost {
        wide_handle: wide_handle.clone(),
        fit_handle: fit_handle.clone(),
        render_count: Cell::new(0),
    });

    visual_cx.run_until_parked();

    let max_x = f32::from(wide_handle.max_offset().x);

    assert!(
        max_x >= 490.0,
        "800px content inside 300px viewport should overflow horizontally by ~500px, got {max_x}"
    );
    assert!(
        f32::from(fit_handle.max_offset().x) <= 0.5,
        "180px content inside 300px viewport must not overflow horizontally"
    );

    let wide_bounds = visual_cx
        .debug_bounds("test-wide-hscroll")
        .expect("wide HorizontalScrollArea bounds");

    let fit_bounds = visual_cx
        .debug_bounds("test-fit-hscroll")
        .expect("fit HorizontalScrollArea bounds");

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
    let track_right = point(wide_bounds.right() - px(16.0), track_y);

    visual_cx.simulate_mouse_down(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let after_right_click_x = -f32::from(wide_handle.offset().x);

    assert!(
        after_right_click_x > max_x * 0.6,
        "clicking right end of horizontal scrollbar track must scroll right, got {after_right_click_x} / {max_x}"
    );

    // 2. Dragging the thumb leftwards scrolls back toward the left edge.
    let drag_start = point(wide_bounds.right() - px(24.0), track_y);
    let drag_end = point(wide_bounds.left() + px(16.0), track_y);

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let after_drag_left_x = -f32::from(wide_handle.offset().x);

    assert!(
        after_drag_left_x <= 24.0,
        "dragging horizontal thumb back to left should return near 0, got {after_drag_left_x}"
    );

    // 3. Shift + vertical wheel scrolls horizontally when OS reports vertical delta only.
    visual_cx.simulate_event(ScrollEvent {
        position: wide_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::none()
        },
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();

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
            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .w(px(300.0))
                .child(
                    HorizontalScrollArea::new("test-wide-code-hscroll")
                        .handle(self.wide_code_handle.clone())
                        .debug_selector(|| "test-wide-code-hscroll".to_string())
                        .child(
                            div()
                                .min_w_full()
                                .whitespace_nowrap()
                                .px(px(12.0))
                                .py(px(10.0))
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
                                .px(px(12.0))
                                .py(px(10.0))
                                .child(StyledText::new("short")),
                        ),
                )
                .child(
                    HorizontalScrollArea::new("test-table-min-w-hscroll")
                        .handle(self.table_handle.clone())
                        .debug_selector(|| "test-table-min-w-hscroll".to_string())
                        .child(
                            div().flex().flex_col().w_full().min_w(px(500.0)).child(
                                div()
                                    .w_full()
                                    .child(StyledText::new(self.long_cell.clone())),
                            ),
                        ),
                )
        }
    }

    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let wide_code_handle = ScrollHandle::new();
    let short_code_handle = ScrollHandle::new();
    let table_handle = ScrollHandle::new();
    let wide_code = SharedString::from("0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_".repeat(8));

    let long_cell = SharedString::from(
        "wrapping table cell text that must stay within min_w instead of expanding to max-content "
            .repeat(6),
    );

    let (_view, visual_cx) = cx.add_window_view(|_window, _cx| LayoutModesHost {
        wide_code_handle: wide_code_handle.clone(),
        short_code_handle: short_code_handle.clone(),
        table_handle: table_handle.clone(),
        wide_code,
        long_cell,
    });

    visual_cx.run_until_parked();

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

    let wide_code_bounds = visual_cx
        .debug_bounds("test-wide-code-hscroll")
        .expect("wide code HorizontalScrollArea bounds");

    let short_code_bounds = visual_cx
        .debug_bounds("test-short-code-hscroll")
        .expect("short code HorizontalScrollArea bounds");

    assert!(
        f32::from(wide_code_bounds.size.height) > f32::from(short_code_bounds.size.height) + 6.0,
        "overflowing code block must reserve bottom scrollbar track height (wide={} vs short={})",
        f32::from(wide_code_bounds.size.height),
        f32::from(short_code_bounds.size.height)
    );

    let track_right = point(
        wide_code_bounds.right() - px(16.0),
        wide_code_bounds.bottom() - px(6.0),
    );

    visual_cx.simulate_mouse_down(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(track_right, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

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

            let overflow_rows = (0..10).map(|idx| {
                div()
                    .w_full()
                    .h(px(30.0))
                    .flex_shrink_0()
                    .child(format!("overflow row {idx}"))
            });

            let keyed_rows = (0..8).map(|idx| {
                div()
                    .w_full()
                    .h(px(30.0))
                    .flex_shrink_0()
                    .child(format!("keyed row {idx}"))
            });

            div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .w(px(300.0))
                .child(
                    ScrollArea::keyed("test-vscroll-overflow")
                        .handle(self.overflow_handle.clone())
                        .debug_selector(|| "test-vscroll-overflow".to_string())
                        .max_h(px(120.0))
                        .p(px(8.0))
                        .children(overflow_rows),
                )
                .child(
                    ScrollArea::keyed("test-vscroll-fit")
                        .handle(self.fit_handle.clone())
                        .debug_selector(|| "test-vscroll-fit".to_string())
                        .max_h(px(120.0))
                        .p(px(8.0))
                        .child(div().w_full().h(px(30.0)).child("single row")),
                )
                .child(
                    ScrollArea::keyed("test-vscroll-keyed-only")
                        .debug_selector(|| "test-vscroll-keyed-only".to_string())
                        .max_h(px(100.0))
                        .children(keyed_rows),
                )
        }
    }

    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let overflow_handle = ScrollHandle::new();
    let fit_handle = ScrollHandle::new();

    let (view, visual_cx) = cx.add_window_view(|_window, _cx| VerticalScrollHost {
        overflow_handle: overflow_handle.clone(),
        fit_handle: fit_handle.clone(),
        render_count: Cell::new(0),
    });

    visual_cx.run_until_parked();

    let overflow_bounds = visual_cx
        .debug_bounds("test-vscroll-overflow")
        .expect("overflowing keyed ScrollArea bounds");

    let fit_bounds = visual_cx
        .debug_bounds("test-vscroll-fit")
        .expect("fitting keyed ScrollArea bounds");

    let keyed_only_bounds = visual_cx
        .debug_bounds("test-vscroll-keyed-only")
        .expect("internal-handle keyed ScrollArea bounds");

    assert!(
        (f32::from(overflow_bounds.size.height) - 120.0).abs() <= 1.0,
        "overflowing ScrollArea::keyed must clamp to max_h(120), got {}",
        f32::from(overflow_bounds.size.height)
    );
    assert!(
        (40.0..=56.0).contains(&f32::from(fit_bounds.size.height)),
        "fitting ScrollArea::keyed must size to natural content height (~46px) without collapsing or stretching, got {}",
        f32::from(fit_bounds.size.height)
    );
    assert!(
        (f32::from(keyed_only_bounds.size.height) - 100.0).abs() <= 1.0,
        "internal-handle ScrollArea::keyed must clamp to max_h(100), got {}",
        f32::from(keyed_only_bounds.size.height)
    );

    let max_y = f32::from(overflow_handle.max_offset().y);

    assert!(
        max_y >= 180.0,
        "10x30px rows in 120px ScrollArea::keyed must report vertical overflow, got max_offset.y = {max_y}"
    );
    assert!(
        f32::from(fit_handle.max_offset().y) <= 0.5,
        "fitting ScrollArea::keyed must not overflow vertically, got max_offset.y = {}",
        f32::from(fit_handle.max_offset().y)
    );

    let settled_renders = view.read_with(visual_cx, |v, _| v.render_count.get());

    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |v, _| v.render_count.get()),
        settled_renders,
        "settled ScrollArea::keyed instances must incur zero idle redraws"
    );

    // Clicking the bottom of the vertical scrollbar track must scroll down independently.
    let track_bottom = point(
        overflow_bounds.right() - px(6.0),
        overflow_bounds.bottom() - px(12.0),
    );

    visual_cx.simulate_mouse_down(track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let scrolled_y = -f32::from(overflow_handle.offset().y);

    assert!(
        scrolled_y > max_y * 0.5,
        "clicking vertical scrollbar track must scroll down (offset={scrolled_y}, max={max_y})"
    );
    assert!(
        f32::from(fit_handle.offset().y).abs() <= 0.5,
        "scrolling one ScrollArea::keyed must not affect sibling instances"
    );

    // Clicking the internal-handle sibling's vertical track must run cleanly without redraw churn.
    let keyed_track_bottom = point(
        keyed_only_bounds.right() - px(6.0),
        keyed_only_bounds.bottom() - px(12.0),
    );

    visual_cx.simulate_mouse_down(keyed_track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(keyed_track_bottom, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let after_interact = view.read_with(visual_cx, |v, _| v.render_count.get());

    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |v, _| v.render_count.get()),
        after_interact,
        "ScrollArea::keyed must settle with zero extra redraws after scrollbar interaction"
    );
}

#[gpui::test]
fn file_icon_rasterizes_and_settles_with_zero_extra_redraws(cx: &mut TestAppContext) {
    struct FileIconShowcase {
        render_count: Cell<usize>,
        icons: Vec<FileIconId>,
    }

    impl Render for FileIconShowcase {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.render_count.set(self.render_count.get() + 1);

            let mut row = div().flex().items_center().gap(px(6.0)).p(px(8.0));

            for &icon in &self.icons {
                row = row.child(FileIcon::new(icon).size(px(14.0)));
            }

            row
        }
    }

    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Dark);
        clear_file_icon_cache(cx);
    });

    let icons = vec![
        FileIconId::from_file_path("src/main.rs"),
        FileIconId::from_file_path("crates/ui/src/file_icon.rs"),
        FileIconId::from_file_path("Cargo.toml"),
        FileIconId::from_folder_path("crates/chat_ui/src", false),
        FileIconId::from_file_path("unknown.no_such_ext"),
    ];

    let (first_view, first_cx) = cx.add_window_view(|_window, _cx| FileIconShowcase {
        render_count: Cell::new(0),
        icons: icons.clone(),
    });

    first_cx.run_until_parked();

    let settled = first_view.read_with(first_cx, |v, _| v.render_count.get());

    assert_eq!(
        settled, 2,
        "4 distinct uncached FileIcons in one frame must coalesce into 1 initial render + 1 batched redraw"
    );

    first_cx.run_until_parked();

    assert_eq!(
        first_view.read_with(first_cx, |v, _| v.render_count.get()),
        settled,
        "FileIcon must settle with zero idle redraws once rasterized"
    );

    // A second view rendering the same already-cached icons must hit the cache synchronously
    // with a single render pass and zero follow-up invalidations.
    let (second_view, second_cx) = cx.add_window_view(|_window, _cx| FileIconShowcase {
        render_count: Cell::new(0),
        icons,
    });

    second_cx.run_until_parked();

    assert_eq!(
        second_view.read_with(second_cx, |v, _| v.render_count.get()),
        1,
        "cached FileIcon sprites must render synchronously in one pass without extra redraws"
    );

    second_cx.update(|_window, cx| clear_file_icon_cache(cx));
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
