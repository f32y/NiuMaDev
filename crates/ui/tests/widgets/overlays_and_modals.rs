use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AppContext, Context, Entity, FocusHandle, InteractiveElement, IntoElement, Modifiers,
    MouseButton, OperatingSystem, ParentElement, Render, SharedString, Styled, TestAppContext,
    VisualTestContext, Window, div, point, px,
};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, ButtonVariant, ConfirmDialog, ConfirmTone, HoverPopoverFrame,
    MAX_TOASTS, ModalDialog, OverlayHost, OverlayLayer, OverlayMotion, PopoverChecklistRow,
    ToastQueue, ToastTone, ToastViewport, popover_kv_row, popover_kv_section, v_flex,
};

use super::common::{
    assert_idle_frames, click_selector, init_light_view, init_light_window, press_keys,
    require_bounds, step_frame, step_frame_duration, update_view,
};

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

        v_flex()
            .relative()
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

    let (window, mut visual_cx) =
        init_light_window(cx, 1000.0, 700.0, |_window, _cx| OverlayLayoutTestView {
            show_modal: false,
            toasts: toasts_for_view,
            underlying_clicks: clicks_for_view,
        });

    let toast_bounds = require_bounds(&mut visual_cx, "toast-viewport");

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

    update_view(window, &mut visual_cx, |view, _| view.show_modal = true);
    let modal_bounds = require_bounds(&mut visual_cx, "modal-card:layout-test-modal");
    assert!(
        f32::from(modal_bounds.size.width) >= 440.0,
        "modal dialog must keep full configured width, got {modal_bounds:?}"
    );
    assert!(
        f32::from(modal_bounds.origin.x) > 200.0,
        "modal dialog must be horizontally centered, got {modal_bounds:?}"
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

        v_flex()
            .relative()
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
    let clicks = Rc::new(Cell::new(0));
    let clicks_for_view = Rc::clone(&clicks);

    let (window, mut visual_cx) =
        init_light_window(cx, 900.0, 640.0, |_window, _cx| ModalTransitionTestView {
            modal: AnimatedPresence::closed(),
            underlying_clicks: clicks_for_view,
        });

    let presence = |vcx: &VisualTestContext| {
        window
            .read_with(vcx, |view, _| {
                (view.modal.is_open(), view.modal.is_mounted())
            })
            .expect("read modal presence")
    };

    let close_modal = |vcx: &mut VisualTestContext| {
        update_view(window, vcx, |view, cx| {
            view.modal
                .close(OverlayMotion::DIALOG_EXIT_DURATION, |v| &mut v.modal, cx);
        });
    };

    assert!(
        visual_cx
            .debug_bounds("modal-card:transition-test-modal")
            .is_none()
    );

    update_view(window, &mut visual_cx, |view, cx| view.modal.open((), cx));

    assert!(
        visual_cx
            .debug_bounds("modal-card:transition-test-modal")
            .is_some(),
        "opening modal must mount the dialog card"
    );

    assert!(
        step_frame(&mut visual_cx, 32) > 0,
        "modal entrance transition should schedule animation frames"
    );

    // Clicking the underlying button while open must be blocked by the modal backdrop.
    visual_cx.simulate_click(point(px(24.0), px(24.0)), Modifiers::none());
    assert_eq!(clicks.get(), 0);
    let _ = step_frame(&mut visual_cx, 450);
    assert_idle_frames(
        &mut visual_cx,
        "settled modal entrance must not schedule idle frames",
    );

    close_modal(&mut visual_cx);
    let (still_open, still_mounted) = presence(&visual_cx);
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
    assert!(
        step_frame(&mut visual_cx, 32) > 0,
        "modal exit transition should schedule animation frames"
    );

    // Reopening mid-exit cancels the pending unmount timer.
    update_view(window, &mut visual_cx, |view, cx| view.modal.open((), cx));
    let _ = step_frame_duration(
        &mut visual_cx,
        OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(100),
    );
    assert_eq!(presence(&visual_cx), (true, true));

    // Cleanly close and wait past the exit window so the dialog unmounts.
    close_modal(&mut visual_cx);
    let _ = step_frame_duration(
        &mut visual_cx,
        OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50),
    );
    assert_idle_frames(
        &mut visual_cx,
        "unmounted modal must not leave pending animation frames",
    );

    assert_eq!(presence(&visual_cx), (false, false));
    assert!(
        visual_cx
            .debug_bounds("modal-card:transition-test-modal")
            .is_none()
    );

    // With reduce_motion enabled, opening snaps without frames and closing unmounts immediately.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
    update_view(window, &mut visual_cx, |view, cx| view.modal.open((), cx));
    assert_idle_frames(
        &mut visual_cx,
        "reduce_motion must skip modal entrance frames",
    );

    close_modal(&mut visual_cx);
    assert!(
        !presence(&visual_cx).1,
        "reduce_motion must unmount closing modals immediately"
    );
    assert_idle_frames(&mut visual_cx, "reduce_motion close must stay idle");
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
    queue.read_with(cx, |q, _| assert!(!q.has_visible_entries()));

    cx.update(|cx| cx.set_reduce_motion(true));
    let id2 = queue.update(cx, |q, cx| {
        q.push_with_duration(ToastTone::Success, "Instant", None, Duration::ZERO, cx)
    });
    queue.update(cx, |q, cx| q.dismiss(id2, cx));
    queue.read_with(cx, |q, _| assert!(!q.has_visible_entries()));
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
    let confirmed = Rc::new(Cell::new(0usize));
    let cancelled = Rc::new(Cell::new(0usize));
    let confirmed_ref = Rc::clone(&confirmed);
    let cancelled_ref = Rc::clone(&cancelled);

    let (view, visual_cx) = init_light_view(cx, move |window, cx| {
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

    assert!(
        visual_cx
            .debug_bounds("confirm-tone-icon:test-confirm")
            .is_some(),
        "Danger confirm dialog must render a semantic header icon"
    );

    click_selector(visual_cx, "confirm-checkbox:test-confirm");
    assert!(view.read_with(visual_cx, |v, _| v.checked));

    let ok_bounds = require_bounds(visual_cx, "confirm-ok:test-confirm");
    let cancel_bounds = require_bounds(visual_cx, "confirm-cancel:test-confirm");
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
    press_keys(visual_cx, "enter");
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

    press_keys(visual_cx, "enter");
    assert_eq!(confirmed.get(), 1);
    assert_eq!(cancelled.get(), 1);
}

#[gpui::test]
fn confirm_dialog_supports_three_buttons_and_custom_body(cx: &mut TestAppContext) {
    struct ThreeButtonConfirmView {
        focus_handle: FocusHandle,
        primary_hits: Rc<Cell<usize>>,
        extra_hits: Rc<Cell<usize>>,
        cancel_hits: Rc<Cell<usize>>,
    }

    impl Render for ThreeButtonConfirmView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let primary = Rc::clone(&self.primary_hits);
            let extra = Rc::clone(&self.extra_hits);
            let cancel = Rc::clone(&self.cancel_hits);

            let dialog = ConfirmDialog::new("three-btn", "Choose Scope", "Fallback")
                .tone(ConfirmTone::Warning)
                .width(px(520.0))
                .focus_handle(self.focus_handle.clone())
                .custom_body(
                    div()
                        .id("three-btn-custom-body")
                        .debug_selector(|| "three-btn-custom-body".to_string())
                        .child("Custom rich body content"),
                )
                .confirm_label("Primary")
                .cancel_label("Cancel")
                .extra_action(
                    "Middle Action",
                    ButtonVariant::Secondary,
                    Some(SharedString::new_static("confirm-extra:three-btn")),
                    move |_window, _cx| {
                        extra.set(extra.get() + 1);
                    },
                )
                .on_confirm(move |_window, _cx| {
                    primary.set(primary.get() + 1);
                })
                .on_cancel(move |_window, _cx| {
                    cancel.set(cancel.get() + 1);
                });

            div().size_full().child(dialog)
        }
    }

    let primary_hits = Rc::new(Cell::new(0usize));
    let extra_hits = Rc::new(Cell::new(0usize));
    let cancel_hits = Rc::new(Cell::new(0usize));

    let (_view, visual_cx) = init_light_view(cx, {
        let primary_hits = Rc::clone(&primary_hits);
        let extra_hits = Rc::clone(&extra_hits);
        let cancel_hits = Rc::clone(&cancel_hits);

        move |window, cx| {
            let focus_handle = cx.focus_handle();
            window.focus(&focus_handle, cx);

            ThreeButtonConfirmView {
                focus_handle,
                primary_hits,
                extra_hits,
                cancel_hits,
            }
        }
    });

    assert!(visual_cx.debug_bounds("three-btn-custom-body").is_some());

    let primary_b = require_bounds(visual_cx, "confirm-ok:three-btn");
    let extra_b = require_bounds(visual_cx, "confirm-extra:three-btn");
    let cancel_b = require_bounds(visual_cx, "confirm-cancel:three-btn");
    let os = visual_cx.update(|_window, cx| cx.platform_info().os);

    if os == OperatingSystem::Windows {
        assert!(primary_b.origin.x < extra_b.origin.x && extra_b.origin.x < cancel_b.origin.x);
    } else {
        assert!(cancel_b.origin.x < extra_b.origin.x && extra_b.origin.x < primary_b.origin.x);
    }

    click_selector(visual_cx, "confirm-extra:three-btn");
    assert_eq!(
        (primary_hits.get(), extra_hits.get(), cancel_hits.get()),
        (0, 1, 0)
    );
}

#[gpui::test]
fn hover_popover_frame_and_checklist_row_render_and_toggle(cx: &mut TestAppContext) {
    struct PopoverPrimitivesView {
        checked: bool,
        footer_clicks: usize,
    }

    impl Render for PopoverPrimitivesView {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = cx.theme();
            let entity = cx.entity().clone();
            let entity_footer = cx.entity().clone();

            let kv = popover_kv_section("Summary", theme)
                .child(popover_kv_row("Input", "1.2K", false, theme))
                .child(popover_kv_row("Output", "340", true, theme));

            let row = PopoverChecklistRow::new(
                "test-checklist-row",
                "test-checklist-box",
                "Show branch",
                self.checked,
            )
            .debug_selector("test-checklist-row")
            .on_toggle(move |&next, _window, cx| {
                entity.update(cx, |this, cx| {
                    this.checked = next;
                    cx.notify();
                });
            });

            let frame = HoverPopoverFrame::new("test-hover-frame", "test-hover-body")
                .header_left(div().child("Stats"))
                .child(kv)
                .child(row)
                .footer("test-hover-footer", "Open settings", move |_, _, cx| {
                    entity_footer.update(cx, |this, cx| {
                        this.footer_clicks += 1;
                        cx.notify();
                    });
                });

            div().size_full().p(px(16.0)).child(frame)
        }
    }

    let (view, visual_cx) = init_light_view(cx, |_window, _cx| PopoverPrimitivesView {
        checked: false,
        footer_clicks: 0,
    });

    assert!(visual_cx.debug_bounds("test-hover-frame").is_some());
    click_selector(visual_cx, "test-checklist-row");
    assert!(view.read_with(visual_cx, |v, _| v.checked));

    click_selector(visual_cx, "test-checklist-row");
    assert!(!view.read_with(visual_cx, |v, _| v.checked));
}
