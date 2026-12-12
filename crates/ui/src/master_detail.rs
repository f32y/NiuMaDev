use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, Pixels, RenderOnce, ScrollHandle, SharedString, Styled, Window,
    div, px,
};

use crate::scroll_area::ScrollArea;
use crate::theme::ActiveTheme;

type DetailMouseDownHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;
type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Reusable two-column master-detail workspace layout: optional top toolbar,
/// fixed-width scrollable left navigation rail, and scrollable right detail pane.
#[derive(IntoElement)]
pub struct MasterDetailLayout {
    id: SharedString,
    debug_selector: Option<DebugSelectorFn>,
    toolbar: Option<AnyElement>,
    rail_width: Pixels,
    rail_bg: Option<Hsla>,
    rail_scroll_id: SharedString,
    rail_scroll: ScrollHandle,
    rail_debug_selector: Option<DebugSelectorFn>,
    rail_content: AnyElement,
    detail_scroll_id: SharedString,
    detail_scroll: ScrollHandle,
    detail_px: Option<Pixels>,
    detail_py: Option<Pixels>,
    detail_bg: Option<Hsla>,
    detail_content: AnyElement,
    on_detail_mouse_down: Option<DetailMouseDownHandler>,
    bordered_card: bool,
    fixed_body_height: Option<Pixels>,
    overlays: Vec<AnyElement>,
}

impl MasterDetailLayout {
    pub fn new(
        id: impl Into<SharedString>,
        rail_scroll: ScrollHandle,
        rail_content: impl IntoElement,
        detail_scroll: ScrollHandle,
        detail_content: impl IntoElement,
    ) -> Self {
        let id = id.into();

        Self {
            rail_scroll_id: SharedString::from(format!("{id}-rail-scroll")),
            detail_scroll_id: SharedString::from(format!("{id}-detail-scroll")),
            id,
            debug_selector: None,
            toolbar: None,
            rail_width: px(224.0),
            rail_bg: None,
            rail_scroll,
            rail_debug_selector: None,
            rail_content: rail_content.into_any_element(),
            detail_scroll,
            detail_px: None,
            detail_py: None,
            detail_bg: None,
            detail_content: detail_content.into_any_element(),
            on_detail_mouse_down: None,
            bordered_card: false,
            fixed_body_height: None,
            overlays: Vec::new(),
        }
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));

        self
    }

    pub fn toolbar(mut self, toolbar: impl IntoElement) -> Self {
        self.toolbar = Some(toolbar.into_any_element());

        self
    }

    pub fn rail_width(mut self, width: Pixels) -> Self {
        self.rail_width = width;

        self
    }

    pub fn rail_bg(mut self, bg: Hsla) -> Self {
        self.rail_bg = Some(bg);

        self
    }

    pub fn rail_scroll_id(mut self, id: impl Into<SharedString>) -> Self {
        self.rail_scroll_id = id.into();

        self
    }

    pub fn rail_debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.rail_debug_selector = Some(Box::new(selector));

        self
    }

    pub fn detail_scroll_id(mut self, id: impl Into<SharedString>) -> Self {
        self.detail_scroll_id = id.into();

        self
    }

    pub fn detail_padding(mut self, pad_x: Pixels, pad_y: Pixels) -> Self {
        self.detail_px = Some(pad_x);
        self.detail_py = Some(pad_y);

        self
    }

    pub fn detail_bg(mut self, bg: Hsla) -> Self {
        self.detail_bg = Some(bg);

        self
    }

    pub fn on_detail_mouse_down(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_detail_mouse_down = Some(Box::new(handler));

        self
    }

    /// Wraps the layout in a rounded bordered card (used when embedded inside a scrollable settings section).
    pub fn bordered_card(mut self, body_height: Pixels) -> Self {
        self.bordered_card = true;
        self.fixed_body_height = Some(body_height);

        self
    }

    pub fn overlay(mut self, overlay: impl IntoElement) -> Self {
        self.overlays.push(overlay.into_any_element());

        self
    }
}

impl RenderOnce for MasterDetailLayout {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut rail_scroll_area =
            ScrollArea::new(self.rail_scroll_id, self.rail_scroll).child(self.rail_content);

        if let Some(selector) = self.rail_debug_selector {
            rail_scroll_area = rail_scroll_area.debug_selector(move || selector());
        }

        let rail = div()
            .flex()
            .flex_col()
            .w(self.rail_width)
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border_subtle)
            .bg(self.rail_bg.unwrap_or(theme.bg_canvas))
            .child(rail_scroll_area);

        let mut detail_scroll_area =
            ScrollArea::new(self.detail_scroll_id, self.detail_scroll).child(self.detail_content);

        if let Some(px_val) = self.detail_px {
            detail_scroll_area = detail_scroll_area.px(px_val);
        }

        if let Some(py_val) = self.detail_py {
            detail_scroll_area = detail_scroll_area.py(py_val);
        }

        let mut detail = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(detail_scroll_area);

        if let Some(bg) = self.detail_bg {
            detail = detail.bg(bg);
        }

        if let Some(handler) = self.on_detail_mouse_down {
            detail = detail.on_mouse_down(MouseButton::Left, move |event, window, cx| {
                handler(event, window, cx);
            });
        }

        let mut split = div()
            .flex()
            .w_full()
            .min_w_0()
            .min_h_0()
            .child(rail)
            .child(detail);

        if let Some(height) = self.fixed_body_height {
            split = split.h(height);
        } else {
            split = split.flex_1();
        }

        let mut root = div().id(self.id).flex().flex_col().min_w_0().min_h_0();

        if let Some(selector) = self.debug_selector {
            root = root.debug_selector(move || selector());
        }

        if self.bordered_card {
            root = root
                .w_full()
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .overflow_hidden();
        } else {
            root = root.size_full();
        }

        if let Some(toolbar) = self.toolbar {
            root = root.child(toolbar);
        }

        root = root.child(split);

        for overlay in self.overlays {
            root = root.child(overlay);
        }

        root
    }
}

/// Compact uppercase-style section heading inside a master-detail navigation rail.
#[derive(IntoElement)]
pub struct RailSectionLabel {
    label: SharedString,
}

impl RailSectionLabel {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
        }
    }
}

impl RenderOnce for RailSectionLabel {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .px(px(8.0))
            .pb(px(4.0))
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(cx.theme().fg_muted)
            .child(self.label)
    }
}
