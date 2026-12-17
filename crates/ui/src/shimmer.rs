use std::panic::Location;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gpui::{
    App, Bounds, DecorationRun, Element, ElementId, Font, FontFeatures, FontWeight,
    GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement, LayoutId,
    LineLayout, ParentElement, Pixels, RenderOnce, SharedString, Style, Styled, TextAlign, TextRun,
    TimedColorSweep, TruncateFrom, Window, div, px, size,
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
/// Embedded line breaks are collapsed to a single line before calling GPUI's single-line
/// `layout_line` API so multi-line strings never paint overlapping baselines.
/// Renders static muted text with zero scene animation when `active` is false or
/// `App::reduce_motion` is enabled.
#[derive(IntoElement)]
pub struct ShimmerText {
    id: ElementId,
    text: SharedString,
    active: bool,
    truncate: bool,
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
            truncate: false,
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

    /// Allows the shimmer label to shrink inside constrained flex containers and truncate
    /// overflowing text with a trailing ellipsis (`…`).
    pub fn truncate(mut self) -> Self {
        self.truncate = true;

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

fn is_line_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
    )
}

/// Ensures `ShimmerText` only ever feeds single-line strings into GPUI's `layout_line`.
/// On Windows DirectWrite, `layout_line` ignores `baselineoriginy`, so embedded newlines paint
/// subsequent lines directly on top of line 1 at `(x = 0, y = 0)`.
fn sanitize_single_line(text: SharedString) -> SharedString {
    if !text.chars().any(is_line_break) {
        return text;
    }

    let mut output = String::with_capacity(text.len().min(256));
    let mut last_was_space = true;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                output.push(' ');

                last_was_space = true;
            }
        } else {
            output.push(ch);

            last_was_space = false;
        }
    }

    SharedString::from(output.trim_end().to_string())
}

impl RenderOnce for ShimmerText {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let base_color = self.base_color.unwrap_or(theme.fg_muted);
        let highlight_color = self.highlight_color.unwrap_or(theme.fg_primary);
        let text = sanitize_single_line(self.text);
        let font_size = self.font_size;
        let font_weight = self.font_weight;

        let animate = self.active && !text.is_empty() && !cx.reduce_motion();

        let mut root = div().debug_selector(|| "shimmer-text".to_string());

        if self.truncate {
            root = root.flex().min_w_0().max_w_full().overflow_hidden();
        }

        root.child(ShimmerLineElement {
            id: (self.id, "line").into(),
            text,
            font_size,
            font_weight,
            base_color,
            highlight_color,
            animate,
            truncate: self.truncate,
        })
        .into_any_element()
    }
}

struct TruncatedShimmerLayout {
    max_width: Pixels,
    layout: Arc<LineLayout>,
    text_len: usize,
}

struct ShimmerLineCache {
    text: SharedString,
    font_size: Pixels,
    rem_size: Pixels,
    font: Font,
    layout: Arc<LineLayout>,
    line_height: Pixels,
    truncated: Option<TruncatedShimmerLayout>,
}

struct ShimmerLineElement {
    id: ElementId,
    text: SharedString,
    font_size: Pixels,
    font_weight: FontWeight,
    base_color: Hsla,
    highlight_color: Hsla,
    animate: bool,
    truncate: bool,
}

impl Element for ShimmerLineElement {
    type RequestLayoutState = (Arc<LineLayout>, Pixels, Font);

    type PrepaintState = Option<(Arc<LineLayout>, usize)>;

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
                    truncated: None,
                };

                ((layout, line_height), cache)
            })
        } else {
            shape_fresh(window)
        };

        let style = if self.truncate {
            Style {
                size: size(layout.width.ceil().into(), line_height.into()),
                min_size: size(px(0.0).into(), line_height.into()),
                flex_shrink: 1.0,
                ..Style::default()
            }
        } else {
            Style {
                size: size(layout.width.ceil().into(), line_height.into()),
                flex_shrink: 0.0,
                ..Style::default()
            }
        };

        let layout_id = window.request_layout(style, [], cx);

        (layout_id, (layout, line_height, font))
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (layout, _line_height, font): &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        if !self.truncate || self.text.is_empty() || layout.width <= bounds.size.width + px(0.5) {
            return None;
        }

        let avail = bounds.size.width.max(px(0.0));

        if avail <= px(0.5) {
            return Some((Arc::clone(layout), 0));
        }

        let shape_truncated = |window: &mut Window, cx: &mut App| -> (Arc<LineLayout>, usize) {
            let base_run = [TextRun {
                len: self.text.len(),
                font: font.clone(),
                color: self.base_color,
                background_color: None,
                underline: None,
                strikethrough: None,
            }];

            let (truncated_text, _) = cx
                .text_system()
                .line_wrapper(font.clone(), self.font_size)
                .truncate_line(self.text.clone(), avail, "…", &base_run, TruncateFrom::End);

            let truncated_len = truncated_text.len();

            if truncated_len == 0 {
                return (Arc::clone(layout), 0);
            }

            let truncated_layout = window.text_system().layout_line(
                truncated_text,
                self.font_size,
                &[TextRun {
                    len: truncated_len,
                    font: font.clone(),
                    color: self.base_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }],
                None,
            );

            (truncated_layout, truncated_len)
        };

        if let Some(global_id) = id {
            let result =
                window.with_element_state(global_id, |prev: Option<ShimmerLineCache>, window| {
                    if let Some(mut cache) = prev {
                        if let Some(cached) = cache.truncated.as_ref()
                            && (cached.max_width - avail).abs() < px(0.5)
                        {
                            let res = (Arc::clone(&cached.layout), cached.text_len);

                            return (Some(res), cache);
                        }

                        let (truncated_layout, truncated_len) = shape_truncated(window, cx);

                        cache.truncated = Some(TruncatedShimmerLayout {
                            max_width: avail,
                            layout: Arc::clone(&truncated_layout),
                            text_len: truncated_len,
                        });

                        return (Some((truncated_layout, truncated_len)), cache);
                    }

                    // Fallback if element state was absent (should not happen after request_layout).
                    let (truncated_layout, truncated_len) = shape_truncated(window, cx);
                    let line_height = (layout.ascent + layout.descent).ceil();

                    let cache = ShimmerLineCache {
                        text: self.text.clone(),
                        font_size: self.font_size,
                        rem_size: window.rem_size(),
                        font: font.clone(),
                        layout: Arc::clone(layout),
                        line_height,
                        truncated: Some(TruncatedShimmerLayout {
                            max_width: avail,
                            layout: Arc::clone(&truncated_layout),
                            text_len: truncated_len,
                        }),
                    };

                    (Some((truncated_layout, truncated_len)), cache)
                });

            return result;
        }

        Some(shape_truncated(window, cx))
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (layout, line_height, _font): &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (paint_layout, paint_len) = match prepaint {
            Some((truncated_layout, truncated_len)) => (truncated_layout, *truncated_len),
            None => (layout, self.text.len()),
        };

        if paint_len == 0 {
            return;
        }

        let static_run = [DecorationRun {
            len: paint_len as u32,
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
                let _ = paint_layout.paint(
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
            let _ = paint_layout.paint(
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

    use gpui::{
        Context, InteractiveElement, IntoElement, ParentElement, Render, SharedString, Styled,
        TestAppContext, Window, div, px,
    };

    use super::{ShimmerText, sanitize_single_line};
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

    struct MultilineShimmerHost;

    impl Render for MultilineShimmerHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(4.0))
                .child(div().debug_selector(|| "shimmer-line-one".to_string()).child(
                    ShimmerText::new(
                        "line-one",
                        "Run \"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe\" -Command \"@'",
                    )
                    .active(true),
                ))
                .child(div().debug_selector(|| "shimmer-multiline".to_string()).child(
                    ShimmerText::new(
                        "multiline",
                        "Run \"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe\" -Command \"@'\nimport os, glob, json",
                    )
                    .active(true),
                ))
                .child(div().debug_selector(|| "shimmer-singleline".to_string()).child(
                    ShimmerText::new(
                        "singleline",
                        "Run \"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe\" -Command \"@' import os, glob, json",
                    )
                    .active(true),
                ))
        }
    }

    struct NarrowTruncateShimmerHost;

    impl Render for NarrowTruncateShimmerHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .debug_selector(|| "shimmer-narrow-row".to_string())
                .w(px(220.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    ShimmerText::new(
                        "narrow-shimmer",
                        "Ran Run \"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe\" -Command \"@'\nimport os, glob, json",
                    )
                    .active(true)
                    .truncate(),
                )
                .child(
                    div()
                        .debug_selector(|| "shimmer-narrow-sibling".to_string())
                        .flex_shrink_0()
                        .child("1m 4s"),
                )
        }
    }

    #[test]
    fn sanitize_single_line_collapses_embedded_line_breaks() {
        assert_eq!(
            sanitize_single_line(SharedString::from("Working for 12s")).as_ref(),
            "Working for 12s"
        );
        assert_eq!(
            sanitize_single_line(SharedString::from(
                "Run \"pwsh.exe\" -Command \"@'\nimport os, glob, json"
            ))
            .as_ref(),
            "Run \"pwsh.exe\" -Command \"@' import os, glob, json"
        );
        assert_eq!(
            sanitize_single_line(SharedString::from(
                "  a\r\n\t  b\u{2028}c\u{2029}d\u{000B}e\u{000C}f\u{0085}g  "
            ))
            .as_ref(),
            "a b c d e f g"
        );
        assert_eq!(
            sanitize_single_line(SharedString::from(" \r\n\t ")).as_ref(),
            ""
        );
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

    #[gpui::test]
    async fn shimmer_text_lays_out_multiline_input_sequentially_without_overlap(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            Theme::init(cx, gpui::WindowAppearance::Dark);
        });

        let (_view, visual_cx) = cx.add_window_view(|_window, _cx| MultilineShimmerHost);

        visual_cx.run_until_parked();

        let line_one = visual_cx
            .debug_bounds("shimmer-line-one")
            .expect("line-one bounds");

        let multiline = visual_cx
            .debug_bounds("shimmer-multiline")
            .expect("multiline bounds");

        let singleline = visual_cx
            .debug_bounds("shimmer-singleline")
            .expect("singleline bounds");

        assert!(
            multiline.size.width > line_one.size.width + px(20.0),
            "multiline input must collapse into one sequential line instead of overlapping at x=0 (line_one={:?}, multiline={:?})",
            line_one.size.width,
            multiline.size.width,
        );
        assert!(
            (f32::from(multiline.size.width) - f32::from(singleline.size.width)).abs() < 0.5,
            "multiline input must match collapsed single-line width (multiline={:?}, singleline={:?})",
            multiline.size.width,
            singleline.size.width,
        );
        assert!(
            (f32::from(multiline.size.height) - f32::from(singleline.size.height)).abs() < 0.5,
            "multiline input must keep single-line height (multiline={:?}, singleline={:?})",
            multiline.size.height,
            singleline.size.height,
        );
    }

    #[gpui::test]
    async fn shimmer_text_truncate_shrinks_inside_narrow_flex_row_and_preserves_siblings(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            Theme::init(cx, gpui::WindowAppearance::Dark);
        });

        let (_view, visual_cx) = cx.add_window_view(|_window, _cx| NarrowTruncateShimmerHost);

        visual_cx.run_until_parked();

        let row = visual_cx
            .debug_bounds("shimmer-narrow-row")
            .expect("narrow row bounds");

        let shimmer = visual_cx
            .debug_bounds("shimmer-text")
            .expect("truncated shimmer bounds");

        let sibling = visual_cx
            .debug_bounds("shimmer-narrow-sibling")
            .expect("sibling bounds");

        assert!(
            shimmer.right() <= sibling.left() + px(0.5),
            "truncated shimmer must not overlap sibling (shimmer={shimmer:?}, sibling={sibling:?})"
        );
        assert!(
            sibling.right() <= row.right() + px(0.5),
            "sibling must stay inside narrow row (sibling={sibling:?}, row={row:?})"
        );
    }
}
