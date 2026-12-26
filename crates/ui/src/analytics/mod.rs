//! Reusable analytics dashboard primitives: KPI metric cards, structured tooltips,
//! stacked bar charts, intensity heatmaps, and proportional mix bars.

pub use self::bar_chart::{StackedBarChartCard, StackedBarColumn};
pub use self::breakdown::{ProviderShareCard, RankedBarRow, RankedBreakdownCard};
pub use self::heatmap::{
    HeatmapCell, HeatmapIntensity, IntensityHeatmapCard, compute_heatmap_intensity,
    heatmap_intensity_colors,
};
pub use self::metric_card::MetricCard;
pub use self::proportion_bar::{ProportionBarCard, ProportionLegendLayout, ProportionSegment};
pub use self::table::{AnalyticsTableCard, TableColumn, mono_table_cell};
pub use self::tooltip::{
    StructuredTooltipData, StructuredTooltipFooterRow, StructuredTooltipRow, StructuredTooltipView,
};

mod bar_chart;
mod breakdown;
mod heatmap;
mod metric_card;
mod proportion_bar;
mod table;
mod tooltip;

use gpui::{
    AnyElement, App, Div, FontWeight, Hsla, InteractiveElement, ParentElement, Pixels,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px, relative,
};

use crate::styled_ext::{StyledExt, text_el, v_flex};
use crate::theme::Theme;

/// Key-checked single-slot cache for derived dashboard and popover view models.
#[derive(Debug)]
pub struct Memoized<K, V> {
    slot: Option<(K, V)>,
}

impl<K, V> Default for Memoized<K, V> {
    fn default() -> Self {
        Self { slot: None }
    }
}

impl<K, V> Memoized<K, V> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn value(&self) -> Option<&V> {
        self.slot.as_ref().map(|(_, value)| value)
    }

    pub fn get_or_insert_with(&mut self, key: K, build: impl FnOnce() -> V) -> &V
    where
        K: PartialEq,
    {
        let hit = self
            .slot
            .as_ref()
            .is_some_and(|(cached_key, _)| *cached_key == key);

        if !hit {
            let value = build();
            self.slot = Some((key, value));
        }

        &self.slot.as_ref().expect("memoized slot populated above").1
    }
}

/// Renders a standard analytics card header with title, subtitle, and optional right-side badge or control.
pub fn analytics_card_header(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    trailing: Option<AnyElement>,
    margin_bottom: Pixels,
    theme: &Theme,
) -> Div {
    let title_col = v_flex()
        .min_w_0()
        .child(text_el(12.0, theme.fg_primary, title.into()).font_weight(FontWeight::SEMIBOLD))
        .child(text_el(11.0, theme.fg_muted, subtitle.into()).mt(px(2.0)));

    let mut header = div()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(10.0))
        .mb(margin_bottom)
        .child(title_col);

    if let Some(el) = trailing {
        header = header.child(el);
    }

    header
}

/// Renders a horizontal rounded proportion bar with clamped fill ratio in `[0.0, 1.0]`.
pub fn proportion_track(ratio: f32, height: Pixels, color: Hsla, theme: &Theme) -> Div {
    let clamped = ratio.clamp(0.0, 1.0);

    div()
        .h(height)
        .w_full()
        .rounded_full()
        .overflow_hidden()
        .bg(theme.bg_control)
        .child(div().h_full().w(relative(clamped)).rounded_full().bg(color))
}

/// Renders a multi-segment horizontal stacked proportion bar scaled by the sum of `segments`.
pub fn stacked_proportion_track(segments: &[(u64, Hsla)], height: Pixels, theme: &Theme) -> Div {
    let total: u64 = segments
        .iter()
        .map(|&(value, _)| value)
        .fold(0, u64::saturating_add);

    let mut track = div()
        .flex()
        .h(height)
        .w_full()
        .rounded_full()
        .overflow_hidden()
        .bg(theme.bg_control);

    if total > 0 {
        let total_f = total as f32;

        for &(value, color) in segments {
            if value > 0 {
                track = track.child(div().h_full().w(relative(value as f32 / total_f)).bg(color));
            }
        }
    }

    track
}

/// Renders a compact monospace metadata pill badge used in analytics card headers.
pub fn mono_pill(text: impl Into<SharedString>, text_color: Hsla, theme: &Theme) -> Div {
    div()
        .flex_shrink_0()
        .pad_xy(7.0, 2.0)
        .surface(6.0, theme.border_subtle, theme.bg_panel)
        .font_family(theme.mono_font_family.clone())
        .text_size(px(10.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(text_color)
        .child(text.into())
}

/// Renders the centered expand/collapse pill button below a truncated analytics table.
pub fn table_expand_toggle(
    id: impl Into<SharedString>,
    total_count: usize,
    initial_visible: usize,
    expanded: bool,
    theme: &Theme,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
) -> Div {
    let label = if expanded {
        format!("{initial_visible} / {total_count}")
    } else {
        format!("+{}", total_count.saturating_sub(initial_visible))
    };

    let hover_border = theme.border_strong;
    let fg_primary = theme.fg_primary;

    div().flex().justify_center().mt(px(8.0)).child(
        div()
            .id(id.into())
            .pad_xy(10.0, 4.0)
            .surface(6.0, theme.border_subtle, theme.bg_panel)
            .font_family(theme.mono_font_family.clone())
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_muted)
            .cursor_pointer()
            .hover(move |style| style.border_color(hover_border).text_color(fg_primary))
            .on_click(move |_event, window, cx| {
                on_toggle(window, cx);
            })
            .child(label),
    )
}

/// Computes stacked bar segment heights in pixels, enforcing a visible minimum height per
/// non-zero segment and normalizing proportionally if clamping exceeds `plot_height`.
pub fn compute_stacked_bar_heights(
    segments: &[(Hsla, u64)],
    max_val: u64,
    plot_height: f32,
) -> Vec<(Hsla, f32)> {
    let denom = max_val.max(1) as f32;

    let mut heights: Vec<(Hsla, f32)> = segments
        .iter()
        .filter_map(|&(color, value)| {
            if value == 0 {
                return None;
            }

            let h = ((value as f32 / denom) * plot_height).clamp(2.5, plot_height);
            Some((color, h))
        })
        .collect();

    let raw_sum: f32 = heights.iter().map(|(_, h)| *h).sum();

    if raw_sum > plot_height {
        let scale = plot_height / raw_sum;
        for (_, h) in &mut heights {
            *h *= scale;
        }
    }

    heights
}

#[cfg(test)]
mod tests {
    use gpui::hsla;

    use super::{
        HeatmapIntensity, Memoized, compute_heatmap_intensity, compute_stacked_bar_heights,
    };

    #[test]
    fn memoized_recomputes_only_when_key_changes() {
        let mut cache = Memoized::new();
        let mut builds = 0usize;

        let first = *cache.get_or_insert_with((1u64, "a"), || {
            builds += 1;
            42
        });
        let second = *cache.get_or_insert_with((1u64, "a"), || {
            builds += 1;
            99
        });
        let third = *cache.get_or_insert_with((2u64, "a"), || {
            builds += 1;
            7
        });

        assert_eq!((first, second, third, builds), (42, 42, 7, 2));
    }

    #[test]
    fn compute_stacked_bar_heights_filters_zeros_and_clamps_overflow() {
        let a = hsla(0.5, 0.7, 0.5, 1.0);
        let b = hsla(0.3, 0.7, 0.5, 1.0);
        let c = hsla(0.1, 0.7, 0.5, 1.0);

        let empty = compute_stacked_bar_heights(&[(a, 0), (b, 0)], 100, 100.0);
        assert!(empty.is_empty());

        let tiny = compute_stacked_bar_heights(&[(a, 1), (b, 0)], 10_000, 100.0);
        assert_eq!(tiny.len(), 1);
        assert!((tiny[0].1 - 2.5).abs() < 1e-4);

        let full = compute_stacked_bar_heights(&[(a, 99), (b, 1), (c, 1)], 100, 100.0);
        let total: f32 = full.iter().map(|(_, h)| *h).sum();
        assert!((total - 100.0).abs() < 1e-3);
    }

    #[test]
    fn compute_heatmap_intensity_buckets_boundaries() {
        assert_eq!(compute_heatmap_intensity(0, 100), HeatmapIntensity::Zero);
        assert_eq!(compute_heatmap_intensity(10, 0), HeatmapIntensity::Zero);
        assert_eq!(compute_heatmap_intensity(25, 100), HeatmapIntensity::One);
        assert_eq!(compute_heatmap_intensity(50, 100), HeatmapIntensity::Two);
        assert_eq!(compute_heatmap_intensity(75, 100), HeatmapIntensity::Three);
        assert_eq!(compute_heatmap_intensity(76, 100), HeatmapIntensity::Four);
    }
}
