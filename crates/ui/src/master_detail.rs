use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, RenderOnce, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::divider::Divider;
use crate::icon::Icon;
use crate::scroll_area::ScrollArea;
use crate::styled_ext::{StyledExt, h_between_gap, h_stack, trunc_text, v_flex, v_stack};
use crate::theme::ActiveTheme;

type DetailMouseDownHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;

type RailClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Reusable two-column master-detail workspace layout: optional top toolbar,
/// fixed-width scrollable left navigation rail, and scrollable right detail pane.
#[derive(IntoElement)]
pub struct MasterDetailLayout {
    id: SharedString,
    debug_selector: Option<DebugSelectorFn>,
    toolbar: Option<(AnyElement, AnyElement)>,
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

    /// Renders a standard bordered left/right toolbar bar styled for full-bleed or card mode.
    pub fn toolbar_bar(mut self, left: impl IntoElement, right: impl IntoElement) -> Self {
        self.toolbar = Some((left.into_any_element(), right.into_any_element()));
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
            rail_scroll_area = rail_scroll_area.debug_selector(selector);
        }

        let rail = v_flex()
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

        let mut detail = v_flex().flex_min_w_0().h_full().child(detail_scroll_area);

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

        let mut root = v_flex().id(self.id).min_w_0().min_h_0();

        if let Some(selector) = self.debug_selector {
            root = root.debug_selector(selector);
        }

        if self.bordered_card {
            root = root
                .w_full()
                .surface(12.0, theme.border_subtle, theme.bg_panel)
                .overflow_hidden();
        } else {
            root = root.size_full();
        }

        if let Some((left, right)) = self.toolbar {
            let (gap, pad_x) = if self.bordered_card {
                (8.0, 14.0)
            } else {
                (12.0, 18.0)
            };

            let mut bar = h_between_gap(gap)
                .pad_xy(pad_x, 10.0)
                .border_b_1()
                .border_color(theme.border_subtle);

            if !self.bordered_card {
                bar = bar.bg(theme.bg_panel);
            }

            root = root.child(bar.child(left).child(right));
        }

        root = root.child(split);

        for overlay in self.overlays {
            root = root.child(overlay);
        }

        root
    }
}

/// Selectable navigation item inside a master-detail left rail.
#[derive(IntoElement)]
pub struct RailItem {
    id: ElementId,
    group: Option<SharedString>,
    debug_selector: Option<DebugSelectorFn>,
    label: SharedString,
    selected: bool,
    muted: bool,
    compact: bool,
    leading: Option<AnyElement>,
    leading_icon: Option<IconName>,
    title_badges: Vec<AnyElement>,
    subtitle: Option<AnyElement>,
    trailing: Option<AnyElement>,
    on_click: Option<RailClickHandler>,
}

impl RailItem {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            group: None,
            debug_selector: None,
            label: label.into(),
            selected: false,
            muted: false,
            compact: false,
            leading: None,
            leading_icon: None,
            title_badges: Vec::new(),
            subtitle: None,
            trailing: None,
            on_click: None,
        }
    }

    pub fn group(mut self, group: impl Into<SharedString>) -> Self {
        self.group = Some(group.into());
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn muted(mut self, muted: bool) -> Self {
        self.muted = muted;
        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn leading(mut self, leading: impl IntoElement) -> Self {
        self.leading = Some(leading.into_any_element());
        self
    }

    pub fn leading_icon(mut self, icon: IconName) -> Self {
        self.leading_icon = Some(icon);
        self
    }

    pub fn title_badge(mut self, badge: impl IntoElement) -> Self {
        self.title_badges.push(badge.into_any_element());
        self
    }

    pub fn subtitle(mut self, subtitle: impl IntoElement) -> Self {
        self.subtitle = Some(subtitle.into_any_element());
        self
    }

    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }

    pub fn optional_trailing(mut self, trailing: Option<impl IntoElement>) -> Self {
        if let Some(trailing) = trailing {
            self.trailing = Some(trailing.into_any_element());
        }
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for RailItem {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        let (pad_x, pad_y, radius, gap, weight) = if self.compact {
            (
                8.0,
                7.0,
                7.0,
                6.0,
                if self.selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                },
            )
        } else {
            (
                9.0,
                8.0,
                9.0,
                8.0,
                if self.selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                },
            )
        };

        let label_el = trunc_text(
            12.5,
            if self.muted {
                theme.fg_muted
            } else {
                theme.fg_primary
            },
            self.label,
        )
        .font_weight(weight);

        let title_el: AnyElement = if self.title_badges.is_empty() {
            label_el.into_any_element()
        } else {
            let mut row = h_stack(5.0).min_w_0().child(label_el);

            for badge in self.title_badges {
                row = row.child(badge);
            }

            row.into_any_element()
        };

        let content: AnyElement = if let Some(subtitle) = self.subtitle {
            v_stack(2.0)
                .flex_min_w_0()
                .child(title_el)
                .child(subtitle)
                .into_any_element()
        } else {
            div().flex_min_w_0().child(title_el).into_any_element()
        };

        let mut main = h_stack(gap).flex_min_w_0();

        if let Some(leading) = self.leading {
            main = main.child(div().flex_shrink_0().child(leading));
        } else if let Some(icon) = self.leading_icon {
            main = main.child(
                div()
                    .flex_shrink_0()
                    .child(Icon::new(icon).size(px(15.0)).color(if self.selected {
                        theme.fg_primary
                    } else {
                        theme.fg_muted
                    })),
            );
        }

        main = main.child(content);

        let mut row = h_between_gap(gap)
            .id(self.id)
            .w_full()
            .pad_xy(pad_x, pad_y)
            .rounded(px(radius))
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .child(main);

        if let Some(group) = self.group {
            row = row.group(group);
        }
        if let Some(selector) = self.debug_selector {
            row = row.debug_selector(selector);
        }
        if let Some(handler) = self.on_click {
            row = row.on_click(move |event, window, cx| handler(event, window, cx));
        }
        if let Some(trailing) = self.trailing {
            row = row.child(div().flex_shrink_0().child(trailing));
        }
        if self.selected {
            row = row.bg(theme.bg_control);
        }

        row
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

/// Divider-separated titled section inside a master-detail navigation rail.
#[derive(IntoElement)]
pub struct RailSection {
    label: SharedString,
    divider: bool,
    children: Vec<AnyElement>,
}

impl RailSection {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            divider: true,
            children: Vec::new(),
        }
    }

    pub fn divider(mut self, show: bool) -> Self {
        self.divider = show;
        self
    }
}

impl ParentElement for RailSection {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for RailSection {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut container = v_stack(4.0).w_full();

        if self.divider {
            container = container.child(div().my(px(6.0)).child(Divider::horizontal()));
        }

        container
            .child(RailSectionLabel::new(self.label))
            .children(self.children)
    }
}
