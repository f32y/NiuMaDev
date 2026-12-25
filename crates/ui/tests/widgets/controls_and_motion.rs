use std::cell::Cell;
use std::time::Duration;

use gpui::{
    Context, InteractiveElement, IntoElement, Modifiers, MouseButton, ParentElement, Render,
    SharedString, Styled, TestAppContext, VisualTestContext, Window, WindowAppearance, div, px,
    size,
};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, Checkbox, CollapsibleReveal, FileIcon, FileIconId, Radio,
    SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption, SettingRow, ToggleSwitch,
    ValueStepper, clear_file_icon_cache, dismiss_active_select, has_active_select, is_select_open,
    render_rotating_chevron,
};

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
fn select_auto_handles_open_selection_mutual_exclusion_and_dismiss(cx: &mut TestAppContext) {
    struct AutoSelectHarness {
        first: &'static str,
        second: usize,
    }

    impl Render for AutoSelectHarness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .items_start()
                .gap(px(24.0))
                .size_full()
                .p(px(20.0))
                .child(
                    Select::for_value(
                        "auto-select-a",
                        vec!["alpha", "beta", "gamma"],
                        vec![
                            SelectOption::new("Alpha"),
                            SelectOption::new("Beta"),
                            SelectOption::new("Gamma"),
                        ],
                        &self.first,
                        cx.listener(|this, &next: &&'static str, _window, cx| {
                            if this.first != next {
                                this.first = next;
                                cx.notify();
                            }
                        }),
                    )
                    .align(SelectAlign::Left),
                )
                .child(
                    Select::auto(
                        "auto-select-b",
                        vec![SelectOption::new("One"), SelectOption::new("Two")],
                        self.second,
                    )
                    .align(SelectAlign::Left)
                    .on_select(cx.listener(
                        |this, &idx: &usize, _window, cx| {
                            if this.second != idx {
                                this.second = idx;
                                cx.notify();
                            }
                        },
                    )),
                )
        }
    }

    cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

    let window = cx.open_window(size(px(640.0), px(360.0)), |_window, _cx| {
        AutoSelectHarness {
            first: "alpha",
            second: 0,
        }
    });
    let mut visual_cx = VisualTestContext::from_window(window.into(), cx);
    visual_cx.run_until_parked();

    assert!(visual_cx.read(|cx| !has_active_select(cx)));
    assert!(
        visual_cx
            .debug_bounds("select-menu:auto-select-a")
            .is_none()
    );

    // Open first select by clicking its trigger.
    let trigger_a = visual_cx
        .debug_bounds("auto-select-a")
        .expect("trigger a bounds");
    visual_cx.simulate_mouse_down(trigger_a.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.read(|cx| is_select_open("auto-select-a", cx)));
    assert!(
        visual_cx
            .debug_bounds("select-menu:auto-select-a")
            .is_some()
    );

    // Select option 1 ("beta") -> updates value and closes menu.
    let item_a1 = visual_cx
        .debug_bounds("select-item:auto-select-a:1")
        .expect("option 1 bounds");
    visual_cx.simulate_mouse_down(item_a1.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.first)
            .expect("read first"),
        "beta"
    );
    assert!(visual_cx.read(|cx| !has_active_select(cx)));

    // Open select A, then open select B -> A closes automatically and only B is active.
    visual_cx.simulate_mouse_down(trigger_a.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.read(|cx| is_select_open("auto-select-a", cx)));

    let trigger_b = visual_cx
        .debug_bounds("auto-select-b")
        .expect("trigger b bounds");
    visual_cx.simulate_mouse_down(trigger_b.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.read(|cx| !is_select_open("auto-select-a", cx)));
    assert!(visual_cx.read(|cx| is_select_open("auto-select-b", cx)));

    // Programmatic dismiss (e.g. Escape key) closes active select and returns true once.
    let dismissed = visual_cx.update(|_window, cx| dismiss_active_select(cx));
    assert!(dismissed);
    assert!(visual_cx.read(|cx| !has_active_select(cx)));
    assert!(!visual_cx.update(|_window, cx| dismiss_active_select(cx)));

    // Wait for exit animation to unmount the menu cleanly.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(200));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("select-menu:auto-select-b")
            .is_none()
    );
}
