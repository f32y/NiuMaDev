use std::cell::Cell;
use std::time::Duration;

use gpui::{
    AppContext, Context, Entity, InteractiveElement, IntoElement, Modifiers, MouseExitEvent,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription,
    TestAppContext, VisualTestContext, Window, WindowHandle, div, point, px,
};
use nmd_ui::{
    ActiveTheme, AnalyticsTableCard, AnimatedDisclosureSet, Badge, BadgedIcon, Banner, Button,
    CardShell, ChartLegendItem, Checkbox, ChevronPlacement, ChoiceCard, CollapsibleReveal,
    CollapsibleSectionHeader, CollapsibleSectionHeaderConfig, ConfirmTone, ContextMenu,
    ContextMenuItem, CopyButton, CornerBadge, Disableable, DisclosureCard, DragPreviewPill,
    EmptyState, ExpandFooterBar, FileIcon, FileIconId, FloatingActionBar, FloatingActionItem,
    HoverActionBar, HoverActionItem, Icon, IconBadge, IconButton, IconChoiceChip, IconCorner,
    IconName, InlineDrawerFooter, KeyValueEditor, KeyValueRow, LoadingCard, OverlayHost,
    PaneHeaderBar, PickerList, Radio, RailItem, RailSection, ScrollableTabStrip,
    SectionHeaderEvent, SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption,
    Selectable, SettingGroup, SettingRow, SplitButton, StackedBarChartCard, StackedBarColumn,
    StepperSpec, StructuredTooltipData, TabPill, TabStripState, TableColumn, TextAreaView,
    TextInputView, ToastTone, ToggleSwitch, UiSize, UiTone, ValueStepper, clear_file_icon_cache,
    dismiss_active_select, equal_width_row, h_stack, has_active_select, is_select_open,
    render_rotating_chevron, v_flex, weighted_split_row,
};

use super::common::{
    advance_clock, assert_idle_frames, bounds_h, bounds_x, click_bounds, init_dark_window,
    init_light_view, init_light_window, mouse_down_selector, mouse_move, require_bounds,
    settle_frames, step_frame, update_view,
};

fn assert_spring_forward<V: Render + 'static>(
    window: WindowHandle<V>,
    visual_cx: &mut VisualTestContext,
    timings_ms: (u64, u64),
    trigger: impl FnOnce(&mut V, &mut Context<V>),
    check_mid: impl FnOnce(&mut VisualTestContext),
    check_settled: impl FnOnce(&mut VisualTestContext),
) {
    update_view(window, visual_cx, trigger);
    let mid_frames = step_frame(visual_cx, timings_ms.0);
    assert!(
        mid_frames > 0,
        "active spring should schedule animation frames"
    );
    check_mid(visual_cx);

    let _ = step_frame(visual_cx, timings_ms.1);
    assert_idle_frames(visual_cx, "settled spring must not schedule idle frames");
    check_settled(visual_cx);
}

fn assert_spring_reduced<V: Render + 'static>(
    window: WindowHandle<V>,
    visual_cx: &mut VisualTestContext,
    trigger: impl FnOnce(&mut V, &mut Context<V>),
    check: impl FnOnce(&mut VisualTestContext),
) {
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
    update_view(window, visual_cx, trigger);
    assert_idle_frames(visual_cx, "reduce_motion must skip animation frames");
    check(visual_cx);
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
    let (window, mut visual_cx) = init_light_window(cx, 200.0, 100.0, |_, _| {
        ToggleSpringTestView { checked: false }
    });
    let off_x = bounds_x(&mut visual_cx, "toggle-switch-thumb");

    assert_spring_forward(
        window,
        &mut visual_cx,
        (45, 500),
        |view, _| view.checked = true,
        |vcx| {
            let mid_x = bounds_x(vcx, "toggle-switch-thumb");
            assert!(
                mid_x > off_x + 1.0 && mid_x < off_x + 15.0,
                "toggle thumb should animate mid-flight between {off_x} and {}, got {mid_x}",
                off_x + 16.0
            );
        },
        |vcx| {
            let on_x = bounds_x(vcx, "toggle-switch-thumb");
            assert!(
                (on_x - (off_x + 16.0)).abs() < 0.5,
                "toggle thumb should settle at {}, got {on_x}",
                off_x + 16.0
            );
        },
    );

    assert_spring_reduced(
        window,
        &mut visual_cx,
        |view, _| view.checked = false,
        |vcx| {
            let snapped_x = bounds_x(vcx, "toggle-switch-thumb");
            assert!(
                (snapped_x - off_x).abs() < 0.5,
                "reduce_motion should snap thumb back to {off_x}, got {snapped_x}"
            );
        },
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
    let (window, mut visual_cx) = init_light_window(cx, 260.0, 100.0, |_, _| {
        CheckboxSpringTestView { checked: false }
    });
    assert!(visual_cx.debug_bounds("checkbox-mark").is_none());
    assert_idle_frames(&mut visual_cx, "initial Checkbox must start settled");

    // Check forward draw-in, then reverse uncheck, then reduce_motion re-check.
    assert_spring_forward(
        window,
        &mut visual_cx,
        (36, 450),
        |view, _| view.checked = true,
        |vcx| {
            assert!(
                vcx.debug_bounds("checkbox-mark").is_some(),
                "vector checkmark should appear while drawing in"
            );
        },
        |vcx| assert!(vcx.debug_bounds("checkbox-mark").is_some()),
    );

    assert_spring_forward(
        window,
        &mut visual_cx,
        (36, 450),
        |view, _| view.checked = false,
        |_vcx| {},
        |vcx| assert!(vcx.debug_bounds("checkbox-mark").is_none()),
    );

    assert_spring_reduced(
        window,
        &mut visual_cx,
        |view, _| view.checked = true,
        |vcx| assert!(vcx.debug_bounds("checkbox-mark").is_some()),
    );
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
    let (window, mut visual_cx) =
        init_light_window(cx, 320.0, 100.0, |_, _| RadioSpringTestView { selected: 0 });
    assert_idle_frames(&mut visual_cx, "initial Radio must start settled");
    assert!(visual_cx.debug_bounds("radio-dot").is_some());

    assert_spring_forward(
        window,
        &mut visual_cx,
        (36, 450),
        |view, _| view.selected = 1,
        |_vcx| {},
        |_vcx| {},
    );

    assert_spring_reduced(
        window,
        &mut visual_cx,
        |view, _| view.selected = 0,
        |_vcx| {},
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
    let (window, mut visual_cx) = init_light_window(cx, 360.0, 100.0, |_, _| {
        SegmentedSpringTestView { selected: 0 }
    });
    assert_idle_frames(
        &mut visual_cx,
        "initial SegmentedControl mount must start settled",
    );

    let initial_pill = require_bounds(&mut visual_cx, "segmented-pill:anim-seg");
    let (x0, w0) = (
        f32::from(initial_pill.origin.x),
        f32::from(initial_pill.size.width),
    );
    let mid_x_cell = Cell::new(0.0f32);

    assert_spring_forward(
        window,
        &mut visual_cx,
        (40, 450),
        |view, _| view.selected = 1,
        |vcx| {
            let mid_pill = require_bounds(vcx, "segmented-pill:anim-seg");
            let mid_x = f32::from(mid_pill.origin.x);
            let mid_w = f32::from(mid_pill.size.width);
            mid_x_cell.set(mid_x);

            assert!(
                mid_x > x0 + 2.0,
                "pill x should slide right mid-flight: x0={x0}, mid_x={mid_x}"
            );
            assert!(
                mid_w > w0 + 2.0,
                "pill width should expand mid-flight for wider label: w0={w0}, mid_w={mid_w}"
            );
        },
        |vcx| {
            let settled_pill = require_bounds(vcx, "segmented-pill:anim-seg");
            let x1 = f32::from(settled_pill.origin.x);
            let w1 = f32::from(settled_pill.size.width);

            assert!(
                x1 > mid_x_cell.get(),
                "pill should finish sliding past mid_x={} to x1={x1}",
                mid_x_cell.get()
            );
            assert!(
                w1 > w0 + 10.0,
                "pill should match wider Cmd+Enter segment: w0={w0}, w1={w1}"
            );
        },
    );

    assert_spring_reduced(
        window,
        &mut visual_cx,
        |view, _| view.selected = 0,
        |vcx| {
            let snapped_pill = require_bounds(vcx, "segmented-pill:anim-seg");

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
        },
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
    let (window, mut visual_cx) = init_light_window(cx, 600.0, 120.0, |_, _| {
        SegmentedStableWidthView { selected: 0 }
    });

    let item0_before = require_bounds(&mut visual_cx, "segmented-item:stable-seg:0");
    let item1_before = require_bounds(&mut visual_cx, "segmented-item:stable-seg:1");

    update_view(window, &mut visual_cx, |view, _| view.selected = 1);

    let item0_after = require_bounds(&mut visual_cx, "segmented-item:stable-seg:0");
    let item1_after = require_bounds(&mut visual_cx, "segmented-item:stable-seg:1");
    assert_eq!(item0_before.origin.x, item0_after.origin.x);
    assert_eq!(item0_before.size.width, item0_after.size.width);
    assert_eq!(item1_before.origin.x, item1_after.origin.x);
    assert_eq!(item1_before.size.width, item1_after.size.width);
}

#[gpui::test]
fn collapsible_reveal_animates_expand_collapse_reopen_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    struct RevealHarness {
        disclosure: AnimatedDisclosureSet,
    }

    impl Render for RevealHarness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let key = SharedString::from("section-1");
            let is_open = self.disclosure.is_open(&key);
            let is_mounted = self.disclosure.is_mounted(&key);
            let initial_open = self.disclosure.initial_open(&key);

            let mut root = v_flex().w(px(360.0)).p(px(16.0)).child(
                h_stack(6.0)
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

    let (window, mut visual_cx) = init_light_window(cx, 400.0, 260.0, |_, _| RevealHarness {
        disclosure: AnimatedDisclosureSet::new(),
    });
    assert!(visual_cx.debug_bounds("reveal-test-wrapper").is_none());

    let toggle = |vcx: &mut VisualTestContext| {
        update_view(window, vcx, |view, cx| {
            view.disclosure.toggle(
                SharedString::from("section-1"),
                |v| &mut v.disclosure,
                |_v, _key, _cx| {},
                cx,
            );
        });
    };

    // Open: starts at 0px height and animates smoothly to 120px.
    toggle(&mut visual_cx);
    let h0 = bounds_h(&mut visual_cx, "reveal-test-wrapper");
    assert!(h0 <= 0.5, "open transition must start from 0px, got {h0}");

    assert!(step_frame(&mut visual_cx, 60) > 0);
    let mid_h = bounds_h(&mut visual_cx, "reveal-test-wrapper");
    assert!(
        mid_h > 5.0 && mid_h < 115.0,
        "mid-expand height should be strictly between 0 and 120, got {mid_h}"
    );
    assert!(
        visual_cx.debug_bounds("reveal-test-body").is_some(),
        "body should be painted once reveal opens"
    );

    settle_frames(&mut visual_cx, 45, 8);
    let settled_h = bounds_h(&mut visual_cx, "reveal-test-wrapper");
    assert!(
        (settled_h - 120.0).abs() < 1.0,
        "settled height must equal natural 120px, got {settled_h}"
    );
    assert_idle_frames(
        &mut visual_cx,
        "settled reveal must not schedule idle frames",
    );

    // Close mid-flight, then rapidly reopen to cancel unmount and restore 120px.
    toggle(&mut visual_cx);
    assert!(step_frame(&mut visual_cx, 48) > 0);
    let closing_h = bounds_h(&mut visual_cx, "reveal-test-wrapper");
    assert!(
        closing_h > 2.0 && closing_h < 115.0,
        "mid-collapse height should shrink smoothly, got {closing_h}"
    );

    toggle(&mut visual_cx);
    settle_frames(&mut visual_cx, 45, 8);
    let reopened_h = bounds_h(&mut visual_cx, "reveal-test-wrapper");
    assert!(
        (reopened_h - 120.0).abs() < 1.0,
        "reopened height must return to 120px, got {reopened_h}"
    );

    // Close cleanly and wait past EXIT_DURATION so the body unmounts.
    toggle(&mut visual_cx);
    settle_frames(&mut visual_cx, 45, 8);
    assert!(
        visual_cx.debug_bounds("reveal-test-wrapper").is_none(),
        "collapsed reveal subtree must unmount after EXIT_DURATION"
    );
    assert_idle_frames(
        &mut visual_cx,
        "settled collapsed reveal and chevron must not schedule idle frames",
    );

    // Under reduce_motion, open and close snap immediately without frames or exit timers.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
    toggle(&mut visual_cx);
    assert!((bounds_h(&mut visual_cx, "reveal-test-wrapper") - 120.0).abs() < 1.0);
    assert_idle_frames(
        &mut visual_cx,
        "reduce_motion open must not schedule frames",
    );

    toggle(&mut visual_cx);
    assert!(
        visual_cx.debug_bounds("reveal-test-wrapper").is_none(),
        "reduce_motion close must unmount immediately"
    );
}

#[gpui::test]
fn value_stepper_renders_reset_on_left_without_shifting_step_buttons(cx: &mut TestAppContext) {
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

    let (view, visual_cx) = init_light_view(cx, |_window, _cx| StepperHarness { value: 14 });
    assert!(visual_cx.debug_bounds("test-stepper-reset").is_none());
    let dec_before = require_bounds(visual_cx, "test-stepper-dec");
    let inc_before = require_bounds(visual_cx, "test-stepper-inc");

    // Click `+` twice at the same screen coordinate: the second click must still hit `+`.
    click_bounds(visual_cx, inc_before);
    assert_eq!(view.read_with(visual_cx, |v, _| v.value), 15);

    let reset_bounds = require_bounds(visual_cx, "test-stepper-reset");
    let dec_after = require_bounds(visual_cx, "test-stepper-dec");
    let inc_after = require_bounds(visual_cx, "test-stepper-inc");
    assert!(reset_bounds.right() < dec_after.left());
    assert!((dec_after.origin.x - dec_before.origin.x).abs() < px(0.5));
    assert!((inc_after.origin.x - inc_before.origin.x).abs() < px(0.5));

    click_bounds(visual_cx, inc_before);
    assert_eq!(view.read_with(visual_cx, |v, _| v.value), 16);

    // Clicking reset restores the default and hides the reset button again.
    click_bounds(visual_cx, reset_bounds);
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
            let mut row = h_stack(6.0).p(px(8.0));
            for &icon in &self.icons {
                row = row.child(FileIcon::new(icon).size(px(14.0)));
            }
            row
        }
    }

    cx.update(clear_file_icon_cache);

    let icons = vec![
        FileIconId::from_file_path("src/main.rs"),
        FileIconId::from_file_path("crates/ui/src/file_icon.rs"),
        FileIconId::from_file_path("Cargo.toml"),
        FileIconId::from_folder_path("crates/chat_ui/src", false),
        FileIconId::from_file_path("unknown.no_such_ext"),
    ];

    let (first_window, first_cx) =
        init_dark_window(cx, 320.0, 120.0, |_window, _cx| FileIconShowcase {
            render_count: Cell::new(0),
            icons: icons.clone(),
        });

    let settled = first_window
        .read_with(&first_cx, |v, _| v.render_count.get())
        .expect("read render count");
    assert_eq!(
        settled, 2,
        "4 distinct uncached FileIcons in one frame must coalesce into 1 initial render + 1 batched redraw"
    );
    first_cx.run_until_parked();

    assert_eq!(
        first_window
            .read_with(&first_cx, |v, _| v.render_count.get())
            .expect("read settled render count"),
        settled,
        "FileIcon must settle with zero idle redraws once rasterized"
    );

    // A second view rendering the same already-cached icons must hit the cache synchronously
    // with a single render pass and zero follow-up invalidations.
    let (second_window, mut second_cx) =
        init_dark_window(cx, 320.0, 120.0, |_window, _cx| FileIconShowcase {
            render_count: Cell::new(0),
            icons,
        });

    assert_eq!(
        second_window
            .read_with(&second_cx, |v, _| v.render_count.get())
            .expect("read cached render count"),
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

    let (window, mut visual_cx) = init_light_window(cx, 640.0, 360.0, |_, _| AutoSelectHarness {
        first: "alpha",
        second: 0,
    });

    assert!(visual_cx.read(|cx| !has_active_select(cx)));
    assert!(
        visual_cx
            .debug_bounds("select-menu:auto-select-a")
            .is_none()
    );

    // Open first select by clicking its trigger.
    mouse_down_selector(&mut visual_cx, "auto-select-a");
    assert!(visual_cx.read(|cx| is_select_open("auto-select-a", cx)));
    assert!(
        visual_cx
            .debug_bounds("select-menu:auto-select-a")
            .is_some()
    );

    // Select option 1 ("beta") -> updates value and closes menu.
    mouse_down_selector(&mut visual_cx, "select-item:auto-select-a:1");

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.first)
            .expect("read first"),
        "beta"
    );
    assert!(visual_cx.read(|cx| !has_active_select(cx)));

    // Open select A, then open select B -> A closes automatically and only B is active.
    mouse_down_selector(&mut visual_cx, "auto-select-a");
    assert!(visual_cx.read(|cx| is_select_open("auto-select-a", cx)));

    mouse_down_selector(&mut visual_cx, "auto-select-b");
    assert!(visual_cx.read(|cx| !is_select_open("auto-select-a", cx)));
    assert!(visual_cx.read(|cx| is_select_open("auto-select-b", cx)));

    // Programmatic dismiss (e.g. Escape key) closes active select and returns true once.
    assert!(visual_cx.update(|_window, cx| dismiss_active_select(cx)));
    assert!(visual_cx.read(|cx| !has_active_select(cx)));
    assert!(!visual_cx.update(|_window, cx| dismiss_active_select(cx)));

    // Wait for exit animation to unmount the menu cleanly.
    advance_clock(&mut visual_cx, Duration::from_millis(200));

    assert!(
        visual_cx
            .debug_bounds("select-menu:auto-select-b")
            .is_none()
    );
}

#[gpui::test]
async fn icon_button_extended_variants_and_banner_selector_work(cx: &mut TestAppContext) {
    struct ButtonAndBannerHarness {
        accent_active: bool,
        danger_clicks: usize,
    }

    impl Render for ButtonAndBannerHarness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = cx.theme();

            v_flex()
                .size_full()
                .p(px(16.0))
                .gap(px(8.0))
                .child(
                    h_stack(8.0)
                        .child(
                            IconButton::new("test-accent-toggle", IconName::PanelRight)
                                .debug_selector(|| "test-accent-toggle".to_string())
                                .size(UiSize::Sm)
                                .accent_selected(self.accent_active)
                                .indicator_dot(self.accent_active.then_some(theme.accent))
                                .tooltip_text("Toggle panel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.accent_active = !this.accent_active;
                                    cx.notify();
                                })),
                        )
                        .child(
                            IconButton::new("test-danger-icon", IconName::Trash)
                                .debug_selector(|| "test-danger-icon".to_string())
                                .size(UiSize::Xxs)
                                .danger()
                                .icon_size(px(12.0))
                                .hover_bg(theme.bg_control_hover)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.danger_clicks += 1;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    Banner::new(UiTone::Warn, "Attention required")
                        .compact()
                        .flat()
                        .debug_selector(|| "test-flat-banner".to_string()),
                )
        }
    }

    let (window, mut visual_cx) =
        init_light_window(cx, 480.0, 240.0, |_, _| ButtonAndBannerHarness {
            accent_active: false,
            danger_clicks: 0,
        });

    assert!(visual_cx.debug_bounds("test-flat-banner").is_some());

    let toggle_bounds = require_bounds(&mut visual_cx, "test-accent-toggle");
    click_bounds(&mut visual_cx, toggle_bounds);

    assert!(
        window
            .read_with(&visual_cx, |v, _| v.accent_active)
            .expect("read accent_active")
    );

    let danger_bounds = require_bounds(&mut visual_cx, "test-danger-icon");
    click_bounds(&mut visual_cx, danger_bounds);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.danger_clicks)
            .expect("read danger_clicks"),
        1
    );
}

#[gpui::test]
fn collapsible_section_header_hover_reveal_click_and_window_exit(cx: &mut TestAppContext) {
    struct HeaderHarness {
        header: Entity<CollapsibleSectionHeader>,
        open: bool,
        toggles: usize,
        actions: usize,
        header_notifications: usize,
        _subs: Vec<Subscription>,
    }

    impl Render for HeaderHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().p(px(12.0)).child(self.header.clone())
        }
    }

    let (window, mut visual_cx) = init_light_window(cx, 320.0, 160.0, |_, cx| {
        let header = cx.new(|cx| {
            let mut h = CollapsibleSectionHeader::new(
                CollapsibleSectionHeaderConfig::new("test-sec", "Section")
                    .action(IconName::Plus, "Add item")
                    .header_selector("test-sec-header")
                    .toggle_selector("test-sec-toggle")
                    .action_selector("test-sec-action"),
                true,
                cx,
            );
            h.set_badge(Some((SharedString::new_static("3"), UiTone::Warn)), cx);

            h
        });

        let sub = cx.subscribe(&header, |this: &mut HeaderHarness, header, event, cx| {
            match event {
                SectionHeaderEvent::Toggle => {
                    this.toggles += 1;
                    this.open = !this.open;
                    let next_open = this.open;
                    header.update(cx, |h, cx| h.set_open(next_open, cx));
                }
                SectionHeaderEvent::ActionClicked => {
                    this.actions += 1;
                }
            }

            cx.notify();
        });

        let observe_sub = cx.observe(&header, |this: &mut HeaderHarness, _hdr, _cx| {
            this.header_notifications += 1;
        });

        HeaderHarness {
            header,
            open: true,
            toggles: 0,
            actions: 0,
            header_notifications: 0,
            _subs: vec![sub, observe_sub],
        }
    });

    let header_bounds = require_bounds(&mut visual_cx, "test-sec-header");
    let away = point(px(280.0), px(140.0));

    // Action button starts hidden at rest and schedules zero idle frames.
    assert!(visual_cx.debug_bounds("test-sec-action").is_none());
    assert_idle_frames(&mut visual_cx, "resting section header must stay idle");

    // Hovering header reveals action button with spring frames and allows clicking it.
    mouse_move(&mut visual_cx, header_bounds.center());
    assert!(visual_cx.debug_bounds("test-sec-action").is_some());
    assert!(step_frame(&mut visual_cx, 32) > 0);
    let _ = step_frame(&mut visual_cx, 500);
    assert_idle_frames(
        &mut visual_cx,
        "settled hovered section header must stay idle",
    );

    let action_bounds = require_bounds(&mut visual_cx, "test-sec-action");
    click_bounds(&mut visual_cx, action_bounds);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| (v.toggles, v.actions))
            .expect("read counts"),
        (0, 1)
    );

    // Clicking the toggle emits Toggle without triggering ActionClicked.
    let toggle_bounds = require_bounds(&mut visual_cx, "test-sec-toggle");
    click_bounds(&mut visual_cx, toggle_bounds);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| (v.open, v.toggles, v.actions))
            .expect("read toggled state"),
        (false, 1, 1)
    );

    // MouseExitEvent clears hover state and unmounts action button once settled.
    visual_cx.simulate_event(MouseExitEvent {
        position: point(px(-10.0), header_bounds.center().y),
        modifiers: Modifiers::default(),
        pressed_button: None,
    });

    visual_cx.run_until_parked();
    let _ = step_frame(&mut visual_cx, 500);
    assert!(visual_cx.debug_bounds("test-sec-action").is_none());

    // Moving away after re-hovering also hides the action button cleanly.
    mouse_move(&mut visual_cx, header_bounds.center());
    assert!(visual_cx.debug_bounds("test-sec-action").is_some());
    mouse_move(&mut visual_cx, away);
    let _ = step_frame(&mut visual_cx, 500);
    assert!(visual_cx.debug_bounds("test-sec-action").is_none());

    // Exiting and re-entering the window while unhovered must emit zero header notifications.
    let before_exit_notifications = window
        .read_with(&visual_cx, |v, _| v.header_notifications)
        .expect("read notification count");

    visual_cx.simulate_event(MouseExitEvent {
        position: point(px(-10.0), away.y),
        modifiers: Modifiers::default(),
        pressed_button: None,
    });

    visual_cx.run_until_parked();
    mouse_move(&mut visual_cx, away);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.header_notifications)
            .expect("read notification count after unhovered window exit/re-enter"),
        before_exit_notifications,
        "window exit/re-enter while unhovered must not notify CollapsibleSectionHeader"
    );
}

#[gpui::test]
fn promoted_controls_support_typed_segmented_stepper_icon_chip_and_setting_group(
    cx: &mut TestAppContext,
) {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Mode {
        Fast,
        Accurate,
    }

    const FONT_SPEC: StepperSpec<u8> = StepperSpec {
        min: 10,
        max: 14,
        step: 2,
        default: 12,
        epsilon: 0,
        format: |v| SharedString::from(format!("{v}px")),
    };

    struct PromotedHarness {
        mode: Mode,
        disabled_mode: Mode,
        font_size: u8,
        chip_selected: usize,
        rail_selected: bool,
        rounded_input: Entity<TextInputView>,
        search_input: Entity<TextInputView>,
        small_input: Entity<TextInputView>,
        masked_input: Entity<TextInputView>,
        notes_area: Entity<TextAreaView>,
    }

    impl Render for PromotedHarness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let entity_mode = cx.entity();
            let entity_disabled = cx.entity();
            let entity_step = cx.entity();
            let entity_chip = cx.entity();
            let entity_rail = cx.entity();

            let seg = SegmentedControl::for_value(
                "typed-seg",
                &[
                    (Mode::Fast, SharedString::new_static("Fast")),
                    (Mode::Accurate, SharedString::new_static("Accurate")),
                ],
                self.mode,
                move |next, _window, cx| {
                    entity_mode.update(cx, |this, cx| {
                        this.mode = next;
                        cx.notify();
                    });
                },
            );

            let disabled_seg = SegmentedControl::for_value(
                "disabled-seg",
                &[
                    (Mode::Fast, SharedString::new_static("Fast")),
                    (Mode::Accurate, SharedString::new_static("Accurate")),
                ],
                self.disabled_mode,
                move |next, _window, cx| {
                    entity_disabled.update(cx, |this, cx| {
                        this.disabled_mode = next;
                        cx.notify();
                    });
                },
            )
            .disabled(true);

            let stepper = ValueStepper::for_value(
                "typed-stepper",
                self.font_size,
                FONT_SPEC,
                move |next, _window, cx| {
                    entity_step.update(cx, |this, cx| {
                        this.font_size = next;
                        cx.notify();
                    });
                },
            );

            let chip =
                IconChoiceChip::new("icon-chip-1", Icon::new(IconName::Sparkles).size(px(14.0)))
                    .selected(self.chip_selected == 1)
                    .debug_selector("test-icon-chip")
                    .on_click(move |_ev, _window, cx| {
                        entity_chip.update(cx, |this, cx| {
                            this.chip_selected = 1;
                            cx.notify();
                        });
                    });

            let group = SettingGroup::new()
                .title("Promoted Group")
                .subtitle("Unified header with trailing action")
                .header_action(
                    div()
                        .debug_selector(|| "test-group-action".to_string())
                        .child("Action"),
                )
                .row(
                    SettingRow::new("Mode")
                        .leading_control(chip)
                        .control_debug_selector("test-row-control")
                        .control(seg),
                )
                .row(SettingRow::new("Disabled").control(disabled_seg))
                .row(SettingRow::new("Size").control(stepper));

            let body_group = SettingGroup::new()
                .title("Custom Body")
                .body(equal_width_row(
                    8.0,
                    [
                        LoadingCard::new("Loading")
                            .description("Preparing data")
                            .into_any_element(),
                        weighted_split_row(
                            6.0,
                            (1.0, div().child("Left").into_any_element()),
                            (2.0, div().child("Right").into_any_element()),
                        ),
                    ],
                ));

            let rail_section = RailSection::new("Shared").child(
                RailItem::new("test-rail-item", "Global")
                    .debug_selector(|| "test-rail-item".to_string())
                    .selected(self.rail_selected)
                    .muted(!self.rail_selected)
                    .leading_icon(IconName::Shield)
                    .on_click(move |_ev, _window, cx| {
                        entity_rail.update(cx, |this, cx| {
                            this.rail_selected = true;
                            cx.notify();
                        });
                    }),
            );

            let hover_bar = HoverActionBar::new("test-hover-bar", true).items_lazy(|| {
                vec![
                    HoverActionItem::button("test-hover-copy", IconName::Copy, "Copy")
                        .debug_selector("test-hover-copy")
                        .on_click(|_ev, _window, _cx| {}),
                    HoverActionItem::label("12:00").margin_left(px(2.0)),
                ]
            });

            v_flex()
                .size_full()
                .p(px(12.0))
                .gap(px(10.0))
                .child(group)
                .child(body_group)
                .child(rail_section)
                .child(hover_bar)
        }
    }

    assert_eq!(ConfirmTone::Danger.ui_tone(), UiTone::Danger);
    assert_eq!(ConfirmTone::Warning.ui_tone(), UiTone::Warn);
    assert_eq!(ToastTone::Success.ui_tone(), UiTone::Ok);
    assert_eq!(ToastTone::Error.ui_tone(), UiTone::Danger);

    let (window, mut visual_cx) = init_light_window(cx, 640.0, 640.0, |_, cx| PromotedHarness {
        mode: Mode::Fast,
        disabled_mode: Mode::Fast,
        font_size: 12,
        chip_selected: 0,
        rail_selected: false,
        rounded_input: cx.new(|cx| TextInputView::with_rounded("Name", "alpha", cx)),
        search_input: cx.new(|cx| TextInputView::with_search("Filter", cx)),
        small_input: cx.new(|cx| TextInputView::with_small("Hex", "#123456", cx)),
        masked_input: cx.new(|cx| TextInputView::with_masked("Secret", "tok", cx)),
        notes_area: cx.new(|cx| TextAreaView::with_lines(2, 6, "Notes", cx)),
    });

    visual_cx.read(|cx| {
        let view = window.read(cx).expect("harness");
        assert_eq!(view.rounded_input.read(cx).text(), "alpha");
        assert!(view.search_input.read(cx).is_empty());
        assert_eq!(view.small_input.read(cx).text(), "#123456");
        assert_eq!(view.masked_input.read(cx).text(), "tok");
        assert!(view.notes_area.read(cx).is_empty());
    });

    assert!(visual_cx.debug_bounds("test-group-action").is_some());
    assert!(visual_cx.debug_bounds("test-row-control").is_some());
    assert!(visual_cx.debug_bounds("test-hover-copy").is_some());

    // RailSection renders divider, label, and interactive RailItem with leading_icon.
    let rail_bounds = require_bounds(&mut visual_cx, "test-rail-item");
    click_bounds(&mut visual_cx, rail_bounds);

    assert!(
        window
            .read_with(&visual_cx, |v, _| v.rail_selected)
            .expect("rail_selected")
    );

    // Typed SegmentedControl switches enum value on click.
    let seg_item = require_bounds(&mut visual_cx, "segmented-item:typed-seg:1");
    click_bounds(&mut visual_cx, seg_item);
    assert_eq!(
        window.read_with(&visual_cx, |v, _| v.mode).expect("mode"),
        Mode::Accurate
    );

    // Disabled SegmentedControl ignores clicks.
    let disabled_item = require_bounds(&mut visual_cx, "segmented-item:disabled-seg:1");
    click_bounds(&mut visual_cx, disabled_item);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.disabled_mode)
            .expect("disabled mode"),
        Mode::Fast
    );

    // Typed ValueStepper increments, clamps at max, and resets back to default.
    let inc = require_bounds(&mut visual_cx, "typed-stepper-inc");
    click_bounds(&mut visual_cx, inc);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.font_size)
            .expect("stepped font_size"),
        14
    );

    let reset = require_bounds(&mut visual_cx, "typed-stepper-reset");
    click_bounds(&mut visual_cx, reset);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.font_size)
            .expect("reset font_size"),
        12
    );

    // IconChoiceChip responds to click.
    let chip_bounds = require_bounds(&mut visual_cx, "test-icon-chip");
    click_bounds(&mut visual_cx, chip_bounds);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.chip_selected)
            .expect("chip_selected"),
        1
    );
}

#[gpui::test]
fn phase3_pane_header_tab_strip_split_button_banner_and_empty_state_work(cx: &mut TestAppContext) {
    struct Phase3Harness {
        tab_strip: TabStripState,
        selected_tab: usize,
        closed_tab: Option<usize>,
        primary_clicks: usize,
        menu_clicks: usize,
        banner_clicks: usize,
    }

    impl Render for Phase3Harness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let weak_edges = cx.weak_entity();
            let selected_tab = self.selected_tab;

            let mut strip =
                ScrollableTabStrip::new("test-tab-strip", &self.tab_strip, cx.entity_id())
                    .fade_selectors("test-tabs-fade-left", "test-tabs-fade-right")
                    .on_fade_edges_change(move |edges, cx| {
                        let _ = weak_edges.update(cx, |this, cx| {
                            if this.tab_strip.set_fade_edges(edges) {
                                cx.notify();
                            }
                        });
                    });

            for idx in 0..2 {
                strip = strip.child(
                    TabPill::new(format!("test-tab-{idx}"), format!("Tab {idx}"))
                        .selected(selected_tab == idx)
                        .on_select(cx.listener(move |this, _ev, _window, cx| {
                            if this.selected_tab != idx {
                                this.selected_tab = idx;
                                cx.notify();
                            }
                        }))
                        .close_button(
                            format!("test-tab-close-{idx}"),
                            "Close",
                            cx.listener(move |this, _ev, _window, cx| {
                                this.closed_tab = Some(idx);
                                cx.notify();
                            }),
                        ),
                );
            }

            let entity_menu = cx.entity();

            let split = SplitButton::new("test-split-primary", "New Terminal")
                .icon(IconName::Terminal)
                .debug_selector(|| "test-split-root".to_string())
                .primary_debug_selector(|| "test-split-primary".to_string())
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.primary_clicks += 1;
                    cx.notify();
                }))
                .menu(
                    "test-split-menu",
                    "test-split-trigger",
                    move |_window, _cx| {
                        let entity_menu = entity_menu.clone();

                        vec![
                            ContextMenuItem::action("PowerShell", move |_window, cx| {
                                entity_menu.update(cx, |this, cx| {
                                    this.menu_clicks += 1;
                                    cx.notify();
                                });
                            })
                            .with_debug_selector("test-split-menu-item"),
                        ]
                    },
                )
                .menu_trigger_debug_selector("test-split-trigger");

            let banner = Banner::with_body(UiTone::Warn, div().child("Docked banner"))
                .rounded_top(px(12.0))
                .align_top()
                .debug_selector(|| "test-docked-banner".to_string())
                .action(
                    Button::new("test-banner-act-1", "Dismiss")
                        .debug_selector(|| "test-banner-act-1".to_string())
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.banner_clicks += 1;
                            cx.notify();
                        })),
                )
                .action(
                    Button::new("test-banner-act-2", "Reload")
                        .debug_selector(|| "test-banner-act-2".to_string())
                        .size(UiSize::Xs)
                        .primary(),
                );

            let empty = EmptyState::new(IconName::Sparkles, "Nothing yet")
                .compact()
                .icon_tile_bordered()
                .debug_selector(|| "test-empty-tile".to_string())
                .footer(div().child("Footer note"));

            v_flex()
                .relative()
                .size_full()
                .gap(px(8.0))
                .child(
                    PaneHeaderBar::new()
                        .debug_selector(|| "test-pane-header".to_string())
                        .leading(div().child("Header title"))
                        .trailing(split),
                )
                .child(div().h(px(34.0)).w_full().child(strip))
                .child(banner)
                .child(empty)
                .child(OverlayHost::new())
        }
    }

    let (window, mut visual_cx) = init_light_window(cx, 640.0, 480.0, |_, _| Phase3Harness {
        tab_strip: TabStripState::new(),
        selected_tab: 0,
        closed_tab: None,
        primary_clicks: 0,
        menu_clicks: 0,
        banner_clicks: 0,
    });

    assert!(visual_cx.debug_bounds("test-pane-header").is_some());
    assert!(visual_cx.debug_bounds("test-docked-banner").is_some());
    assert!(visual_cx.debug_bounds("test-banner-act-2").is_some());
    assert!(visual_cx.debug_bounds("test-empty-tile").is_some());

    // Selecting tab 1 updates selected_tab.
    let tab1 = require_bounds(&mut visual_cx, "test-tab-1");
    click_bounds(&mut visual_cx, tab1);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.selected_tab)
            .expect("selected_tab"),
        1
    );

    // Clicking tab 0's close button invokes close without switching selected_tab back to 0.
    let close0 = require_bounds(&mut visual_cx, "test-tab-close-0");
    click_bounds(&mut visual_cx, close0);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| (v.selected_tab, v.closed_tab))
            .expect("close state"),
        (1, Some(0))
    );

    // SplitButton primary click triggers primary callback.
    let primary_btn = require_bounds(&mut visual_cx, "test-split-primary");
    click_bounds(&mut visual_cx, primary_btn);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.primary_clicks)
            .expect("primary_clicks"),
        1
    );

    // SplitButton chevron opens menu and selecting an item triggers menu callback.
    mouse_down_selector(&mut visual_cx, "test-split-trigger");
    let menu_item = require_bounds(&mut visual_cx, "test-split-menu-item");
    click_bounds(&mut visual_cx, menu_item);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.menu_clicks)
            .expect("menu_clicks"),
        1
    );

    // Docked Banner multi-action button works.
    let banner_btn = require_bounds(&mut visual_cx, "test-banner-act-1");
    click_bounds(&mut visual_cx, banner_btn);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.banner_clicks)
            .expect("banner_clicks"),
        1
    );
}

#[gpui::test]
fn phase4_cards_floating_bar_copy_button_badges_and_pickers_work(cx: &mut TestAppContext) {
    struct Phase4Harness {
        card_open: bool,
        expanded: bool,
        copied: bool,
        bar_clicks: usize,
        parent_clicks: usize,
        badge_clicks: usize,
        choice_selected: bool,
        menu_open: bool,
        menu_clicks: usize,
    }

    impl Render for Phase4Harness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = cx.theme();

            let disclosure = DisclosureCard::new("test-disclosure-card", self.card_open)
                .chevron(ChevronPlacement::Left)
                .leading(IconBadge::new(IconName::FileText).tone(UiTone::Accent))
                .title(div().child("Summary"))
                .badge(
                    Badge::new("v1.0")
                        .bordered()
                        .mono()
                        .debug_selector(|| "test-mono-badge".to_string())
                        .on_click(
                            "test-mono-badge",
                            cx.listener(|this, _ev, _window, cx| {
                                this.badge_clicks += 1;
                                cx.notify();
                            }),
                        ),
                )
                .trailing(
                    CopyButton::icon("test-copy-icon")
                        .copied(self.copied)
                        .debug_selector(|| "test-copy-icon".to_string())
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.copied = !this.copied;
                            cx.notify();
                        })),
                )
                .header_debug_selector(|| "test-disclosure-header".to_string())
                .body_debug_selector(|| "test-disclosure-body".to_string())
                .on_toggle(cx.listener(|this, _ev, _window, cx| {
                    this.card_open = !this.card_open;
                    cx.notify();
                }))
                .body(div().p(px(8.0)).child("Expanded card details"))
                .footer(
                    ExpandFooterBar::new(
                        "test-expand-footer",
                        if self.expanded {
                            "Show less"
                        } else {
                            "Show more"
                        },
                    )
                    .icon(IconName::ChevronDown)
                    .debug_selector(|| "test-expand-footer".to_string())
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.expanded = !this.expanded;
                        cx.notify();
                    })),
                );

            let bar_host = div()
                .id("test-bar-parent")
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.parent_clicks += 1;
                    cx.notify();
                }))
                .child(
                    FloatingActionBar::inline("test-inline-bar")
                        .compact()
                        .debug_selector("test-inline-bar")
                        .items([
                            FloatingActionItem::button("test-bar-copy", IconName::Copy, "Copy")
                                .debug_selector("test-bar-copy")
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.bar_clicks += 1;
                                    cx.notify();
                                })),
                            FloatingActionItem::separator(),
                            FloatingActionItem::button("test-bar-run", IconName::RotateCcw, "Run"),
                        ]),
                );

            let choice = ChoiceCard::with_body("test-multi-choice", div().child("Option A"))
                .compact()
                .multi_select(true)
                .selected(self.choice_selected)
                .shortcut("1")
                .shortcut_debug_selector(|| "test-choice-kbd".to_string())
                .debug_selector(|| "test-multi-choice".to_string())
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.choice_selected = !this.choice_selected;
                    cx.notify();
                }));

            let picker = CardShell::inset()
                .radius(px(8.0))
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .debug_selector(|| "test-inset-shell".to_string())
                .child(
                    PickerList::keyed_max_height("test-picker-list", px(90.0))
                        .p(px(4.0))
                        .gap(px(2.0))
                        .child(div().child("Row 1"))
                        .child(div().child("Row 2")),
                );

            let mut root = v_flex()
                .relative()
                .size_full()
                .p(px(12.0))
                .gap(px(8.0))
                .child(disclosure)
                .child(bar_host)
                .child(choice)
                .child(picker);

            if self.menu_open {
                let entity = cx.entity().clone();

                root = root.child(
                    ContextMenu::new(
                        "test-header-menu",
                        point(px(20.0), px(20.0)),
                        vec![
                            ContextMenuItem::action("Open", move |_window, cx| {
                                entity.update(cx, |this, cx| {
                                    this.menu_clicks += 1;
                                    this.menu_open = false;
                                    cx.notify();
                                });
                            })
                            .with_debug_selector("test-header-menu-item"),
                        ],
                    )
                    .header(
                        div()
                            .debug_selector(|| "test-context-menu-header".to_string())
                            .p(px(8.0))
                            .child("https://example.com"),
                    ),
                );
            }

            root.child(OverlayHost::new())
        }
    }

    let (window, mut visual_cx) = init_light_window(cx, 640.0, 560.0, |_, _| Phase4Harness {
        card_open: false,
        expanded: false,
        copied: false,
        bar_clicks: 0,
        parent_clicks: 0,
        badge_clicks: 0,
        choice_selected: false,
        menu_open: true,
        menu_clicks: 0,
    });

    // ContextMenu header and item render inside OverlayHost and close on click.
    assert!(visual_cx.debug_bounds("test-context-menu-header").is_some());
    let menu_item = require_bounds(&mut visual_cx, "test-header-menu-item");
    click_bounds(&mut visual_cx, menu_item);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| (v.menu_clicks, v.menu_open))
            .expect("menu state"),
        (1, false)
    );

    advance_clock(&mut visual_cx, Duration::from_millis(200));

    assert!(visual_cx.debug_bounds("test-inset-shell").is_some());
    assert!(visual_cx.debug_bounds("test-choice-kbd").is_some());
    assert!(visual_cx.debug_bounds("test-disclosure-body").is_none());

    // CopyButton inside DisclosureCard toggles copied state without toggling card open.
    let copy_btn = require_bounds(&mut visual_cx, "test-copy-icon");
    click_bounds(&mut visual_cx, copy_btn);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| (v.copied, v.card_open))
            .expect("copy state"),
        (true, false)
    );

    // Clickable Badge triggers its own handler without toggling the parent DisclosureCard.
    let badge = require_bounds(&mut visual_cx, "test-mono-badge");
    click_bounds(&mut visual_cx, badge);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| (v.badge_clicks, v.card_open))
            .expect("badge state"),
        (1, false)
    );

    // Clicking DisclosureCard header opens the body.
    let header = require_bounds(&mut visual_cx, "test-disclosure-header");
    click_bounds(&mut visual_cx, header);

    assert!(
        window
            .read_with(&visual_cx, |v, _| v.card_open)
            .expect("card_open")
    );
    assert!(visual_cx.debug_bounds("test-disclosure-body").is_some());

    // ExpandFooterBar triggers its click handler.
    let footer = require_bounds(&mut visual_cx, "test-expand-footer");
    click_bounds(&mut visual_cx, footer);

    assert!(
        window
            .read_with(&visual_cx, |v, _| v.expanded)
            .expect("expanded")
    );

    // FloatingActionBar button triggers action and blocks propagation to its parent container.
    let bar_btn = require_bounds(&mut visual_cx, "test-bar-copy");
    click_bounds(&mut visual_cx, bar_btn);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| (v.bar_clicks, v.parent_clicks))
            .expect("bar clicks"),
        (1, 0)
    );

    // Multi-select ChoiceCard toggles selected state on click.
    let choice_btn = require_bounds(&mut visual_cx, "test-multi-choice");
    click_bounds(&mut visual_cx, choice_btn);

    assert!(
        window
            .read_with(&visual_cx, |v, _| v.choice_selected)
            .expect("choice_selected")
    );
}

#[gpui::test]
fn phase5_key_value_drawer_footer_and_analytics_extensions_work(cx: &mut TestAppContext) {
    struct Phase5Harness {
        rows: Vec<(String, String, bool)>,
        footer_cancelled: usize,
        footer_submitted: usize,
        series_hidden: bool,
        active_sort: &'static str,
    }

    impl Render for Phase5Harness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = cx.theme();

            let kv_rows = self
                .rows
                .iter()
                .enumerate()
                .map(|(idx, (k, v, revealed))| {
                    KeyValueRow::new(div().child(k.clone()), div().child(v.clone()))
                        .debug_selector(move || format!("test-kv-row:{idx}"))
                        .mask_toggle(
                            SharedString::from(format!("test-kv-mask-{idx}")),
                            *revealed,
                            "Show",
                            "Hide",
                            cx.listener(move |this, _ev, _window, cx| {
                                if let Some(row) = this.rows.get_mut(idx) {
                                    row.2 = !row.2;
                                    cx.notify();
                                }
                            }),
                        )
                        .remove_button(
                            SharedString::from(format!("test-kv-remove-{idx}")),
                            cx.listener(move |this, _ev, _window, cx| {
                                if idx < this.rows.len() {
                                    this.rows.remove(idx);
                                    cx.notify();
                                }
                            }),
                        )
                })
                .collect();

            let kv_editor = KeyValueEditor::new(kv_rows)
                .debug_selector(|| "test-kv-editor".to_string())
                .empty_label("No variables")
                .add_button(
                    "test-kv-add",
                    "Add variable",
                    cx.listener(|this, _ev, _window, cx| {
                        this.rows.push(("NEW_KEY".into(), "val".into(), false));
                        cx.notify();
                    }),
                );

            let footer = InlineDrawerFooter::new()
                .error(Some(SharedString::from("Invalid format")))
                .cancel_button(
                    "test-drawer-cancel",
                    "Cancel",
                    cx.listener(|this, _ev, _window, cx| {
                        this.footer_cancelled += 1;
                        cx.notify();
                    }),
                )
                .submit_button(
                    "test-drawer-submit",
                    "Import",
                    false,
                    cx.listener(|this, _ev, _window, cx| {
                        this.footer_submitted += 1;
                        cx.notify();
                    }),
                );

            let drag_pill = DragPreviewPill::new("Model A").trailing(
                div()
                    .debug_selector(|| "test-drag-trailing".to_string())
                    .child("128k"),
            );

            let chart = StackedBarChartCard::new(
                "test-stacked-chart",
                "Daily Usage",
                "Last 2 days",
                vec![StackedBarColumn {
                    top_label: Some(SharedString::from("10")),
                    x_label: SharedString::from("Mon"),
                    segments: vec![(theme.accent, 10)],
                    tooltip: StructuredTooltipData::new("Mon"),
                }],
                10,
            )
            .plot_height(48.0)
            .legend_items([ChartLegendItem::new(theme.accent, "Series A")
                .hidden(self.series_hidden)
                .on_click(
                    "test-legend-series-a",
                    cx.listener(|this, _ev, _window, cx| {
                        this.series_hidden = !this.series_hidden;
                        cx.notify();
                    }),
                )]);

            let table = AnalyticsTableCard::new(
                "Active Tabs",
                "Memory usage",
                vec![
                    TableColumn::flex("Tab"),
                    TableColumn::numeric("Bytes", px(80.0)).sortable(
                        "test-sort-bytes",
                        self.active_sort == "bytes",
                        cx.listener(|this, _ev, _window, cx| {
                            this.active_sort = "bytes";
                            cx.notify();
                        }),
                    ),
                ],
                vec![
                    div()
                        .debug_selector(|| "test-table-row-0".to_string())
                        .child("Main Chat")
                        .into_any_element(),
                ],
                "Empty",
            )
            .toolbar(
                div()
                    .debug_selector(|| "test-table-toolbar".to_string())
                    .child("Filter toolbar"),
            )
            .header_bg(theme.bg_panel);

            v_flex()
                .size_full()
                .p(px(12.0))
                .gap(px(8.0))
                .child(kv_editor)
                .child(footer)
                .child(drag_pill)
                .child(chart)
                .child(table)
        }
    }

    let (window, mut visual_cx) = init_light_window(cx, 720.0, 680.0, |_, _| Phase5Harness {
        rows: vec![("API_KEY".into(), "secret".into(), false)],
        footer_cancelled: 0,
        footer_submitted: 0,
        series_hidden: false,
        active_sort: "name",
    });

    assert!(visual_cx.debug_bounds("test-kv-editor").is_some());
    assert!(visual_cx.debug_bounds("test-kv-row:0").is_some());
    assert!(visual_cx.debug_bounds("test-drag-trailing").is_some());
    assert!(visual_cx.debug_bounds("test-table-toolbar").is_some());
    assert!(visual_cx.debug_bounds("test-table-row-0").is_some());

    // Toggle secret visibility on row 0.
    let mask_btn = require_bounds(&mut visual_cx, "test-kv-mask-0");
    click_bounds(&mut visual_cx, mask_btn);

    assert!(
        window
            .read_with(&visual_cx, |v, _| v.rows[0].2)
            .expect("mask state")
    );

    // Add a new row, then remove row 0.
    let add_btn = require_bounds(&mut visual_cx, "test-kv-add");
    click_bounds(&mut visual_cx, add_btn);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.rows.len())
            .expect("row count after add"),
        2
    );

    let remove_btn = require_bounds(&mut visual_cx, "test-kv-remove-0");
    click_bounds(&mut visual_cx, remove_btn);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.rows.len())
            .expect("row count after remove"),
        1
    );

    // Click InlineDrawerFooter cancel and submit buttons.
    let cancel_btn = require_bounds(&mut visual_cx, "test-drawer-cancel");
    click_bounds(&mut visual_cx, cancel_btn);
    let submit_btn = require_bounds(&mut visual_cx, "test-drawer-submit");
    click_bounds(&mut visual_cx, submit_btn);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| (v.footer_cancelled, v.footer_submitted))
            .expect("footer clicks"),
        (1, 1)
    );

    // Toggle interactive StackedBarChartCard legend chip.
    let legend_chip = require_bounds(&mut visual_cx, "test-legend-series-a");
    click_bounds(&mut visual_cx, legend_chip);

    assert!(
        window
            .read_with(&visual_cx, |v, _| v.series_hidden)
            .expect("series_hidden")
    );

    // Click sortable AnalyticsTableCard column header.
    let sort_col = require_bounds(&mut visual_cx, "test-sort-bytes");
    click_bounds(&mut visual_cx, sort_col);

    assert_eq!(
        window
            .read_with(&visual_cx, |v, _| v.active_sort)
            .expect("active_sort"),
        "bytes"
    );
}

#[gpui::test]
fn badged_icon_renders_corner_badges_in_expected_quadrants(cx: &mut TestAppContext) {
    struct BadgedIconHarness;

    impl Render for BadgedIconHarness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = cx.theme();

            h_stack(16.0)
                .size_full()
                .p(px(20.0))
                .child(
                    div().group("badged-row").child(
                        BadgedIcon::new(
                            Icon::new(IconName::Folder)
                                .size(px(16.0))
                                .color(theme.fg_muted)
                                .group_hover_color("badged-row", theme.fg_primary),
                        )
                        .debug_selector(|| "test-badged-folder".to_string())
                        .cutout_bg(theme.bg_frame)
                        .cutout_group_hover_bg("badged-row", theme.bg_control_hover)
                        .badge(
                            CornerBadge::icon(IconCorner::BottomRight, IconName::Pin)
                                .debug_selector(|| "test-badged-pin".to_string()),
                        ),
                    ),
                )
                .child(
                    BadgedIcon::with_content(
                        px(20.0),
                        div().size(px(20.0)).rounded_full().bg(theme.bg_control),
                    )
                    .debug_selector(|| "test-badged-avatar".to_string())
                    .cutout_bg(theme.bg_frame)
                    .badge(
                        CornerBadge::dot(IconCorner::TopRight, theme.accent)
                            .debug_selector(|| "test-badged-dot".to_string()),
                    ),
                )
        }
    }

    let (_window, mut visual_cx) = init_light_window(cx, 240.0, 100.0, |_, _| BadgedIconHarness);

    let folder_bounds = require_bounds(&mut visual_cx, "test-badged-folder");
    let pin_bounds = require_bounds(&mut visual_cx, "test-badged-pin");
    assert!(pin_bounds.center().x >= folder_bounds.center().x);
    assert!(pin_bounds.center().y >= folder_bounds.center().y);

    let avatar_bounds = require_bounds(&mut visual_cx, "test-badged-avatar");
    let dot_bounds = require_bounds(&mut visual_cx, "test-badged-dot");
    assert!(dot_bounds.center().x >= avatar_bounds.center().x);
    assert!(dot_bounds.center().y <= avatar_bounds.center().y);
}
