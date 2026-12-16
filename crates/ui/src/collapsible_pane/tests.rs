use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render, Styled,
    TestAppContext, Window, WindowAppearance, div, px,
};

use super::{CollapsiblePane, CollapsiblePaneMotion, PaneEdge};
use crate::pane_slot::PaneSlot;
use crate::resizable_split::ResizableSplit;

struct CountingPaneView {
    label: &'static str,
    selector: &'static str,
    counter: usize,
    render_count: Rc<Cell<usize>>,
}

impl CountingPaneView {
    fn new(label: &'static str, selector: &'static str, render_count: Rc<Cell<usize>>) -> Self {
        Self {
            label,
            selector,
            counter: 0,
            render_count,
        }
    }

    fn bump(&mut self, cx: &mut Context<Self>) {
        self.counter += 1;

        cx.notify();
    }
}

impl Render for CountingPaneView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let selector = self.selector;

        div()
            .debug_selector(move || selector.to_string())
            .size_full()
            .child(format!("{}: {}", self.label, self.counter))
    }
}

struct LeftDrawerHost {
    open: bool,
    size_px: f32,
    animate: bool,
    fade: bool,
    build_count: Rc<Cell<usize>>,
}

impl Render for LeftDrawerHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let builds = Rc::clone(&self.build_count);

        div()
            .flex()
            .flex_row()
            .size_full()
            .child(
                CollapsiblePane::new("left-drawer-pane", PaneEdge::Left)
                    .open(self.open)
                    .size(px(self.size_px))
                    .animate(self.animate)
                    .fade(self.fade)
                    .debug_selector("left-drawer-wrapper")
                    .resizable(ResizableSplit::horizontal(
                        "left-drawer-split",
                        self.size_px,
                        160.0,
                        420.0,
                        220.0,
                    ))
                    .child(move |_open_size| {
                        builds.set(builds.get() + 1);

                        div()
                            .debug_selector(|| "left-drawer-inner".to_string())
                            .size_full()
                            .into_any_element()
                    }),
            )
            .child(div().flex_1().min_w_0().h_full())
    }
}

#[gpui::test]
fn left_edge_slides_as_drawer_with_fixed_inner_width_and_unmounts_at_zero(cx: &mut TestAppContext) {
    cx.update(|cx| crate::init(cx, WindowAppearance::Dark));

    let build_count = Rc::new(Cell::new(0));

    let (host, visual_cx) = cx.add_window_view(|_window, _cx| LeftDrawerHost {
        open: true,
        size_px: 220.0,
        animate: true,
        fade: true,
        build_count: Rc::clone(&build_count),
    });

    visual_cx.run_until_parked();

    let expected_open = 220.0 + f32::from(ResizableSplit::DEFAULT_THICKNESS);

    let initial_wrapper = visual_cx
        .debug_bounds("left-drawer-wrapper")
        .expect("initial left wrapper bounds");

    assert!(
        (f32::from(initial_wrapper.size.width) - expected_open).abs() < 1.0,
        "expected initial width {expected_open}, got {}",
        f32::from(initial_wrapper.size.width)
    );

    let initial_inner = visual_cx
        .debug_bounds("left-drawer-inner")
        .expect("initial left inner bounds");

    assert!((f32::from(initial_inner.size.width) - 220.0).abs() < 1.0);
    assert!((f32::from(initial_inner.origin.x) - f32::from(initial_wrapper.origin.x)).abs() < 1.0);

    let initial_idle = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        initial_idle, 0,
        "initial mount should not schedule idle frames"
    );

    // Collapse with animation.
    host.update(visual_cx, |view, cx| {
        view.open = false;
        view.animate = true;

        cx.notify();
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let frame_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        frame_callbacks > 0,
        "collapse spring should schedule frames"
    );

    let mid_wrapper = visual_cx
        .debug_bounds("left-drawer-wrapper")
        .expect("mid-collapse wrapper bounds");

    let mid_width = f32::from(mid_wrapper.size.width);

    assert!(
        mid_width > 5.0 && mid_width < expected_open - 5.0,
        "expected mid-collapse width between 5 and {}, got {mid_width}",
        expected_open - 5.0
    );

    let mid_inner = visual_cx
        .debug_bounds("left-drawer-inner")
        .expect("mid-collapse inner bounds");

    // Inner content keeps fixed open width (zero internal reflow) and slides leftward.
    assert!(
        (f32::from(mid_inner.size.width) - 220.0).abs() < 1.0,
        "inner content width must stay fixed at 220px mid-collapse, got {}",
        f32::from(mid_inner.size.width)
    );

    assert!(
        f32::from(mid_inner.origin.x) < f32::from(mid_wrapper.origin.x) - 1.0,
        "left-edge drawer content should slide left past wrapper origin: inner_x={}, wrapper_x={}",
        f32::from(mid_inner.origin.x),
        f32::from(mid_wrapper.origin.x)
    );

    let inner_right = f32::from(mid_inner.origin.x) + f32::from(mid_inner.size.width);

    let expected_inner_right =
        f32::from(mid_wrapper.origin.x) + mid_width - f32::from(ResizableSplit::DEFAULT_THICKNESS);

    assert!(
        (inner_right - expected_inner_right).abs() < 1.5,
        "inner content right edge should stay flush with split handle: got {inner_right}, expected {expected_inner_right}"
    );

    // Let spring settle to 0px.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let settled_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        settled_callbacks, 0,
        "settled spring must not schedule idle frames"
    );

    let closed_wrapper = visual_cx
        .debug_bounds("left-drawer-wrapper")
        .expect("closed wrapper bounds");

    assert!(
        f32::from(closed_wrapper.size.width) <= CollapsiblePaneMotion::DEFAULT_EPSILON_PX,
        "collapsed wrapper should settle to <= 0.5px, got {}",
        f32::from(closed_wrapper.size.width)
    );

    assert!(
        visual_cx.debug_bounds("left-drawer-inner").is_none(),
        "inner content must unmount once settled at 0px"
    );

    // Re-rendering host while closed must not invoke the lazy child builder.
    let builds_at_close = build_count.get();

    host.update(visual_cx, |_view, cx| cx.notify());
    visual_cx.run_until_parked();

    assert_eq!(
        build_count.get(),
        builds_at_close,
        "lazy builder must not run while settled collapsed"
    );
}

struct RightAndBottomHost {
    right_open: bool,
    right_width: f32,
    bottom_open: bool,
    bottom_height: f32,
    animate: bool,
}

impl Render for RightAndBottomHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .size_full()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(div().flex_1().min_h_0().w_full())
                    .child(
                        CollapsiblePane::new("bottom-drawer-pane", PaneEdge::Bottom)
                            .open(self.bottom_open)
                            .size(px(self.bottom_height))
                            .animate(self.animate)
                            .close_spring(CollapsiblePaneMotion::CLOSE_SPRING)
                            .debug_selector("bottom-drawer-wrapper")
                            .resizable(ResizableSplit::vertical(
                                "bottom-drawer-split",
                                self.bottom_height,
                                120.0,
                                400.0,
                                180.0,
                            ))
                            .child(|_| {
                                div()
                                    .debug_selector(|| "bottom-drawer-inner".to_string())
                                    .size_full()
                                    .into_any_element()
                            }),
                    ),
            )
            .child(
                CollapsiblePane::new("right-drawer-pane", PaneEdge::Right)
                    .open(self.right_open)
                    .size(px(self.right_width))
                    .animate(self.animate)
                    .debug_selector("right-drawer-wrapper")
                    .resizable(ResizableSplit::horizontal(
                        "right-drawer-split",
                        self.right_width,
                        180.0,
                        420.0,
                        260.0,
                    ))
                    .child(|_| {
                        div()
                            .debug_selector(|| "right-drawer-inner".to_string())
                            .size_full()
                            .into_any_element()
                    }),
            )
    }
}

#[gpui::test]
fn right_and_bottom_edges_animate_and_snap_when_animate_disabled(cx: &mut TestAppContext) {
    cx.update(|cx| crate::init(cx, WindowAppearance::Dark));

    let (host, visual_cx) = cx.add_window_view(|_window, _cx| RightAndBottomHost {
        right_open: false,
        right_width: 260.0,
        bottom_open: false,
        bottom_height: 180.0,
        animate: false,
    });

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("right-drawer-inner").is_none());
    assert!(visual_cx.debug_bounds("bottom-drawer-inner").is_none());

    // Open both with spring animation.
    host.update(visual_cx, |view, cx| {
        view.right_open = true;
        view.bottom_open = true;
        view.animate = true;

        cx.notify();
    });

    visual_cx.run_until_parked();

    // Frame 0 of opening pre-mounts inner subtrees so focus & PaneSlot caches warm immediately.
    assert!(
        visual_cx.debug_bounds("right-drawer-inner").is_some(),
        "right pane should pre-mount on open frame 0"
    );
    assert!(
        visual_cx.debug_bounds("bottom-drawer-inner").is_some(),
        "bottom pane should pre-mount on open frame 0"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(callbacks > 0);

    let split_px = f32::from(ResizableSplit::DEFAULT_THICKNESS);

    let mid_right = visual_cx
        .debug_bounds("right-drawer-wrapper")
        .expect("mid right wrapper");

    let mid_right_inner = visual_cx
        .debug_bounds("right-drawer-inner")
        .expect("mid right inner");

    assert!(
        f32::from(mid_right.size.width) > 5.0
            && f32::from(mid_right.size.width) < 260.0 + split_px - 5.0
    );
    assert!((f32::from(mid_right_inner.size.width) - 260.0).abs() < 1.0);
    // Right edge places split first, then inner content immediately after split_px.
    assert!(
        (f32::from(mid_right_inner.origin.x) - (f32::from(mid_right.origin.x) + split_px)).abs()
            < 1.5
    );

    let mid_bottom = visual_cx
        .debug_bounds("bottom-drawer-wrapper")
        .expect("mid bottom wrapper");

    let mid_bottom_inner = visual_cx
        .debug_bounds("bottom-drawer-inner")
        .expect("mid bottom inner");

    assert!(
        f32::from(mid_bottom.size.height) > 5.0
            && f32::from(mid_bottom.size.height) < 180.0 + split_px - 5.0
    );
    assert!((f32::from(mid_bottom_inner.size.height) - 180.0).abs() < 1.0);
    assert!(
        (f32::from(mid_bottom_inner.origin.y) - (f32::from(mid_bottom.origin.y) + split_px)).abs()
            < 1.5
    );

    // Interrupting mid-flight with animate(false) snaps immediately on render and stops further frames.
    host.update(visual_cx, |view, cx| {
        view.right_width = 320.0;
        view.bottom_height = 220.0;
        view.animate = false;

        cx.notify();
    });

    visual_cx.run_until_parked();

    let snapped_right = visual_cx
        .debug_bounds("right-drawer-wrapper")
        .expect("snapped right wrapper");

    let snapped_bottom = visual_cx
        .debug_bounds("bottom-drawer-wrapper")
        .expect("snapped bottom wrapper");

    assert!((f32::from(snapped_right.size.width) - (320.0 + split_px)).abs() < 1.0);
    assert!((f32::from(snapped_bottom.size.height) - (220.0 + split_px)).abs() < 1.0);

    // Drain any frame callback queued before the mid-flight interruption, then confirm idle.
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let post_interrupt_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        post_interrupt_callbacks, 0,
        "interrupted spring must not schedule additional frames after snapping"
    );

    // Subsequent live resize with animate(false) snaps immediately with zero scheduled frames.
    host.update(visual_cx, |view, cx| {
        view.right_width = 340.0;
        view.bottom_height = 240.0;
        view.animate = false;

        cx.notify();
    });

    visual_cx.run_until_parked();

    let resize_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        resize_callbacks, 0,
        "animate(false) live resize must snap without scheduling frames"
    );

    let resized_right = visual_cx
        .debug_bounds("right-drawer-wrapper")
        .expect("resized right wrapper");

    let resized_bottom = visual_cx
        .debug_bounds("bottom-drawer-wrapper")
        .expect("resized bottom wrapper");

    assert!((f32::from(resized_right.size.width) - (340.0 + split_px)).abs() < 1.0);
    assert!((f32::from(resized_bottom.size.height) - (240.0 + split_px)).abs() < 1.0);
}

#[gpui::test]
fn reduce_motion_snaps_immediately_even_when_animate_is_true(cx: &mut TestAppContext) {
    cx.update(|cx| {
        crate::init(cx, WindowAppearance::Dark);

        cx.set_reduce_motion(true);
    });

    let build_count = Rc::new(Cell::new(0));

    let (host, visual_cx) = cx.add_window_view(|_window, _cx| LeftDrawerHost {
        open: true,
        size_px: 200.0,
        animate: true,
        fade: false,
        build_count,
    });

    visual_cx.run_until_parked();

    host.update(visual_cx, |view, cx| {
        view.open = false;
        view.animate = true;

        cx.notify();
    });

    visual_cx.run_until_parked();

    let callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(callbacks, 0, "reduce_motion must skip animation frames");

    let closed_wrapper = visual_cx
        .debug_bounds("left-drawer-wrapper")
        .expect("reduced motion closed wrapper");

    assert!(f32::from(closed_wrapper.size.width) <= 0.5);
    assert!(visual_cx.debug_bounds("left-drawer-inner").is_none());
}

struct MultiPaneHost {
    pane_a_open: bool,
    pane_b_open: bool,
    pane_a: Entity<CountingPaneView>,
    pane_b: Entity<CountingPaneView>,
    main_content: Entity<CountingPaneView>,
}

impl Render for MultiPaneHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .size_full()
            .child(
                CollapsiblePane::new(("multi-side", 1usize), PaneEdge::Left)
                    .open(self.pane_a_open)
                    .size(px(180.0))
                    .animate(false)
                    .debug_selector("multi-pane-a")
                    .pane(self.pane_a.clone()),
            )
            .child(PaneSlot::fill(self.main_content.clone()))
            .child(
                CollapsiblePane::new(("multi-side", 2usize), PaneEdge::Right)
                    .open(self.pane_b_open)
                    .size(px(200.0))
                    .animate(false)
                    .debug_selector("multi-pane-b")
                    .pane(self.pane_b.clone()),
            )
    }
}

#[gpui::test]
fn pane_slot_isolation_and_multi_instance_id_scoping(cx: &mut TestAppContext) {
    cx.update(|cx| crate::init(cx, WindowAppearance::Dark));

    let renders_a = Rc::new(Cell::new(0));
    let renders_b = Rc::new(Cell::new(0));
    let renders_main = Rc::new(Cell::new(0));

    let (host, visual_cx) = cx.add_window_view(|_window, cx| {
        let pane_a = cx.new(|_| CountingPaneView::new("a", "pane-a-inner", Rc::clone(&renders_a)));
        let pane_b = cx.new(|_| CountingPaneView::new("b", "pane-b-inner", Rc::clone(&renders_b)));

        let main_content =
            cx.new(|_| CountingPaneView::new("main", "main-inner", Rc::clone(&renders_main)));

        MultiPaneHost {
            pane_a_open: true,
            pane_b_open: true,
            pane_a,
            pane_b,
            main_content,
        }
    });

    visual_cx.run_until_parked();

    let init_a = renders_a.get();
    let init_b = renders_b.get();
    let init_main = renders_main.get();

    // Updating sibling main PaneSlot must not re-render either CollapsiblePane's PaneSlot.
    let main_entity = host.read_with(visual_cx, |view, _| view.main_content.clone());

    main_entity.update(visual_cx, |view, cx| view.bump(cx));
    visual_cx.run_until_parked();

    assert_eq!(renders_a.get(), init_a);
    assert_eq!(renders_b.get(), init_b);
    assert_eq!(renders_main.get(), init_main + 1);

    // Collapsing instance 1 leaves instance 2 intact (isolated tuple ElementIds).
    host.update(visual_cx, |view, cx| {
        view.pane_a_open = false;

        cx.notify();
    });

    visual_cx.run_until_parked();

    let bounds_a = visual_cx.debug_bounds("multi-pane-a").expect("bounds a");
    let bounds_b = visual_cx.debug_bounds("multi-pane-b").expect("bounds b");

    assert!(f32::from(bounds_a.size.width) <= 0.5);
    assert!((f32::from(bounds_b.size.width) - 200.0).abs() < 1.0);
    assert!(visual_cx.debug_bounds("pane-a-inner").is_none());
    assert!(visual_cx.debug_bounds("pane-b-inner").is_some());
}
