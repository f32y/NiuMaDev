use std::time::Duration;

use gpui::{
    AnyElement, App, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels, RenderOnce,
    SharedString, Styled, TimedTransformation, Transformation, Window, div, px, svg,
};

use crate::assets::IconName;
use crate::status_indicator::STATUS_INDICATOR_MAX_FPS;
use crate::styled_ext::center_box;
use crate::theme::ActiveTheme;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Monochrome vector icon rendered from the embedded Lucide SVG set.
#[derive(IntoElement)]
pub struct Icon {
    name: IconName,
    size: Pixels,
    color: Option<Hsla>,
    group_hover_color: Option<(SharedString, Hsla)>,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size: px(16.0),
            color: None,
            group_hover_color: None,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    /// Overrides the icon tint when an ancestor `.group(group)` is hovered.
    pub fn group_hover_color(mut self, group: impl Into<SharedString>, color: Hsla) -> Self {
        self.group_hover_color = Some((group.into(), color));
        self
    }
}

impl RenderOnce for Icon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().fg_primary);

        let mut el = svg()
            .path(self.name.path())
            .size(self.size)
            .flex_shrink_0()
            .text_color(color);

        if let Some((group, hover_color)) = self.group_hover_color {
            el = el.group_hover(group, move |s| s.text_color(hover_color));
        }

        el
    }
}

/// Corner anchor position for a [`CornerBadge`] overlay on a [`BadgedIcon`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

enum CornerBadgeContent {
    Icon(IconName),
    Dot(Hsla),
}

/// Compact icon or dot overlay anchored to one corner of a [`BadgedIcon`].
pub struct CornerBadge {
    corner: IconCorner,
    content: CornerBadgeContent,
    size: Option<Pixels>,
    color: Option<Hsla>,
    group_hover_color: Option<(SharedString, Hsla)>,
    offset: Option<(Pixels, Pixels)>,
    debug_selector: Option<DebugSelectorFn>,
}

impl CornerBadge {
    pub fn icon(corner: IconCorner, name: IconName) -> Self {
        Self {
            corner,
            content: CornerBadgeContent::Icon(name),
            size: None,
            color: None,
            group_hover_color: None,
            offset: None,
            debug_selector: None,
        }
    }

    pub fn dot(corner: IconCorner, color: Hsla) -> Self {
        Self {
            corner,
            content: CornerBadgeContent::Dot(color),
            size: None,
            color: None,
            group_hover_color: None,
            offset: None,
            debug_selector: None,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = Some(size);
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }

    /// Overrides the corner icon tint when an ancestor `.group(group)` is hovered.
    pub fn group_hover_color(mut self, group: impl Into<SharedString>, color: Hsla) -> Self {
        self.group_hover_color = Some((group.into(), color));
        self
    }

    /// Overrides the outward corner inset `(horizontal, vertical)` in pixels.
    pub fn offset(mut self, horizontal: Pixels, vertical: Pixels) -> Self {
        self.offset = Some((horizontal, vertical));
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }
}

/// Fixed-size icon or avatar host with one or more [`CornerBadge`] overlays backed by an
/// optional surface-matching cutout halo so overlaid strokes stay legible.
#[derive(IntoElement)]
pub struct BadgedIcon {
    size: Pixels,
    content: AnyElement,
    inherited_color: Option<Hsla>,
    inherited_group_hover_color: Option<(SharedString, Hsla)>,
    badges: Vec<CornerBadge>,
    cutout_bg: Option<Hsla>,
    cutout_group_hover_bg: Option<(SharedString, Hsla)>,
    debug_selector: Option<DebugSelectorFn>,
}

impl BadgedIcon {
    /// Wraps a Lucide [`Icon`], propagating its size, color, and hover tint as defaults to
    /// attached icon [`CornerBadge`]s.
    pub fn new(icon: Icon) -> Self {
        let size = icon.size;
        let inherited_color = icon.color;
        let inherited_group_hover_color = icon.group_hover_color.clone();

        Self {
            size,
            content: icon.into_any_element(),
            inherited_color,
            inherited_group_hover_color,
            badges: Vec::new(),
            cutout_bg: None,
            cutout_group_hover_bg: None,
            debug_selector: None,
        }
    }

    /// Wraps an arbitrary fixed-size icon or avatar element (such as `ProviderIcon` or a bot
    /// avatar) with corner badge support.
    pub fn with_content(size: Pixels, content: impl IntoElement) -> Self {
        Self {
            size,
            content: content.into_any_element(),
            inherited_color: None,
            inherited_group_hover_color: None,
            badges: Vec::new(),
            cutout_bg: None,
            cutout_group_hover_bg: None,
            debug_selector: None,
        }
    }

    pub fn badge(mut self, badge: CornerBadge) -> Self {
        self.badges.push(badge);
        self
    }

    pub fn optional_badge(mut self, badge: Option<CornerBadge>) -> Self {
        if let Some(badge) = badge {
            self.badges.push(badge);
        }
        self
    }

    /// Sets the circular cutout halo fill behind corner badges so they separate cleanly from the
    /// underlying icon strokes.
    pub fn cutout_bg(mut self, color: Hsla) -> Self {
        self.cutout_bg = Some(color);
        self
    }

    /// Updates the corner cutout halo fill when an ancestor `.group(group)` is hovered.
    pub fn cutout_group_hover_bg(mut self, group: impl Into<SharedString>, color: Hsla) -> Self {
        self.cutout_group_hover_bg = Some((group.into(), color));
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }
}

impl RenderOnce for BadgedIcon {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        if self.badges.is_empty() && self.debug_selector.is_none() {
            return self.content;
        }

        let mut container = center_box()
            .relative()
            .size(self.size)
            .flex_shrink_0()
            .child(self.content);

        if let Some(selector) = self.debug_selector {
            container = container.debug_selector(selector);
        }

        let default_icon_size = px((f32::from(self.size) * 0.58).clamp(8.5, 12.0));

        for badge in self.badges {
            let (ox, oy) = badge.offset.unwrap_or(match badge.content {
                CornerBadgeContent::Icon(_) => (px(-2.0), px(-2.0)),
                CornerBadgeContent::Dot(_) => (px(-1.0), px(-1.0)),
            });

            let mut holder = center_box().absolute().rounded_full().p(px(1.0));

            holder = match badge.corner {
                IconCorner::TopLeft => holder.top(oy).left(ox),
                IconCorner::TopRight => holder.top(oy).right(ox),
                IconCorner::BottomLeft => holder.bottom(oy).left(ox),
                IconCorner::BottomRight => holder.bottom(oy).right(ox),
            };

            if let Some(cutout_bg) = self.cutout_bg {
                holder = holder.bg(cutout_bg);
            }

            if let Some((group, hover_bg)) = self.cutout_group_hover_bg.clone() {
                holder = holder.group_hover(group, move |s| s.bg(hover_bg));
            }

            if let Some(selector) = badge.debug_selector {
                holder = holder.debug_selector(selector);
            }

            let inner = match badge.content {
                CornerBadgeContent::Icon(name) => {
                    let mut icon = Icon::new(name).size(badge.size.unwrap_or(default_icon_size));

                    if let Some(color) = badge.color.or(self.inherited_color) {
                        icon = icon.color(color);
                    }

                    if let Some((group, hover_color)) = badge
                        .group_hover_color
                        .or_else(|| self.inherited_group_hover_color.clone())
                    {
                        icon = icon.group_hover_color(group, hover_color);
                    }

                    icon.into_any_element()
                }
                CornerBadgeContent::Dot(color) => {
                    let dot_size = badge.size.unwrap_or(px(6.0));
                    div()
                        .size(dot_size)
                        .rounded_full()
                        .bg(color)
                        .into_any_element()
                }
            };

            container = container.child(holder.child(inner));
        }

        container.into_any_element()
    }
}

/// GPU-animated spinning loader using GPUI timed scene transformations.
/// Produces zero view re-renders while spinning and pauses automatically
/// when `reduce_motion` is active.
#[derive(IntoElement)]
pub struct Spinner {
    size: Pixels,
    color: Option<Hsla>,
}

impl Spinner {
    pub fn new() -> Self {
        Self {
            size: px(14.0),
            color: None,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl Default for Spinner {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Spinner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().fg_muted);

        svg()
            .path(IconName::LoaderCircle.path())
            .size(self.size)
            .flex_shrink_0()
            .text_color(color)
            .with_timed_transformation(
                TimedTransformation::rotation(
                    Duration::from_millis(900),
                    Transformation::default(),
                )
                .with_max_fps(STATUS_INDICATOR_MAX_FPS),
            )
    }
}
