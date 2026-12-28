//! Floating horizontal quick-action toolbar shared by transcript selections and terminal blocks.

use gpui::{
    App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::overlay_host::{
    OVERLAY_PRIORITY_POPOVER, OverlayPlacement, anchored_overlay, popover_surface,
};
use crate::styled_ext::{StyledExt, h_stack};
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Single entry inside a [`FloatingActionBar`].
pub enum FloatingActionItem {
    Button {
        id: ElementId,
        debug_selector: Option<SharedString>,
        icon: IconName,
        icon_color: Option<Hsla>,
        accent_icon: bool,
        label: SharedString,
        on_click: Option<ClickHandler>,
    },
    Separator,
}

impl FloatingActionItem {
    pub fn button(
        id: impl Into<ElementId>,
        icon: IconName,
        label: impl Into<SharedString>,
    ) -> Self {
        Self::Button {
            id: id.into(),
            debug_selector: None,
            icon,
            icon_color: None,
            accent_icon: false,
            label: label.into(),
            on_click: None,
        }
    }

    pub fn separator() -> Self {
        Self::Separator
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        if let Self::Button { debug_selector, .. } = &mut self {
            *debug_selector = Some(selector.into());
        }
        self
    }

    pub fn icon_color(mut self, color: Hsla) -> Self {
        if let Self::Button { icon_color, .. } = &mut self {
            *icon_color = Some(color);
        }
        self
    }

    pub fn accent_icon(mut self) -> Self {
        if let Self::Button { accent_icon, .. } = &mut self {
            *accent_icon = true;
        }
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        if let Self::Button { on_click, .. } = &mut self {
            *on_click = Some(Box::new(handler));
        }
        self
    }
}

/// Occluded floating horizontal action strip with click-through protection and optional
/// [`anchored_overlay`] transition hosting.
#[derive(IntoElement)]
pub struct FloatingActionBar {
    id: ElementId,
    debug_selector: Option<SharedString>,
    placement: Option<OverlayPlacement>,
    motion_id: Option<ElementId>,
    priority: usize,
    compact: bool,
    items: Vec<FloatingActionItem>,
}

impl FloatingActionBar {
    /// Creates a floating bar mounted in an [`anchored_overlay`] with smooth enter transitions.
    pub fn anchored(id: impl Into<ElementId>, placement: OverlayPlacement) -> Self {
        Self {
            id: id.into(),
            debug_selector: None,
            placement: Some(placement),
            motion_id: None,
            priority: OVERLAY_PRIORITY_POPOVER,
            compact: false,
            items: Vec::new(),
        }
    }

    /// Creates an occluded floating pill positioned directly by its caller.
    pub fn inline(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            debug_selector: None,
            placement: None,
            motion_id: None,
            priority: OVERLAY_PRIORITY_POPOVER,
            compact: false,
            items: Vec::new(),
        }
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }

    pub fn motion_id(mut self, id: impl Into<ElementId>) -> Self {
        self.motion_id = Some(id.into());
        self
    }

    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;
        self
    }

    /// Uses compact 11px pills and 8px corner radius suited for dense terminal overlays.
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn item(mut self, item: FloatingActionItem) -> Self {
        self.items.push(item);
        self
    }

    pub fn items(mut self, items: impl IntoIterator<Item = FloatingActionItem>) -> Self {
        self.items.extend(items);
        self
    }
}

impl RenderOnce for FloatingActionBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control;
        let hover_fg = theme.fg_primary;

        let mut bar = if self.compact {
            popover_surface(theme)
                .id(self.id.clone())
                .flex()
                .items_center()
                .gap(px(2.0))
                .pad_xy(4.0, 3.0)
                .rounded(px(8.0))
        } else {
            div()
                .id(self.id.clone())
                .flex()
                .items_center()
                .gap(px(2.0))
                .p(px(4.0))
                .surface(11.0, theme.border_subtle, theme.elevated_surface())
                .shadow(theme.shadow_card.clone())
        }
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if let Some(selector) = self.debug_selector {
            bar = bar.debug_selector(move || selector.to_string());
        }

        for item in self.items {
            bar = match item {
                FloatingActionItem::Separator => bar.child(
                    div()
                        .w(px(1.0))
                        .h(px(if self.compact { 14.0 } else { 16.0 }))
                        .mx(px(2.0))
                        .bg(theme.border_subtle),
                ),
                FloatingActionItem::Button {
                    id,
                    debug_selector,
                    icon,
                    icon_color,
                    accent_icon,
                    label,
                    on_click,
                } => {
                    let fg_icon = icon_color.unwrap_or(if accent_icon {
                        theme.accent
                    } else {
                        theme.fg_muted
                    });

                    let mut btn = if self.compact {
                        h_stack(4.0)
                            .id(id)
                            .pad_xy(6.0, 3.0)
                            .rounded(px(6.0))
                            .text_size(px(11.0))
                            .text_color(theme.fg_primary)
                            .child(Icon::new(icon).size(px(12.0)).color(fg_icon))
                            .child(label)
                    } else {
                        h_stack(5.0)
                            .id(id)
                            .h(px(28.0))
                            .px(px(8.0))
                            .rounded(px(7.0))
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_secondary)
                            .child(Icon::new(icon).size(px(13.0)).color(fg_icon))
                            .child(label)
                    }
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

                    if let Some(sel) = debug_selector {
                        btn = btn.debug_selector(move || sel.to_string());
                    }

                    if let Some(handler) = on_click {
                        btn = btn.on_click(move |ev, window, cx| {
                            cx.stop_propagation();
                            handler(ev, window, cx);
                        });
                    }

                    bar.child(btn)
                }
            };
        }

        if let Some(placement) = self.placement {
            let motion_id = self.motion_id.unwrap_or(self.id);

            anchored_overlay(motion_id, placement, true, self.priority, px(8.0), bar)
                .into_any_element()
        } else {
            bar.into_any_element()
        }
    }
}
