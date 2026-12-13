use std::panic::Location;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gpui::{
    App, Bounds, DecorationRun, Element, ElementId, Font, FontFeatures, FontWeight,
    GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement, LayoutId,
    LineLayout, ParentElement, Pixels, RenderOnce, SharedString, Style, TextAlign, TextRun,
    TimedColorSweep, Window, div, px, size,
};

use crate::theme::ActiveTheme;

const SHIMMER_DURATION_MS: u64 = 1800;
const SHIMMER_MAX_FPS: f32 = 20.0;
const SHIMMER_BAND_HALF_WIDTH: f32 = 0.24;
const SHIMMER_PEAK_BLEND: f32 = 0.85;

static TABULAR_FEATURES: LazyLock<FontFeatures> =
    LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".to_string(), 1)])));

/// Muted status label with a low-power sweeping highlight band for active streaming states.
/// Shapes the full label in one `TextRun` and sweeps glyph colors directly inside the GPUI
/// scene via [`TimedColorSweep`], so kerning never shifts and host views perform zero Rust
/// re-renders while the shimmer animates.
/// Renders static muted text with zero scene animation when `active` is false or
/// `App::reduce_motion` is enabled.
#[derive(IntoElement)]
pub struct ShimmerText {
    id: ElementId,
    text: SharedString,
    active: bool,
    font_size: Pixels,
    font_weight: FontWeight,
    base_color: Option<Hsla>,
    highlight_color: Option<Hsla>,
}

impl ShimmerText {
    pub fn new(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            active: true,
            font_size: px(13.0),
            font_weight: FontWeight::NORMAL,
            base_color: None,
            highlight_color: None,
        }
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;

        self
    }

    pub fn font_size(mut self, font_size: Pixels) -> Self {
        self.font_size = font_size;

        self
    }

    pub fn font_weight(mut self, weight: FontWeight) -> Self {
        self.font_weight = weight;

        self
    }

    pub fn colors(mut self, base: Hsla, highlight: Hsla) -> Self {
        self.base_color = Some(base);
        self.highlight_color = Some(highlight);

        self
    }
}

impl RenderOnce for ShimmerText {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let base_color = self.base_color.unwrap_or(theme.fg_muted);
        let highlight_color = self.highlight_color.unwrap_or(theme.fg_primary);
        let text = self.text;
        let font_size = self.font_size;
        let font_weight = self.font_weight;

        let animate = self.active && !text.is_empty() && !cx.reduce_motion();

        div()
            .debug_selector(|| "shimmer-text".to_string())
            .child(ShimmerLineElement {
                id: (self.id, "line").into(),
                text,
                font_size,
                font_weight,
                base_color,
                highlight_color,
                animate,
            })
            .into_any_element()
    }
}

struct ShimmerLineCache {
    text: SharedString,
    font_size: Pixels,
    rem_size: Pixels,
    font: Font,
    layout: Arc<LineLayout>,
    line_height: Pixels,
}

struct ShimmerLineElement {
    id: ElementId,
    text: SharedString,
    font_size: Pixels,
    font_weight: FontWeight,
    base_color: Hsla,
    highlight_color: Hsla,
    animate: bool,
}

impl Element for ShimmerLineElement {
    type RequestLayoutState = (Arc<LineLayout>, Pixels);

    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let text_style = window.text_style();
        let rem_size = window.rem_size();

        let mut font = text_style.font();

        font.weight = self.font_weight;
        font.features = TABULAR_FEATURES.clone();

        let text = self.text.clone();
        let font_size = self.font_size;
        let base_color = self.base_color;
        let line_height_def = text_style.line_height;

        let shape_fresh = |window: &mut Window| {
            // Shape the entire string in one single TextRun so kerning pairs and subpixel
            // glyph positions remain identical across static and animated states.
            let layout = window.text_system().layout_line(
                text.clone(),
                font_size,
                &[TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color: base_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }],
                None,
            );

            let line_height = line_height_def
                .to_pixels(font_size.into(), rem_size)
                .max(layout.ascent + layout.descent)
                .ceil();

            (layout, line_height)
        };

        let (layout, line_height) = if let Some(global_id) = id {
            window.with_element_state(global_id, |prev: Option<ShimmerLineCache>, window| {
                if let Some(cache) = prev
                    && cache.text == text
                    && cache.font_size == font_size
                    && cache.rem_size == rem_size
                    && cache.font == font
                {
                    let res = (Arc::clone(&cache.layout), cache.line_height);

                    return (res, cache);
                }

                let (layout, line_height) = shape_fresh(window);

                let cache = ShimmerLineCache {
                    text: text.clone(),
                    font_size,
                    rem_size,
                    font: font.clone(),
                    layout: Arc::clone(&layout),
                    line_height,
                };

                ((layout, line_height), cache)
            })
        } else {
            shape_fresh(window)
        };

        let style = Style {
            size: size(layout.width.ceil().into(), line_height.into()),
            flex_shrink: 0.0,
            ..Style::default()
        };

        let layout_id = window.request_layout(style, [], cx);

        (layout_id, (layout, line_height))
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (layout, line_height): &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.text.is_empty() {
            return;
        }

        let static_run = [DecorationRun {
            len: self.text.len() as u32,
            color: self.base_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        }];

        if self.animate {
            let sweep = TimedColorSweep::new(
                Duration::from_millis(SHIMMER_DURATION_MS),
                self.highlight_color,
            )
            .with_band_half_width(SHIMMER_BAND_HALF_WIDTH)
            .with_peak_blend(SHIMMER_PEAK_BLEND)
            .with_max_fps(SHIMMER_MAX_FPS);

            window.with_timed_color_sweep(bounds, sweep, |window| {
                let _ = layout.paint(
                    bounds.origin,
                    *line_height,
                    TextAlign::Left,
                    Some(bounds.size.width),
                    &static_run,
                    window,
                    cx,
                );
            });
        } else {
            let _ = layout.paint(
                bounds.origin,
                *line_height,
                TextAlign::Left,
                Some(bounds.size.width),
                &static_run,
                window,
                cx,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    use gpui::{Context, IntoElement, ParentElement, Render, TestAppContext, Window, div};

    use super::ShimmerText;
    use crate::Theme;

    struct ShimmerHost {
        renders: Rc<Cell<usize>>,
        active: bool,
    }

    impl Render for ShimmerHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);

            div().child(ShimmerText::new("test-shimmer", "Working for 12s").active(self.active))
        }
    }

    #[gpui::test]
    async fn shimmer_text_animates_in_scene_without_rerendering_host_view(cx: &mut TestAppContext) {
        cx.update(|cx| {
            Theme::init(cx, gpui::WindowAppearance::Dark);
        });

        let renders = Rc::new(Cell::new(0));
        let renders_for_view = Rc::clone(&renders);

        let (_view, visual_cx) = cx.add_window_view(move |_window, _cx| ShimmerHost {
            renders: renders_for_view,
            active: true,
        });

        visual_cx.run_until_parked();

        let renders_after_mount = renders.get();

        // Advancing time for several shimmer frames must not trigger Rust view re-renders.
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(500));

        visual_cx.run_until_parked();

        assert_eq!(renders.get(), renders_after_mount);
    }
}
