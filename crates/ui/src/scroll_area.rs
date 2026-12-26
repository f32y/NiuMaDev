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

/// Vertically scrollable container paired with an overlay [`Scrollbar::vertical`].
///
/// - [`ScrollArea::new`] binds an external `ScrollHandle` and fills its parent height
///   (`flex_1().min_h_0()`, or explicit `.h(...)`) for full-pane and dialog layouts.
/// - [`ScrollArea::keyed`] manages a `ScrollHandle` in keyed GPUI window state and sizes to
///   intrinsic content height (typically capped via `.max_h(...)`) so cards, previews, and
///   popovers never collapse to 0px inside auto-height flex parents.
#[derive(IntoElement)]
pub struct ScrollArea {
    id: ElementId,
    handle: Option<ScrollHandle>,
    auto_height: bool,
    padding: Option<Pixels>,
    padding_x: Option<Pixels>,
    padding_y: Option<Pixels>,
    gap: Option<Pixels>,
    width: Option<Pixels>,
    height: Option<Pixels>,
    max_height: Option<Pixels>,
    debug_selector: Option<DebugSelectorFn>,
    children: Vec<AnyElement>,
}

impl ScrollArea {
    pub fn new(id: impl Into<ElementId>, handle: ScrollHandle) -> Self {
        Self {
            id: id.into(),
            handle: Some(handle),
            auto_height: false,
            padding: None,
            padding_x: None,
            padding_y: None,
            gap: None,
            width: None,
            height: None,
            max_height: None,
            debug_selector: None,
            children: Vec::new(),
        }
    }

    /// Creates an auto-height vertical scroll container that stores its `ScrollHandle` in keyed
    /// GPUI window state so stateless card/popover renderers can mount a vertical scrollbar
    /// without owning a handle or collapsing inside intrinsic-height flex containers.
    pub fn keyed(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            handle: None,
            auto_height: true,
            padding: None,
            padding_x: None,
            padding_y: None,
            gap: None,
            width: None,
            height: None,
            max_height: None,
            debug_selector: None,
            children: Vec::new(),
        }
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
        self.height = Some(height);
        self
    }

    pub fn max_h(mut self, max_height: Pixels) -> Self {
        self.max_height = Some(max_height);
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

        if self.auto_height {
            scroller = scroller.w_full().min_w_0();

            if let Some(h) = self.height {
                scroller = scroller.h(h);
            }
            if let Some(max_h) = self.max_height {
                scroller = scroller.max_h(max_h);
            }
        } else {
            scroller = scroller.size_full();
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
        if let Some(gap) = self.gap {
            scroller = scroller.gap(gap);
        }

        for child in self.children {
            scroller = scroller.child(child);
        }

        let mut wrapper = div().relative().overflow_hidden();

        if let Some(w) = self.width {
            wrapper = wrapper.w(w);
        } else {
            wrapper = wrapper.w_full();
        }

        if !self.auto_height {
            if let Some(h) = self.height {
                wrapper = wrapper.h(h);
            } else {
                wrapper = wrapper.flex_1().min_h_0();
            }

            if let Some(max_h) = self.max_height {
                wrapper = wrapper.max_h(max_h);
            }
        }

        wrapper
            .child(scroller)
            .child(Scrollbar::vertical(handle).id(scrollbar_id))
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
