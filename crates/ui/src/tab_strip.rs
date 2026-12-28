//! Horizontal wheel-scrollable tab strip with dynamic edge fade masks, thin scrollbar, and pill tabs.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, EntityId, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, RenderOnce, ScrollEvent, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Window, canvas, div, point, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::scroll_area::apply_vertical_wheel_to_horizontal_scroll;
use crate::scrollbar::Scrollbar;
use crate::styled_ext::{Selectable, StyledExt, text_el};
use crate::surface::EdgeFadeMask;
use crate::theme::ActiveTheme;
use crate::tooltip::tooltip_text;

const DEFAULT_TAB_EDGE_FADE_WIDTH_PX: f32 = 20.0;
const DEFAULT_TAB_PILL_MIN_WIDTH_PX: f32 = 96.0;
const DEFAULT_TAB_PILL_MAX_WIDTH_PX: f32 = 160.0;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type MouseDownHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;

type FadeEdgesHandler = Box<dyn Fn((bool, bool), &mut App) + 'static>;

/// Scroll handle and edge-fade tracking state shared between a view and [`ScrollableTabStrip`].
pub struct TabStripState {
    scroll_handle: ScrollHandle,
    fade_edges: (bool, bool),
    fade_edges_painted: Rc<Cell<(bool, bool)>>,
}

impl TabStripState {
    pub fn new() -> Self {
        Self {
            scroll_handle: ScrollHandle::new(),
            fade_edges: (false, false),
            fade_edges_painted: Rc::new(Cell::new((false, false))),
        }
    }

    pub fn scroll_handle(&self) -> &ScrollHandle {
        &self.scroll_handle
    }

    pub fn fade_edges(&self) -> (bool, bool) {
        self.fade_edges
    }

    /// Updates cached `(show_left_fade, show_right_fade)` flags and returns `true` only when changed.
    pub fn set_fade_edges(&mut self, next_edges: (bool, bool)) -> bool {
        if self.fade_edges == next_edges {
            return false;
        }

        self.fade_edges = next_edges;
        true
    }

    pub fn reset(&mut self) {
        self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
        self.fade_edges = (false, false);
        self.fade_edges_painted.set((false, false));
    }

    pub fn scroll_to_item(&self, index: usize) {
        self.scroll_handle.scroll_to_item(index);
    }

    /// Scrolls the tab at `index` into view only when the strip overflows and the pill is clipped
    /// at either edge, avoiding redundant redraws on repeated clicks.
    pub fn scroll_item_into_view_if_clipped(&self, index: usize) -> bool {
        if f32::from(self.scroll_handle.max_offset().x) <= 0.5 {
            return false;
        }

        let viewport = self.scroll_handle.bounds();
        let offset_x = self.scroll_handle.offset().x;

        let clipped = self
            .scroll_handle
            .bounds_for_item(index)
            .is_none_or(|bounds| {
                bounds.left() + offset_x < viewport.left()
                    || bounds.right() + offset_x > viewport.right()
            });

        if clipped {
            self.scroll_handle.scroll_to_item(index);
        }

        clipped
    }
}

impl Default for TabStripState {
    fn default() -> Self {
        Self::new()
    }
}

struct TabCloseAction {
    id: SharedString,
    debug_selector: SharedString,
    tooltip: SharedString,
    on_close: ClickHandler,
}

/// Pill-shaped tab item rendered inside a [`ScrollableTabStrip`].
#[derive(IntoElement)]
pub struct TabPill {
    id: SharedString,
    debug_selector: Option<SharedString>,
    title: SharedString,
    selected: bool,
    leading: Option<AnyElement>,
    badge: Option<AnyElement>,
    min_width: Pixels,
    max_width: Pixels,
    on_select: Option<ClickHandler>,
    on_middle_click: Option<MouseDownHandler>,
    close: Option<TabCloseAction>,
}

impl TabPill {
    pub fn new(id: impl Into<SharedString>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            debug_selector: None,
            title: title.into(),
            selected: false,
            leading: None,
            badge: None,
            min_width: px(DEFAULT_TAB_PILL_MIN_WIDTH_PX),
            max_width: px(DEFAULT_TAB_PILL_MAX_WIDTH_PX),
            on_select: None,
            on_middle_click: None,
            close: None,
        }
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }

    pub fn leading(mut self, leading: impl IntoElement) -> Self {
        self.leading = Some(leading.into_any_element());
        self
    }

    pub fn badge(mut self, badge: impl IntoElement) -> Self {
        self.badge = Some(badge.into_any_element());
        self
    }

    pub fn min_width(mut self, width: Pixels) -> Self {
        self.min_width = width;
        self
    }

    pub fn max_width(mut self, width: Pixels) -> Self {
        self.max_width = width;
        self
    }

    pub fn on_select(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select = Some(Box::new(handler));
        self
    }

    pub fn on_middle_click(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_middle_click = Some(Box::new(handler));
        self
    }

    pub fn close_button(
        mut self,
        id: impl Into<SharedString>,
        tooltip: impl Into<SharedString>,
        on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        let id = id.into();

        self.close = Some(TabCloseAction {
            debug_selector: id.clone(),
            id,
            tooltip: tooltip.into(),
            on_close: Box::new(on_close),
        });

        self
    }

    pub fn close_debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        if let Some(close) = &mut self.close {
            close.debug_selector = selector.into();
        }
        self
    }
}

impl Selectable for TabPill {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
}

impl RenderOnce for TabPill {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let is_active = self.selected;

        let bg = if is_active {
            theme.bg_canvas
        } else {
            theme.bg_panel.opacity(0.0)
        };

        let hover_bg = if is_active {
            theme.bg_canvas
        } else {
            theme.bg_control
        };

        let text_color = if is_active {
            theme.fg_primary
        } else {
            theme.fg_muted
        };

        let selector = self.debug_selector.unwrap_or_else(|| self.id.clone());

        let mut pill = div()
            .id(self.id)
            .debug_selector(move || selector.to_string())
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(5.0))
            .h(px(28.0))
            .min_w(self.min_width)
            .max_w(self.max_width)
            .pl(px(10.0))
            .pr(px(if self.close.is_some() { 5.0 } else { 10.0 }))
            .rounded_full()
            .cursor_pointer()
            .bg(bg)
            .when(is_active, |el| {
                el.border_1().border_color(theme.border_subtle)
            })
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            });

        if let Some(on_middle) = self.on_middle_click {
            pill = pill.on_mouse_down(MouseButton::Middle, move |ev, window, cx| {
                cx.stop_propagation();
                on_middle(ev, window, cx);
            });
        }

        if let Some(on_select) = self.on_select {
            pill = pill.on_click(move |ev, window, cx| on_select(ev, window, cx));
        }

        if let Some(leading) = self.leading {
            pill = pill.child(leading);
        }

        pill = pill.child(
            text_el(11.5, text_color, self.title)
                .ellipsis()
                .line_height(px(16.0))
                .font_weight(if is_active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                }),
        );

        if let Some(badge) = self.badge {
            pill = pill.child(badge);
        }

        if let Some(close) = self.close {
            let close_fg = theme.fg_muted;
            let close_hover_bg = theme.bg_control;
            let close_selector = close.debug_selector;
            let on_close = close.on_close;

            pill = pill.child(
                div()
                    .id(close.id)
                    .debug_selector(move || close_selector.to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.0))
                    .rounded_full()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(close_hover_bg))
                    .tooltip(tooltip_text(close.tooltip))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |ev, window, cx| {
                        cx.stop_propagation();
                        on_close(ev, window, cx);
                    })
                    .child(Icon::new(IconName::X).size(px(11.0)).color(close_fg)),
            );
        }

        pill
    }
}

/// Horizontal wheel-scrollable tab viewport with dynamic left/right edge fade masks and a thin
/// horizontal scrollbar.
#[derive(IntoElement)]
pub struct ScrollableTabStrip {
    id: SharedString,
    debug_selector: Option<SharedString>,
    scrollbar_id: Option<SharedString>,
    scroll_handle: ScrollHandle,
    fade_edges: (bool, bool),
    fade_edges_painted: Rc<Cell<(bool, bool)>>,
    view_id: EntityId,
    fade_bg: Option<Hsla>,
    fade_width: Pixels,
    fade_selectors: Option<(SharedString, SharedString)>,
    empty_label: Option<SharedString>,
    on_fade_edges_change: Option<FadeEdgesHandler>,
    tabs: Vec<AnyElement>,
}

impl ScrollableTabStrip {
    pub fn new(id: impl Into<SharedString>, state: &TabStripState, view_id: EntityId) -> Self {
        Self {
            id: id.into(),
            debug_selector: None,
            scrollbar_id: None,
            scroll_handle: state.scroll_handle.clone(),
            fade_edges: state.fade_edges,
            fade_edges_painted: Rc::clone(&state.fade_edges_painted),
            view_id,
            fade_bg: None,
            fade_width: px(DEFAULT_TAB_EDGE_FADE_WIDTH_PX),
            fade_selectors: None,
            empty_label: None,
            on_fade_edges_change: None,
            tabs: Vec::new(),
        }
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }

    pub fn scrollbar_id(mut self, id: impl Into<SharedString>) -> Self {
        self.scrollbar_id = Some(id.into());
        self
    }

    pub fn fade_bg(mut self, color: Hsla) -> Self {
        self.fade_bg = Some(color);
        self
    }

    pub fn fade_width(mut self, width: Pixels) -> Self {
        self.fade_width = width;
        self
    }

    pub fn fade_selectors(
        mut self,
        left: impl Into<SharedString>,
        right: impl Into<SharedString>,
    ) -> Self {
        self.fade_selectors = Some((left.into(), right.into()));
        self
    }

    pub fn empty_label(mut self, label: impl Into<SharedString>) -> Self {
        self.empty_label = Some(label.into());
        self
    }

    /// Invoked via `cx.defer` only when computed `(left_fade, right_fade)` edge flags change.
    pub fn on_fade_edges_change(
        mut self,
        handler: impl Fn((bool, bool), &mut App) + 'static,
    ) -> Self {
        self.on_fade_edges_change = Some(Box::new(handler));
        self
    }
}

impl ParentElement for ScrollableTabStrip {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.tabs.extend(elements);
    }
}

impl RenderOnce for ScrollableTabStrip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let fade_bg = self.fade_bg.unwrap_or(theme.bg_frame);
        let selector = self.debug_selector.unwrap_or_else(|| self.id.clone());
        let scrollbar_id = self
            .scrollbar_id
            .unwrap_or_else(|| SharedString::from(format!("{}-scrollbar", self.id)));

        let wheel_handle = self.scroll_handle.clone();
        let view_id = self.view_id;

        let mut tabs_row = div()
            .id(self.id)
            .debug_selector(move || selector.to_string())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .size_full()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.scroll_handle)
            .on_scroll(move |event: &ScrollEvent, _window, cx| {
                apply_vertical_wheel_to_horizontal_scroll(&wheel_handle, event, false, view_id, cx);
            });

        let mut viewport = div().relative().flex_min_w_0().h_full().overflow_hidden();

        if self.tabs.is_empty() {
            if let Some(empty_label) = self.empty_label {
                tabs_row = tabs_row.child(
                    div()
                        .px(px(6.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .truncate()
                        .child(empty_label),
                );
            }

            return viewport.child(tabs_row);
        }

        tabs_row = tabs_row.children(self.tabs);

        let (show_left_fade, show_right_fade) = self.fade_edges;
        let edge_handle = self.scroll_handle.clone();
        let edge_painted = self.fade_edges_painted;
        let on_fade_change = self.on_fade_edges_change.map(Rc::new);

        let edge_sync = canvas(
            |_, _, _| {},
            move |_bounds, _, _window, cx| {
                let max_x = f32::from(edge_handle.max_offset().x);
                let scrolled_px = (-f32::from(edge_handle.offset().x)).clamp(0.0, max_x.max(0.0));
                let next_edges = (
                    max_x > 0.5 && scrolled_px > 1.0,
                    max_x > 0.5 && (max_x - scrolled_px) > 1.0,
                );

                if edge_painted.get() == next_edges {
                    return;
                }

                edge_painted.set(next_edges);

                if let Some(cb) = on_fade_change.as_ref().map(Rc::clone) {
                    cx.defer(move |cx| cb(next_edges, cx));
                }
            },
        )
        .absolute()
        .inset_0();

        let scrollbar = Scrollbar::horizontal(self.scroll_handle)
            .id(scrollbar_id)
            .thin();

        viewport = viewport.child(tabs_row).child(edge_sync);

        let (left_sel, right_sel) = match self.fade_selectors {
            Some((l, r)) => (Some(l), Some(r)),
            None => (None, None),
        };

        if show_left_fade {
            let mut left = div()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(self.fade_width)
                .child(EdgeFadeMask::left(fade_bg, self.fade_width));

            if let Some(sel) = left_sel {
                left = left.debug_selector(move || sel.to_string());
            }

            viewport = viewport.child(left);
        }

        if show_right_fade {
            let mut right = div()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .w(self.fade_width)
                .child(EdgeFadeMask::right(fade_bg, self.fade_width));

            if let Some(sel) = right_sel {
                right = right.debug_selector(move || sel.to_string());
            }

            viewport = viewport.child(right);
        }

        viewport.child(scrollbar)
    }
}
