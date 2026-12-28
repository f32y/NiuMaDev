//! Copy action button with built-in click propagation stop and optional copied-state indicator.

use gpui::{
    App, ClickEvent, ElementId, Hsla, IntoElement, Pixels, RenderOnce, SharedString, Window,
};

use crate::assets::IconName;
use crate::button::{Button, IconButton};
use crate::styled_ext::UiSize;
use crate::theme::ActiveTheme;
use crate::tooltip::tooltip_text;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Copy action button built on [`IconButton`] or [`Button`], always stopping mouse-down and
/// click propagation so parent collapsible rows or text selections remain undisturbed.
#[derive(IntoElement)]
pub struct CopyButton {
    id: ElementId,
    label: Option<SharedString>,
    copied_label: Option<SharedString>,
    size: UiSize,
    icon: IconName,
    icon_size: Option<Pixels>,
    icon_color: Option<Hsla>,
    tooltip: Option<SharedString>,
    copied: bool,
    debug_selector: Option<DebugSelectorFn>,
    on_click: Option<ClickHandler>,
}

impl CopyButton {
    /// Creates a compact ghost icon-only copy button.
    pub fn icon(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            label: None,
            copied_label: None,
            size: UiSize::Xxs,
            icon: IconName::Copy,
            icon_size: None,
            icon_color: None,
            tooltip: None,
            copied: false,
            debug_selector: None,
            on_click: None,
        }
    }

    /// Creates a compact ghost text + icon copy button.
    pub fn labeled(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            label: Some(label.into()),
            size: UiSize::Xs,
            ..Self::icon(id)
        }
    }

    pub fn size(mut self, size: UiSize) -> Self {
        self.size = size;
        self
    }

    pub fn icon_name(mut self, icon: IconName) -> Self {
        self.icon = icon;
        self
    }

    pub fn icon_size(mut self, size: Pixels) -> Self {
        self.icon_size = Some(size);
        self
    }

    pub fn icon_color(mut self, color: Hsla) -> Self {
        self.icon_color = Some(color);
        self
    }

    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    pub fn copied(mut self, copied: bool) -> Self {
        self.copied = copied;
        self
    }

    pub fn copied_label(mut self, label: impl Into<SharedString>) -> Self {
        self.copied_label = Some(label.into());
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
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

impl RenderOnce for CopyButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let active_icon = if self.copied {
            IconName::Check
        } else {
            self.icon
        };

        if let Some(label) = self.label {
            let text = if self.copied {
                self.copied_label.unwrap_or(label)
            } else {
                label
            };

            let mut btn = Button::new(self.id, text)
                .size(self.size)
                .ghost()
                .icon(active_icon)
                .stop_propagation();

            if let Some(selector) = self.debug_selector {
                btn = btn.debug_selector(selector);
            }
            if let Some(tip) = self.tooltip {
                btn = btn.tooltip(tooltip_text(tip));
            }
            if let Some(handler) = self.on_click {
                btn = btn.on_click(move |ev, window, cx| handler(ev, window, cx));
            }

            return btn.into_any_element();
        }

        let icon_color = if self.copied {
            theme.ok
        } else {
            self.icon_color.unwrap_or(theme.fg_muted)
        };

        let mut btn = IconButton::new(self.id, active_icon)
            .size(self.size)
            .ghost()
            .icon_color(icon_color)
            .stop_propagation();

        if let Some(size) = self.icon_size {
            btn = btn.icon_size(size);
        }
        if let Some(selector) = self.debug_selector {
            btn = btn.debug_selector(selector);
        }
        if let Some(tip) = self.tooltip {
            btn = btn.tooltip(tooltip_text(tip));
        }
        if let Some(handler) = self.on_click {
            btn = btn.on_click(move |ev, window, cx| handler(ev, window, cx));
        }

        btn.into_any_element()
    }
}
