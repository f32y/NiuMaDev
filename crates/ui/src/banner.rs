//! Semantic inline banner for warnings, errors, and informational notices.

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::{StyledExt, UiTone, h_stack, text_el, v_stack};
use crate::theme::ActiveTheme;

type DebugSelectorFn = Box<dyn FnOnce() -> String + 'static>;

/// Semantic inline banner for warnings, errors, and informational notices.
#[derive(IntoElement)]
pub struct Banner {
    tone: UiTone,
    icon: Option<IconName>,
    title: Option<SharedString>,
    message: SharedString,
    action: Option<AnyElement>,
    debug_selector: Option<DebugSelectorFn>,
    compact: bool,
    flat: bool,
}

impl Banner {
    pub fn new(tone: UiTone, message: impl Into<SharedString>) -> Self {
        Self::new_inner(tone, message.into())
    }

    #[inline(never)]
    fn new_inner(tone: UiTone, message: SharedString) -> Self {
        Self {
            tone,
            icon: None,
            title: None,
            message,
            action: None,
            debug_selector: None,
            compact: false,
            flat: false,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn title(self, title: impl Into<SharedString>) -> Self {
        self.title_inner(title.into())
    }

    #[inline(never)]
    fn title_inner(mut self, title: SharedString) -> Self {
        self.title = Some(title);
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());
        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Renders as a full-bleed flat strip with a bottom hairline instead of a rounded inset card.
    pub fn flat(mut self) -> Self {
        self.flat = true;
        self
    }

    pub fn debug_selector(mut self, selector: impl FnOnce() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }
}

impl RenderOnce for Banner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let (bg, tone_fg) = self.tone.soft_colors(theme);

        let fg = if self.tone == UiTone::Neutral {
            theme.fg_primary
        } else {
            tone_fg
        };

        let icon = self.icon.unwrap_or(match self.tone {
            UiTone::Neutral | UiTone::Accent => IconName::Info,
            UiTone::Ok => IconName::CircleCheck,
            UiTone::Warn => IconName::TriangleAlert,
            UiTone::Danger => IconName::CircleAlert,
        });

        let mut text_col = v_stack(2.0).flex_min_w_0();

        if let Some(title) = self.title {
            text_col = text_col.child(
                text_el(if self.compact { 12.0 } else { 13.0 }, fg, title)
                    .font_weight(FontWeight::SEMIBOLD),
            );
        }

        if !self.message.is_empty() {
            text_col = text_col.child(text_el(
                if self.compact { 11.5 } else { 12.0 },
                theme.fg_primary,
                self.message,
            ));
        }

        let (pad_x, pad_y, gap, icon_sz) = if self.compact {
            (10.0, 6.0, 8.0, 13.5)
        } else {
            (14.0, 10.0, 10.0, 15.0)
        };

        let mut banner = h_stack(gap).w_full().pad_xy(pad_x, pad_y).bg(bg);

        if let Some(selector) = self.debug_selector {
            banner = banner.debug_selector(selector);
        }

        if self.flat {
            banner = banner.border_b_1().border_color(fg.opacity(0.22));
        } else {
            banner = banner
                .rounded(px(10.0))
                .border_1()
                .border_color(fg.opacity(0.22));
        }

        banner = banner
            .child(
                div()
                    .flex_shrink_0()
                    .child(Icon::new(icon).size(px(icon_sz)).color(fg)),
            )
            .child(text_col);

        if let Some(action) = self.action {
            banner = banner.child(div().flex_shrink_0().child(action));
        }

        banner
    }
}
