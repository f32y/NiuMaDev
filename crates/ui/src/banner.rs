//! Semantic inline banner for warnings, errors, and informational notices.

use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels,
    RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::{StyledExt, UiTone, h_stack, text_el, v_stack};
use crate::theme::ActiveTheme;

type DebugSelectorFn = Box<dyn FnOnce() -> String + 'static>;

enum BannerShape {
    Card,
    Flat,
    DockedTop(Pixels),
}

/// Semantic inline banner for warnings, errors, and informational notices.
#[derive(IntoElement)]
pub struct Banner {
    tone: UiTone,
    icon: Option<IconName>,
    icon_color: Option<Hsla>,
    icon_size: Option<Pixels>,
    title: Option<SharedString>,
    message: SharedString,
    body_element: Option<AnyElement>,
    actions: Vec<AnyElement>,
    action_gap: f32,
    surface_bg: Option<Hsla>,
    border_color: Option<Hsla>,
    padding: Option<(f32, f32)>,
    gap: Option<f32>,
    align_top: bool,
    debug_selector: Option<DebugSelectorFn>,
    compact: bool,
    shape: BannerShape,
}

impl Banner {
    pub fn new(tone: UiTone, message: impl Into<SharedString>) -> Self {
        Self::new_inner(tone, message.into())
    }

    /// Creates a banner displaying a custom rich body element next to its semantic icon.
    pub fn with_body(tone: UiTone, body: impl IntoElement) -> Self {
        Self::new_inner(tone, SharedString::new_static("")).body_element(body)
    }

    #[inline(never)]
    fn new_inner(tone: UiTone, message: SharedString) -> Self {
        Self {
            tone,
            icon: None,
            icon_color: None,
            icon_size: None,
            title: None,
            message,
            body_element: None,
            actions: Vec::new(),
            action_gap: 6.0,
            surface_bg: None,
            border_color: None,
            padding: None,
            gap: None,
            align_top: false,
            debug_selector: None,
            compact: false,
            shape: BannerShape::Card,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn icon_color(mut self, color: Hsla) -> Self {
        self.icon_color = Some(color);
        self
    }

    pub fn icon_size(mut self, size: Pixels) -> Self {
        self.icon_size = Some(size);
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

    pub fn body_element(mut self, body: impl IntoElement) -> Self {
        self.body_element = Some(body.into_any_element());
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }

    pub fn actions(mut self, actions: impl IntoIterator<Item = AnyElement>) -> Self {
        self.actions.extend(actions);
        self
    }

    pub fn action_gap(mut self, gap_px: f32) -> Self {
        self.action_gap = gap_px;
        self
    }

    pub fn surface_bg(mut self, bg: Hsla) -> Self {
        self.surface_bg = Some(bg);
        self
    }

    pub fn border_color(mut self, color: Hsla) -> Self {
        self.border_color = Some(color);
        self
    }

    pub fn padding(mut self, pad_x: f32, pad_y: f32) -> Self {
        self.padding = Some((pad_x, pad_y));
        self
    }

    pub fn gap(mut self, gap_px: f32) -> Self {
        self.gap = Some(gap_px);
        self
    }

    /// Top-aligns the leading icon with multi-line body content instead of vertically centering it.
    pub fn align_top(mut self) -> Self {
        self.align_top = true;
        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Renders as a full-bleed flat strip with a bottom hairline instead of a rounded inset card.
    pub fn flat(mut self) -> Self {
        self.shape = BannerShape::Flat;
        self
    }

    /// Renders as a top-docked strip with rounded upper corners and a bottom hairline separator.
    pub fn rounded_top(mut self, radius: Pixels) -> Self {
        self.shape = BannerShape::DockedTop(radius);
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
        let (default_bg, tone_fg) = self.tone.soft_colors(theme);
        let bg = self.surface_bg.unwrap_or(default_bg);

        let fg = if self.tone == UiTone::Neutral {
            theme.fg_primary
        } else {
            tone_fg
        };

        let icon_color = self.icon_color.unwrap_or(fg);

        let icon = self.icon.unwrap_or(match self.tone {
            UiTone::Neutral | UiTone::Accent => IconName::Info,
            UiTone::Ok => IconName::CircleCheck,
            UiTone::Warn => IconName::TriangleAlert,
            UiTone::Danger => IconName::CircleAlert,
        });

        let body: AnyElement = if let Some(custom_body) = self.body_element {
            div().flex_min_w_0().child(custom_body).into_any_element()
        } else {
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

            text_col.into_any_element()
        };

        let (default_pad_x, default_pad_y, default_gap, default_icon_sz) = if self.compact {
            (10.0, 6.0, 8.0, 13.5)
        } else {
            (14.0, 10.0, 10.0, 15.0)
        };

        let (pad_x, pad_y) = self.padding.unwrap_or((default_pad_x, default_pad_y));
        let gap = self.gap.unwrap_or(default_gap);
        let icon_sz = self.icon_size.unwrap_or(px(default_icon_sz));
        let border_color = self.border_color.unwrap_or_else(|| fg.opacity(0.22));

        let mut banner = if self.align_top {
            div().flex().items_start().gap(px(gap))
        } else {
            h_stack(gap)
        }
        .w_full()
        .pad_xy(pad_x, pad_y)
        .bg(bg);

        if let Some(selector) = self.debug_selector {
            banner = banner.debug_selector(selector);
        }

        banner = match self.shape {
            BannerShape::Flat => banner.border_b_1().border_color(border_color),
            BannerShape::DockedTop(radius) => banner
                .rounded_t(radius)
                .border_b_1()
                .border_color(border_color),
            BannerShape::Card => banner
                .rounded(px(10.0))
                .border_1()
                .border_color(border_color),
        };

        let mut icon_wrap = div()
            .flex_shrink_0()
            .child(Icon::new(icon).size(icon_sz).color(icon_color));

        if self.align_top {
            icon_wrap = icon_wrap.mt(px(1.5));
        }

        banner = banner.child(icon_wrap).child(body);

        if self.actions.len() == 1 {
            if let Some(action) = self.actions.into_iter().next() {
                banner = banner.child(div().flex_shrink_0().child(action));
            }
        } else if !self.actions.is_empty() {
            banner = banner.child(
                h_stack(self.action_gap)
                    .flex_shrink_0()
                    .children(self.actions),
            );
        }

        banner
    }
}
