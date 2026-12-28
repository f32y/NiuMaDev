//! Wrapping pill filter chip bar with active highlight, optional icons/counts, and click handler.

use std::rc::Rc;

use gpui::{
    App, FontWeight, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, Window, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::{h_stack, h_wrap, text_el};
use crate::theme::ActiveTheme;

/// Single option item rendered inside a [`FilterChipBar`].
pub struct FilterChipItem {
    pub id: SharedString,
    pub label: SharedString,
    pub icon: Option<IconName>,
    pub count: Option<usize>,
    pub debug_selector: Option<SharedString>,
}

impl FilterChipItem {
    pub fn new(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            count: None,
            debug_selector: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn count(mut self, count: usize) -> Self {
        self.count = Some(count);
        self
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }
}

type ChipSelectHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

/// Wrapping pill filter chip bar with active highlight, optional icons/counts, and click handler.
#[derive(IntoElement)]
pub struct FilterChipBar {
    items: Vec<FilterChipItem>,
    selected_index: usize,
    gap: f32,
    on_select: Option<ChipSelectHandler>,
}

impl FilterChipBar {
    pub fn new(items: Vec<FilterChipItem>, selected_index: usize) -> Self {
        Self {
            items,
            selected_index,
            gap: 6.0,
            on_select: None,
        }
    }

    pub fn gap(mut self, gap_px: f32) -> Self {
        self.gap = gap_px;
        self
    }

    pub fn on_select(mut self, handler: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for FilterChipBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let mut bar = h_wrap(self.gap);

        for (index, item) in self.items.into_iter().enumerate() {
            let active = index == self.selected_index;

            let (bg, border, fg, hover_bg) = if active {
                (
                    theme.accent_soft,
                    theme.accent_border,
                    theme.accent,
                    theme.accent_soft,
                )
            } else {
                (
                    theme.bg_control,
                    theme.border_subtle,
                    theme.fg_secondary,
                    theme.bg_control_hover,
                )
            };

            let mut chip = h_stack(5.0)
                .id(item.id)
                .h(px(26.0))
                .px(px(10.0))
                .rounded_full()
                .border_1()
                .border_color(border)
                .bg(bg)
                .text_size(px(12.0))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg));

            if let Some(selector) = item.debug_selector {
                chip = chip.debug_selector(move || selector.to_string());
            }
            if let Some(icon) = item.icon {
                chip = chip.child(Icon::new(icon).size(px(12.0)).color(fg));
            }

            chip = chip.child(item.label);

            if let Some(count) = item.count {
                chip = chip.child(text_el(
                    11.0,
                    if active { theme.accent } else { theme.fg_muted },
                    count.to_string(),
                ));
            }

            if let Some(handler) = self.on_select.as_ref().map(Rc::clone) {
                chip = chip.on_click(move |_event, window, cx| {
                    handler(&index, window, cx);
                });
            }

            bar = bar.child(chip);
        }

        bar
    }
}
