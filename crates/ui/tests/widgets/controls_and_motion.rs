use std::cell::Cell;
use std::time::Duration;

use gpui::{
    AppContext, Context, Entity, IntoElement, Modifiers, MouseExitEvent, ParentElement, Render,
    SharedString, Styled, Subscription, TestAppContext, Window, div, point, px,
};
use nmd_ui::{
    CollapsibleSectionHeader, CollapsibleSectionHeaderConfig, FileIcon, FileIconId, IconName,
    SectionHeaderEvent, Select, SelectAlign, SelectOption, UiTone, clear_file_icon_cache,
    dismiss_active_select, h_stack, has_active_select, is_select_open,
};

use super::common::{
    advance_clock, assert_idle_frames, click_bounds, init_dark_window, init_light_window,
    mouse_down_selector, mouse_move, require_bounds, step_frame,
};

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
