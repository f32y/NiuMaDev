use std::cell::RefCell;
use std::panic::Location;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gpui::{
    App, Bounds, DecorationRun, Element, ElementId, EntityId, Font, FontFeatures, FontWeight,
    GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement, LayoutId,
    LineLayout, ParentElement, Pixels, RenderOnce, SharedString, Style, Task, TextAlign, TextRun,
    Window, div, px, size,
};
use rustc_hash::FxHashMap;

use crate::status_indicator::AnimationClock;
use crate::theme::{ActiveTheme, blend_hsla};

const SHIMMER_DURATION_MS: u64 = 1800;
const SHIMMER_FRAME_INTERVAL: Duration = Duration::from_millis(50); // 20 FPS
const SHIMMER_BAND_HALF_WIDTH: f32 = 0.24;
const SHIMMER_QUANTIZE_LEVELS: f32 = 12.0;

thread_local! {
    /// Per-view deduplicated shimmer wake tasks on the UI thread.
    /// Guarantees N concurrent `ShimmerText` instances inside the same view share ONE
    /// phase-aligned 20 FPS timer instead of staggering N independent animations up to 120 FPS.
    static SHIMMER_VIEW_TICKS: RefCell<FxHashMap<EntityId, Task<()>>> =
        RefCell::new(FxHashMap::default());
}

struct ClearShimmerTickOnDrop(EntityId);

impl Drop for ClearShimmerTickOnDrop {
    fn drop(&mut self) {
        SHIMMER_VIEW_TICKS.with(|ticks| {
            ticks.borrow_mut().remove(&self.0);
        });
    }
}

fn schedule_shimmer_view_tick(window: &mut Window, cx: &App) {
    let view_id = window.current_view();

    let already_scheduled = SHIMMER_VIEW_TICKS.with(|ticks| ticks.borrow().contains_key(&view_id));

    if already_scheduled {
        return;
    }

    let delay = AnimationClock::delay_until_next_tick(SHIMMER_FRAME_INTERVAL);

    let task = window.spawn(cx, async move |cx| {
        let _clear = ClearShimmerTickOnDrop(view_id);

        cx.background_executor().timer(delay).await;

        drop(_clear);

        let _ = cx.update(move |_, cx| cx.notify(view_id));
    });

    SHIMMER_VIEW_TICKS.with(|ticks| {
        ticks.borrow_mut().insert(view_id, task);
    });
}

static TABULAR_FEATURES: LazyLock<FontFeatures> =
    LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".to_string(), 1)])));

/// Muted status label with a low-power sweeping highlight band for active streaming states.
/// Shapes the full label in one `TextRun` and varies per-character `DecorationRun` colors so
/// kerning and glyph positions never shift during the shimmer sweep.
/// Renders static muted text with zero frame scheduling when `active` is false or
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
    char_count: usize,
    font_size: Pixels,
    rem_size: Pixels,
    font: Font,
    layout: Arc<LineLayout>,
    line_height: Pixels,
    scratch_runs: Vec<DecorationRun>,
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
    type RequestLayoutState = (Arc<LineLayout>, Pixels, usize);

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
            // Shape the entire string in one single TextRun so moving shimmer color boundaries
            // never break kerning pairs or subpixel glyph positioning.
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

        let (layout, line_height, char_count) = if let Some(global_id) = id {
            window.with_element_state(global_id, |prev: Option<ShimmerLineCache>, window| {
                let scratch_runs = match prev {
                    Some(cache)
                        if cache.text == text
                            && cache.font_size == font_size
                            && cache.rem_size == rem_size
                            && cache.font == font =>
                    {
                        let res = (
                            Arc::clone(&cache.layout),
                            cache.line_height,
                            cache.char_count,
                        );

                        return (res, cache);
                    }
                    Some(cache) => cache.scratch_runs,
                    None => Vec::new(),
                };

                let (layout, line_height) = shape_fresh(window);
                let char_count = text.chars().count();

                let cache = ShimmerLineCache {
                    text: text.clone(),
                    char_count,
                    font_size,
                    rem_size,
                    font: font.clone(),
                    layout: Arc::clone(&layout),
                    line_height,
                    scratch_runs,
                };

                ((layout, line_height, char_count), cache)
            })
        } else {
            let (layout, line_height) = shape_fresh(window);

            (layout, line_height, text.chars().count())
        };

        let style = Style {
            size: size(layout.width.ceil().into(), line_height.into()),
            flex_shrink: 0.0,
            ..Style::default()
        };

        let layout_id = window.request_layout(style, [], cx);

        (layout_id, (layout, line_height, char_count))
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
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        (layout, line_height, char_count): &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.text.is_empty() {
            return;
        }

        if self.animate {
            let phase = AnimationClock::cycle_phase(Duration::from_millis(SHIMMER_DURATION_MS));

            schedule_shimmer_view_tick(window, cx);

            if let Some(global_id) = id {
                let text = &self.text;
                let char_count = *char_count;
                let base_color = self.base_color;
                let highlight_color = self.highlight_color;
                let line_height = *line_height;

                window.with_element_state(global_id, |prev: Option<ShimmerLineCache>, window| {
                    if let Some(mut cache) = prev {
                        fill_shimmer_decorations_with_count(
                            text,
                            char_count,
                            phase,
                            base_color,
                            highlight_color,
                            &mut cache.scratch_runs,
                        );

                        let _ = layout.paint(
                            bounds.origin,
                            line_height,
                            TextAlign::Left,
                            Some(bounds.size.width),
                            &cache.scratch_runs,
                            window,
                            cx,
                        );

                        return ((), cache);
                    }

                    // Fallback if element state was absent (should not occur after request_layout).
                    let mut runs = Vec::with_capacity(24);

                    fill_shimmer_decorations_with_count(
                        text,
                        char_count,
                        phase,
                        base_color,
                        highlight_color,
                        &mut runs,
                    );

                    let _ = layout.paint(
                        bounds.origin,
                        line_height,
                        TextAlign::Left,
                        Some(bounds.size.width),
                        &runs,
                        window,
                        cx,
                    );

                    (
                        (),
                        ShimmerLineCache {
                            text: text.clone(),
                            char_count,
                            font_size: self.font_size,
                            rem_size: window.rem_size(),
                            font: window.text_style().font(),
                            layout: Arc::clone(layout),
                            line_height,
                            scratch_runs: runs,
                        },
                    )
                });
            } else {
                let mut runs = Vec::with_capacity(24);

                fill_shimmer_decorations_with_count(
                    &self.text,
                    *char_count,
                    phase,
                    self.base_color,
                    self.highlight_color,
                    &mut runs,
                );

                let _ = layout.paint(
                    bounds.origin,
                    *line_height,
                    TextAlign::Left,
                    Some(bounds.size.width),
                    &runs,
                    window,
                    cx,
                );
            }
        } else {
            let static_run = [DecorationRun {
                len: self.text.len() as u32,
                color: self.base_color,
                background_color: None,
                underline: None,
                strikethrough: None,
            }];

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
fn build_shimmer_decorations(
    text: &str,
    phase: f32,
    base_color: Hsla,
    highlight_color: Hsla,
) -> Vec<DecorationRun> {
    let mut runs = Vec::with_capacity(24);

    fill_shimmer_decorations_with_count(
        text,
        text.chars().count(),
        phase,
        base_color,
        highlight_color,
        &mut runs,
    );

    runs
}

fn fill_shimmer_decorations_with_count(
    text: &str,
    char_count: usize,
    phase: f32,
    base_color: Hsla,
    highlight_color: Hsla,
    runs: &mut Vec<DecorationRun>,
) {
    runs.clear();

    if char_count == 0 {
        return;
    }

    let center = -0.25 + phase * 1.5;
    let denom = (char_count.saturating_sub(1)).max(1) as f32;

    let mut active_len: u32 = 0;
    let mut active_level: Option<u8> = None;

    for (idx, ch) in text.chars().enumerate() {
        let char_len = ch.len_utf8() as u32;
        let pos = idx as f32 / denom;
        let distance = (pos - center).abs();

        let level = if distance < SHIMMER_BAND_HALF_WIDTH {
            let norm = 1.0 - (distance / SHIMMER_BAND_HALF_WIDTH);
            let smooth = norm * norm * (3.0 - 2.0 * norm);

            (smooth * SHIMMER_QUANTIZE_LEVELS).round() as u8
        } else {
            0
        };

        match active_level {
            Some(prev_level) if prev_level == level => {
                active_len += char_len;
            }
            Some(prev_level) => {
                runs.push(make_decoration_run(
                    active_len,
                    prev_level,
                    base_color,
                    highlight_color,
                ));

                active_level = Some(level);
                active_len = char_len;
            }
            None => {
                active_level = Some(level);
                active_len = char_len;
            }
        }
    }

    if let Some(prev_level) = active_level
        && active_len > 0
    {
        runs.push(make_decoration_run(
            active_len,
            prev_level,
            base_color,
            highlight_color,
        ));
    }
}

fn make_decoration_run(
    len: u32,
    level: u8,
    base_color: Hsla,
    highlight_color: Hsla,
) -> DecorationRun {
    let color = if level == 0 {
        base_color
    } else {
        let ratio = (f32::from(level) / SHIMMER_QUANTIZE_LEVELS).clamp(0.0, 1.0);

        blend_hsla(base_color, highlight_color, ratio * 0.85)
    };

    DecorationRun {
        len,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

#[cfg(test)]
mod tests {
    use gpui::hsla;

    use super::build_shimmer_decorations;

    #[test]
    fn shimmer_decorations_cover_full_utf8_length_without_gaps() {
        let base = hsla(0.0, 0.0, 0.5, 1.0);
        let highlight = hsla(0.0, 0.0, 0.9, 1.0);

        for sample in ["Working for 12s", "处理中 12s", "W", ""] {
            for step in 0..=10 {
                let phase = step as f32 / 10.0;
                let runs = build_shimmer_decorations(sample, phase, base, highlight);
                let total_bytes: usize = runs.iter().map(|run| run.len as usize).sum();

                assert_eq!(total_bytes, sample.len());
            }
        }
    }
}
