//! Horizontal 1px hairline divider with optional centered label or pill badge.

use gpui::{
    App, FontWeight, Hsla, IntoElement, ParentElement, Pixels, RenderOnce, SharedString, Styled,
    Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::{StyledExt, h_stack, shrink0_text};
use crate::theme::ActiveTheme;

enum DividerCenter {
    Label(SharedString),
    Pill {
        icon: Option<(IconName, Option<Hsla>)>,
        label: SharedString,
    },
}

/// 1px hairline divider, optionally showing a centered muted text label or bordered pill.
#[derive(IntoElement)]
pub struct Divider {
    center: Option<DividerCenter>,
    margin_y: Option<Pixels>,
}

impl Divider {
    pub fn horizontal() -> Self {
        Self {
            center: None,
            margin_y: None,
        }
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.center = Some(DividerCenter::Label(label.into()));
        self
    }

    pub fn pill_with_accent_icon(mut self, icon: IconName, label: impl Into<SharedString>) -> Self {
        self.center = Some(DividerCenter::Pill {
            icon: Some((icon, None)),
            label: label.into(),
        });
        self
    }

    pub fn margin_y(mut self, margin_y: Pixels) -> Self {
        self.margin_y = Some(margin_y);
        self
    }
}

impl RenderOnce for Divider {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let color = theme.border_subtle;

        let Some(center) = self.center else {
            let mut line = div().w_full().h(px(1.0)).bg(color).flex_shrink_0();

            if let Some(my) = self.margin_y {
                line = line.my(my);
            }

            return line;
        };

        let center_el = match center {
            DividerCenter::Label(label) => {
                shrink0_text(11.5, theme.fg_muted, label).line_height(px(16.0))
            }
            DividerCenter::Pill { icon, label } => {
                let mut pill = h_stack(5.0)
                    .flex_shrink_0()
                    .pad_xy(10.0, 3.0)
                    .rounded_full()
                    .border_1()
                    .border_color(color)
                    .bg(theme.bg_panel)
                    .text_size(px(11.0))
                    .line_height(px(15.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_muted);

                if let Some((icon_name, icon_color)) = icon {
                    pill = pill.child(
                        Icon::new(icon_name)
                            .size(px(11.5))
                            .color(icon_color.unwrap_or(theme.accent)),
                    );
                }

                pill.child(label)
            }
        };

        let mut row = h_stack(10.0)
            .w_full()
            .child(div().flex_1().h(px(1.0)).bg(color))
            .child(center_el)
            .child(div().flex_1().h(px(1.0)).bg(color));

        if let Some(my) = self.margin_y {
            row = row.my(my);
        }

        row
    }
}
