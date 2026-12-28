use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::{
    DISABLED_OPACITY, Disableable, Selectable, StyledExt, center_box, text_el, v_stack,
};
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Selectable single- or multi-choice card with radio/checkbox indicator, title or custom body,
/// optional description, optional shortcut badge, and optional nested footer.
#[derive(IntoElement)]
pub struct ChoiceCard {
    id: ElementId,
    title: SharedString,
    description: Option<SharedString>,
    body: Option<AnyElement>,
    selected: bool,
    multi_select: bool,
    compact: bool,
    disabled: bool,
    disabled_opacity: f32,
    shortcut: Option<SharedString>,
    shortcut_debug_selector: Option<DebugSelectorFn>,
    footer: Option<AnyElement>,
    debug_selector: Option<DebugSelectorFn>,
    on_click: Option<ClickHandler>,
}

impl ChoiceCard {
    pub fn new(id: impl Into<ElementId>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            description: None,
            body: None,
            selected: false,
            multi_select: false,
            compact: false,
            disabled: false,
            disabled_opacity: DISABLED_OPACITY,
            shortcut: None,
            shortcut_debug_selector: None,
            footer: None,
            debug_selector: None,
            on_click: None,
        }
    }

    /// Creates a choice card displaying a custom body element instead of plain title/description.
    pub fn with_body(id: impl Into<ElementId>, body: impl IntoElement) -> Self {
        Self {
            body: Some(body.into_any_element()),
            ..Self::new(id, SharedString::new_static(""))
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Uses a rounded-square checkbox indicator instead of a circular radio indicator.
    pub fn multi_select(mut self, multi: bool) -> Self {
        self.multi_select = multi;
        self
    }

    /// Uses compact row padding (`10x8`, radius `8px`) suited for interactive question cards.
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn disabled_opacity(mut self, opacity: f32) -> Self {
        self.disabled_opacity = opacity;
        self
    }

    pub fn shortcut(mut self, keycap: impl Into<SharedString>) -> Self {
        self.shortcut = Some(keycap.into());
        self
    }

    pub fn shortcut_debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.shortcut_debug_selector = Some(Box::new(selector));
        self
    }

    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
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

impl Selectable for ChoiceCard {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
}

impl Disableable for ChoiceCard {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

impl RenderOnce for ChoiceCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let (border, bg, hover_bg, hover_border, pad_x, pad_y, radius) = if self.compact {
            (
                if self.selected {
                    theme.accent
                } else {
                    theme.border_subtle
                },
                if self.selected {
                    theme.accent_soft.opacity(0.6)
                } else {
                    theme.bg_control.opacity(0.4)
                },
                theme.bg_control,
                Some(theme.accent.opacity(0.6)),
                10.0,
                8.0,
                8.0,
            )
        } else {
            (
                if self.selected {
                    theme.accent_border
                } else {
                    theme.border_subtle
                },
                if self.selected {
                    theme.accent_soft
                } else {
                    theme.bg_control
                },
                theme.bg_control_hover,
                None,
                12.0,
                10.0,
                10.0,
            )
        };

        let indicator: AnyElement = if self.multi_select || self.compact {
            let mut ind = center_box().size(px(16.0)).border_1();

            ind = if self.multi_select {
                ind.rounded(px(4.0))
            } else {
                ind.rounded_full()
            };

            if self.selected {
                ind = ind.border_color(theme.accent).bg(theme.accent);

                ind = if self.multi_select {
                    ind.child(
                        Icon::new(IconName::Check)
                            .size(px(11.0))
                            .color(theme.accent_fg),
                    )
                } else {
                    ind.child(div().size(px(6.0)).rounded_full().bg(theme.accent_fg))
                };
            } else {
                ind = ind
                    .border_color(theme.fg_muted.opacity(0.55))
                    .bg(theme.bg_panel);
            }

            div()
                .pt(px(2.0))
                .flex_shrink_0()
                .child(ind)
                .into_any_element()
        } else {
            let mut ind = center_box()
                .flex_shrink_0()
                .mt(px(1.5))
                .size(px(15.0))
                .rounded_full()
                .border_1()
                .border_color(if self.selected {
                    theme.accent
                } else {
                    theme.border_strong
                });

            if self.selected {
                ind = ind.child(div().size(px(7.0)).rounded_full().bg(theme.accent));
            }

            ind.into_any_element()
        };

        let content: AnyElement = if let Some(body) = self.body {
            body
        } else {
            let mut text_col = v_stack(2.0)
                .flex_min_w_0()
                .child(text_el(13.0, theme.fg_primary, self.title).font_weight(FontWeight::MEDIUM));

            if let Some(description) = self.description {
                text_col = text_col
                    .child(text_el(12.0, theme.fg_muted, description).line_height(px(17.0)));
            }

            text_col.into_any_element()
        };

        let mut header = div()
            .flex()
            .items_start()
            .gap(px(10.0))
            .w_full()
            .min_w_0()
            .child(indicator)
            .child(content);

        if let Some(shortcut) = self.shortcut {
            let mut kbd = center_box()
                .flex_shrink_0()
                .min_w(px(20.0))
                .h(px(20.0))
                .px(px(4.0))
                .surface(5.0, theme.border_subtle, theme.bg_panel)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.5))
                .text_color(theme.fg_muted)
                .child(shortcut);

            if let Some(sel) = self.shortcut_debug_selector {
                kbd = kbd.debug_selector(sel);
            }

            header = header.child(kbd);
        }

        let mut card = v_stack(8.0)
            .id(self.id)
            .w_full()
            .min_w_0()
            .pad_xy(pad_x, pad_y)
            .surface(radius, border, bg)
            .child(header);

        if let Some(selector) = self.debug_selector {
            card = card.debug_selector(selector);
        }
        if let Some(footer) = self.footer {
            card = card.child(footer);
        }

        if self.disabled {
            card = card.opacity(self.disabled_opacity);
        } else {
            let selected = self.selected;

            card = card.cursor_pointer().hover(move |s| {
                if selected {
                    s
                } else {
                    let s = s.bg(hover_bg);

                    match hover_border {
                        Some(color) => s.border_color(color),
                        None => s,
                    }
                }
            });

            if let Some(handler) = self.on_click {
                card = card.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        card
    }
}
