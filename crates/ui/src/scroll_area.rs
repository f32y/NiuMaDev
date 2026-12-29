use std::time::Duration;

use gpui::{
    AnyElement, App, ElementId, EntityId, InteractiveElement, IntoElement, ParentElement, Pixels,
    RenderOnce, ScrollDelta, ScrollEvent, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Window, div, point, px,
};

use crate::scrollbar::{SCROLLBAR_TRACK_WIDTH, Scrollbar};
use crate::styled_ext::v_flex;

const HORIZONTAL_WHEEL_LINE_PX: f32 = 28.0;

/// Translates a vertical-only wheel `ScrollEvent` (`dx == 0`, `dy != 0`) into a horizontal
/// scroll offset update on `handle`, notifying `notify_view` only when the offset changes.
///
/// When `require_shift` is `true`, unshifted vertical wheel events are left untouched so
/// outer vertical scroll containers keep working (e.g. code blocks/tables inside a chat);
/// when `false`, vertical wheel rolls scroll horizontally directly (e.g. horizontal tab strips).
/// Native horizontal wheel/trackpad deltas (`dx != 0`) are always left to GPUI's native scroller.
pub fn apply_vertical_wheel_to_horizontal_scroll(
    handle: &ScrollHandle,
    event: &ScrollEvent,
    require_shift: bool,
    notify_view: EntityId,
    cx: &mut App,
) -> bool {
    if require_shift && !event.modifiers.shift {
        return false;
    }

    let max_x = f32::from(handle.max_offset().x);

    if max_x <= 0.5 {
        return false;
    }

    let (dx, dy) = match event.delta {
        ScrollDelta::Lines(delta) => (
            delta.x * HORIZONTAL_WHEEL_LINE_PX,
            delta.y * HORIZONTAL_WHEEL_LINE_PX,
        ),
        ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
    };

    // Native horizontal wheel/trackpad events (and Windows Shift+wheel) already provide `dx`;
    // only translate vertical-only deltas to avoid double-applying scroll movement.
    if dx.abs() > 0.01 || dy.abs() <= 0.01 {
        return false;
    }

    let current = handle.offset();
    let next_x = (f32::from(current.x) + dy).clamp(-max_x, 0.0);

    if (next_x - f32::from(current.x)).abs() > 0.01 {
        handle.set_offset(point(px(next_x), current.y));
        cx.notify(notify_view);
    }

    cx.stop_propagation();

    true
}

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

#[derive(Clone, Copy, Debug)]
enum ScrollAreaHeight {
    Fill,
    Fixed(Pixels),
    Max(Pixels),
}

/// Vertically scrollable container paired with an overlay auto-hiding [`Scrollbar::vertical`].
///
/// Height sizing is explicit at construction time so callers can never create an unbounded
/// container that stretches to its content height and silently fails to scroll:
/// - [`ScrollArea::new`] binds an external `ScrollHandle` and fills its parent height
///   (`flex_1().min_h_0().h_full()`, overridable via `.h(...)` or `.max_h(...)`).
/// - [`ScrollArea::fill`] manages its own keyed `ScrollHandle` and fills its parent height
///   for full-pane, sidebar, and rail layouts.
/// - [`ScrollArea::bounded`] manages a keyed `ScrollHandle` and sizes to intrinsic content height
///   up to `max_height` for cards, previews, modals, menus, and popovers.
/// - [`ScrollArea::fixed`] manages a keyed `ScrollHandle` with a fixed viewport height.
///
/// By default, the overlay scrollbar auto-hides after [`Scrollbar::DEFAULT_AUTO_HIDE_DELAY`] of
/// inactivity (revealing on scroll or track hover) with zero idle redraws at rest.
#[derive(IntoElement)]
pub struct ScrollArea {
    id: ElementId,
    handle: Option<ScrollHandle>,
    sizing: ScrollAreaHeight,
    padding: Option<Pixels>,
    padding_x: Option<Pixels>,
    padding_y: Option<Pixels>,
    padding_bottom: Option<Pixels>,
    gap: Option<Pixels>,
    width: Option<Pixels>,
    auto_hide_delay: Option<Duration>,
    reveal_on_hover: bool,
    thumb_edge_inset: Option<Pixels>,
    debug_selector: Option<DebugSelectorFn>,
    children: Vec<AnyElement>,
}

impl ScrollArea {
    fn base(id: ElementId, handle: Option<ScrollHandle>, sizing: ScrollAreaHeight) -> Self {
        Self {
            id,
            handle,
            sizing,
            padding: None,
            padding_x: None,
            padding_y: None,
            padding_bottom: None,
            gap: None,
            width: None,
            auto_hide_delay: Some(Scrollbar::DEFAULT_AUTO_HIDE_DELAY),
            reveal_on_hover: true,
            thumb_edge_inset: None,
            debug_selector: None,
            children: Vec::new(),
        }
    }

    /// Creates a fill-height scroll container bound to an external `ScrollHandle`.
    pub fn new(id: impl Into<ElementId>, handle: ScrollHandle) -> Self {
        Self::base(id.into(), Some(handle), ScrollAreaHeight::Fill)
    }

    /// Creates a fill-height scroll container that manages its `ScrollHandle` in keyed window state.
    pub fn fill(id: impl Into<ElementId>) -> Self {
        Self::base(id.into(), None, ScrollAreaHeight::Fill)
    }

    /// Creates an auto-height scroll container capped at `max_height` that manages its
    /// `ScrollHandle` in keyed window state.
    pub fn bounded(id: impl Into<ElementId>, max_height: Pixels) -> Self {
        Self::base(id.into(), None, ScrollAreaHeight::Max(max_height))
    }

    /// Creates a fixed-height scroll container that manages its `ScrollHandle` in keyed window state.
    pub fn fixed(id: impl Into<ElementId>, height: Pixels) -> Self {
        Self::base(id.into(), None, ScrollAreaHeight::Fixed(height))
    }

    /// Binds an external `ScrollHandle` instead of allocating keyed window state.
    pub fn handle(mut self, handle: ScrollHandle) -> Self {
        self.handle = Some(handle);
        self
    }

    pub fn p(mut self, padding: Pixels) -> Self {
        self.padding = Some(padding);
        self
    }

    pub fn px(mut self, padding: Pixels) -> Self {
        self.padding_x = Some(padding);
        self
    }

    pub fn py(mut self, padding: Pixels) -> Self {
        self.padding_y = Some(padding);
        self
    }

    pub fn pb(mut self, padding: Pixels) -> Self {
        self.padding_bottom = Some(padding);
        self
    }

    pub fn pad_xy(self, x_px: f32, y_px: f32) -> Self {
        self.px(px(x_px)).py(px(y_px))
    }

    pub fn gap(mut self, gap: Pixels) -> Self {
        self.gap = Some(gap);
        self
    }

    pub fn w(mut self, width: Pixels) -> Self {
        self.width = Some(width);
        self
    }

    pub fn h(mut self, height: Pixels) -> Self {
        self.sizing = ScrollAreaHeight::Fixed(height);
        self
    }

    pub fn max_h(mut self, max_height: Pixels) -> Self {
        self.sizing = ScrollAreaHeight::Max(max_height);
        self
    }

    /// Overrides the auto-hide inactivity timeout (defaults to [`Scrollbar::DEFAULT_AUTO_HIDE_DELAY`]).
    pub fn auto_hide(mut self, delay: Duration) -> Self {
        self.auto_hide_delay = Some(delay);
        self
    }

    /// Keeps the vertical scrollbar visible whenever content overflows instead of auto-hiding.
    pub fn always_visible(mut self) -> Self {
        self.auto_hide_delay = None;
        self
    }

    /// Controls whether hovering the hidden right-edge track reveals an auto-hiding scrollbar.
    pub fn reveal_on_hover(mut self, reveal: bool) -> Self {
        self.reveal_on_hover = reveal;
        self
    }

    /// Overrides the distance between the scrollbar thumb and the outer track edge.
    pub fn thumb_edge_inset(mut self, inset: Pixels) -> Self {
        self.thumb_edge_inset = Some(inset);
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    pub fn children(mut self, children: impl IntoIterator<Item = impl IntoElement>) -> Self {
        self.children
            .extend(children.into_iter().map(IntoElement::into_any_element));
        self
    }
}

impl RenderOnce for ScrollArea {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let scrollbar_id = (self.id.clone(), "vscrollbar");

        let handle = match self.handle {
            Some(handle) => handle,
            None => {
                let state_id = (self.id.clone(), "vscroll-handle");
                window
                    .use_keyed_state(state_id, cx, |_, _| ScrollHandle::new())
                    .read(cx)
                    .clone()
            }
        };

        let mut scroller = v_flex()
            .id(self.id)
            .overflow_y_scroll()
            .track_scroll(&handle);

        let mut wrapper = div().relative().overflow_hidden();

        if let Some(w) = self.width {
            wrapper = wrapper.w(w);
        } else {
            wrapper = wrapper.w_full();
        }

        match self.sizing {
            ScrollAreaHeight::Fill => {
                scroller = scroller.size_full();
                wrapper = wrapper.flex_1().min_h_0().h_full();
            }
            ScrollAreaHeight::Fixed(h) => {
                scroller = scroller.size_full();
                wrapper = wrapper.h(h);
            }
            ScrollAreaHeight::Max(max_h) => {
                scroller = scroller.w_full().min_w_0().max_h(max_h);
                wrapper = wrapper.min_h_0();
            }
        }

        if let Some(selector) = self.debug_selector {
            scroller = scroller.debug_selector(selector);
        }
        if let Some(p) = self.padding {
            scroller = scroller.p(p);
        }
        if let Some(px_val) = self.padding_x {
            scroller = scroller.px(px_val);
        }
        if let Some(py_val) = self.padding_y {
            scroller = scroller.py(py_val);
        }
        if let Some(pb_val) = self.padding_bottom {
            scroller = scroller.pb(pb_val);
        }
        if let Some(gap) = self.gap {
            scroller = scroller.gap(gap);
        }

        for child in self.children {
            scroller = scroller.child(child);
        }

        let mut scrollbar = Scrollbar::vertical(handle)
            .id(scrollbar_id)
            .reveal_on_hover(self.reveal_on_hover);

        if let Some(delay) = self.auto_hide_delay {
            scrollbar = scrollbar.auto_hide(delay);
        }
        if let Some(inset) = self.thumb_edge_inset {
            scrollbar = scrollbar.thumb_edge_inset(inset);
        }

        wrapper.child(scroller).child(scrollbar)
    }
}

struct HorizontalScrollState {
    handle: ScrollHandle,
    has_overflow: bool,
}

impl HorizontalScrollState {
    fn new(handle: Option<ScrollHandle>) -> Self {
        Self {
            handle: handle.unwrap_or_default(),
            has_overflow: false,
        }
    }
}

/// Horizontally scrollable container paired with an always-visible-when-overflowing
/// [`Scrollbar::horizontal`] and `Shift + wheel` fallback scrolling for vertical-only mice.
///
/// Manages its own `ScrollHandle` via keyed GPUI window state unless an external handle is supplied.
#[derive(IntoElement)]
pub struct HorizontalScrollArea {
    id: SharedString,
    handle: Option<ScrollHandle>,
    reserve_scrollbar_space: bool,
    debug_selector: Option<DebugSelectorFn>,
    child: Option<AnyElement>,
}

impl HorizontalScrollArea {
    pub fn new(id: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            handle: None,
            reserve_scrollbar_space: true,
            debug_selector: None,
            child: None,
        }
    }

    /// Binds an external `ScrollHandle` instead of allocating keyed window state.
    pub fn handle(mut self, handle: ScrollHandle) -> Self {
        self.handle = Some(handle);
        self
    }

    /// Reserves bottom padding equal to the scrollbar track height while content overflows so
    /// the horizontal thumb never obscures the bottom line of content.
    pub fn reserve_scrollbar_space(mut self, reserve: bool) -> Self {
        self.reserve_scrollbar_space = reserve;
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.child = Some(child.into_any_element());
        self
    }
}

impl RenderOnce for HorizontalScrollArea {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state_id = ElementId::Name(SharedString::from(format!("{}-hscroll-state", self.id)));
        let scrollbar_id = ElementId::Name(SharedString::from(format!("{}-hscrollbar", self.id)));
        let external_handle = self.handle;
        let state = window.use_keyed_state(state_id, cx, |_, _| {
            HorizontalScrollState::new(external_handle.clone())
        });

        let (handle, has_overflow) = {
            let s = state.read(cx);
            (
                external_handle.unwrap_or_else(|| s.handle.clone()),
                s.has_overflow,
            )
        };

        let wheel_handle = handle.clone();
        let current_view = window.current_view();

        // Column flex with `items_start` keeps horizontal sizing on the cross axis so:
        // - fixed-width children never shrink under flex-shrink,
        // - `w_full().min_w(...)` children (tables) keep a definite width and wrap cells,
        // - `min_w_full().whitespace_nowrap()` children (code blocks) expand to their
        //   unwrapped text width so `overflow_x_scroll` computes a non-zero `max_offset().x`.
        let mut scroller = v_flex()
            .id(self.id)
            .items_start()
            .w_full()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&handle)
            .on_scroll(move |event: &ScrollEvent, _window, cx| {
                apply_vertical_wheel_to_horizontal_scroll(
                    &wheel_handle,
                    event,
                    true,
                    current_view,
                    cx,
                );
            });

        if self.reserve_scrollbar_space && has_overflow {
            scroller = scroller.pb(SCROLLBAR_TRACK_WIDTH);
        }
        if let Some(child) = self.child {
            scroller = scroller.child(child);
        }

        let mut scrollbar = Scrollbar::horizontal(handle).id(scrollbar_id);

        if self.reserve_scrollbar_space {
            let state_overflow = state.clone();

            scrollbar = scrollbar.on_overflow_change(move |now_overflow, view_id, cx| {
                if state_overflow.read(cx).has_overflow == now_overflow {
                    return;
                }

                state_overflow.update(cx, |s, _| {
                    s.has_overflow = now_overflow;
                });
                cx.defer(move |cx| {
                    cx.notify(view_id);
                });
            });
        }

        let mut wrapper = div().relative().w_full().overflow_hidden();

        if let Some(selector) = self.debug_selector {
            wrapper = wrapper.debug_selector(selector);
        }

        wrapper.child(scroller).child(scrollbar)
    }
}
