//! Surface primitives: inset canvas frame, non-interactive GPU specular/hairline rims,
//! and scroll-edge alpha fade masks.

use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, Edges, Hsla, IntoElement, ParentElement, Pixels,
    RenderOnce, Styled, Window, canvas, div, fill, point, px, quad, size,
};

use crate::styled_ext::{StyledExt, v_flex};
use crate::theme::ActiveTheme;

/// Rounded inset main canvas panel seated inside the unified outer chrome frame.
#[derive(IntoElement)]
pub struct InsetCanvas {
    children: Vec<AnyElement>,
}

impl InsetCanvas {
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    pub fn child(self, child: impl IntoElement) -> Self {
        self.push_child(child.into_any_element())
    }

    #[inline(never)]
    fn push_child(mut self, child: AnyElement) -> Self {
        self.children.push(child);
        self
    }
}

impl Default for InsetCanvas {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for InsetCanvas {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut canvas = v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .surface(12.0, theme.border_subtle, theme.bg_canvas)
            .overflow_hidden();

        for child in self.children {
            canvas = canvas.child(child);
        }

        canvas
    }
}

/// Non-interactive GPU overlay reproducing inset specular highlights, button bevels,
/// and 0.5px hairline rims inside any `.relative()` container.
#[derive(IntoElement)]
pub struct SurfaceRim {
    radius: Pixels,
    top_specular: Option<Hsla>,
    bottom_bevel: Option<Hsla>,
    hairline: Option<Hsla>,
}

impl SurfaceRim {
    pub fn new(radius: Pixels) -> Self {
        Self {
            radius,
            top_specular: None,
            bottom_bevel: None,
            hairline: None,
        }
    }

    pub fn specular_top(radius: Pixels, color: Hsla) -> Self {
        Self::new(radius).top_specular(color)
    }

    pub fn button_bevel(radius: Pixels, top_color: Hsla, bottom_color: Hsla) -> Self {
        Self::new(radius)
            .top_specular(top_color)
            .bottom_bevel(bottom_color)
    }

    pub fn inset_hairline(radius: Pixels, color: Hsla) -> Self {
        Self::new(radius).hairline(color)
    }

    pub fn top_specular(mut self, color: Hsla) -> Self {
        self.top_specular = Some(color);
        self
    }

    pub fn bottom_bevel(mut self, color: Hsla) -> Self {
        self.bottom_bevel = Some(color);
        self
    }

    pub fn hairline(mut self, color: Hsla) -> Self {
        self.hairline = Some(color);
        self
    }
}

impl RenderOnce for SurfaceRim {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let radius = self.radius;
        let top_specular = self.top_specular;
        let bottom_bevel = self.bottom_bevel;
        let hairline = self.hairline;

        canvas(
            |_bounds, _window, _cx| {},
            move |bounds, _state, window, _cx| {
                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);

                if width <= 2.0 || height <= 2.0 {
                    return;
                }

                let clamped_radius = f32::from(radius).min(width * 0.5).min(height * 0.5);

                if let Some(color) = hairline {
                    window.paint_quad(quad(
                        bounds,
                        Corners::all(px(clamped_radius)),
                        Hsla::transparent_black(),
                        Edges::all(px(0.5)),
                        color,
                        BorderStyle::default(),
                    ));
                }

                // Inset horizontal highlight spans clear of rounded corners so they never bleed.
                let horizontal_inset = (clamped_radius * 0.55).min(width * 0.35);
                let span_width = (width - horizontal_inset * 2.0).max(0.0);

                if span_width > 1.0 {
                    if let Some(color) = top_specular {
                        let line_bounds = Bounds::new(
                            point(bounds.left() + px(horizontal_inset), bounds.top() + px(0.5)),
                            size(px(span_width), px(1.0)),
                        );
                        window.paint_quad(
                            fill(line_bounds, color).corner_radii(Corners::all(px(0.5))),
                        );
                    }

                    if let Some(color) = bottom_bevel {
                        let line_bounds = Bounds::new(
                            point(
                                bounds.left() + px(horizontal_inset),
                                bounds.bottom() - px(1.5),
                            ),
                            size(px(span_width), px(1.25)),
                        );

                        window.paint_quad(
                            fill(line_bounds, color).corner_radii(Corners::all(px(0.5))),
                        );
                    }
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

/// Direction from which an `EdgeFadeMask` fades from opaque surface color to transparent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EdgeFadeDirection {
    Top,
    Bottom,
    Left,
    Right,
}

/// Non-interactive smooth alpha scrim reproducing CSS `mask-image` / scroll-edge fade masks.
#[derive(IntoElement)]
pub struct EdgeFadeMask {
    direction: EdgeFadeDirection,
    color: Hsla,
    extent: Pixels,
}

impl EdgeFadeMask {
    pub fn top(color: Hsla, height: Pixels) -> Self {
        Self {
            direction: EdgeFadeDirection::Top,
            color,
            extent: height,
        }
    }

    pub fn bottom(color: Hsla, height: Pixels) -> Self {
        Self {
            direction: EdgeFadeDirection::Bottom,
            color,
            extent: height,
        }
    }

    pub fn left(color: Hsla, width: Pixels) -> Self {
        Self {
            direction: EdgeFadeDirection::Left,
            color,
            extent: width,
        }
    }

    pub fn right(color: Hsla, width: Pixels) -> Self {
        Self {
            direction: EdgeFadeDirection::Right,
            color,
            extent: width,
        }
    }
}

impl RenderOnce for EdgeFadeMask {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let angle = match self.direction {
            EdgeFadeDirection::Top => 180.0,
            EdgeFadeDirection::Bottom => 0.0,
            EdgeFadeDirection::Left => 90.0,
            EdgeFadeDirection::Right => 270.0,
        };

        let gradient = gpui::linear_gradient(
            angle,
            gpui::linear_color_stop(self.color, 0.0),
            gpui::linear_color_stop(self.color.opacity(0.0), 1.0),
        );
        let el = div().bg(gradient);

        match self.direction {
            EdgeFadeDirection::Top => el.absolute().top_0().left_0().right_0().h(self.extent),
            EdgeFadeDirection::Bottom => el.absolute().bottom_0().left_0().right_0().h(self.extent),
            EdgeFadeDirection::Left => el.absolute().top_0().bottom_0().left_0().w(self.extent),
            EdgeFadeDirection::Right => el.absolute().top_0().bottom_0().right_0().w(self.extent),
        }
    }
}
