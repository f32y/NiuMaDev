use gpui::{
    App, Hsla, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use super::{analytics_card_header, mono_pill};
use crate::card::Card;
use crate::theme::{ActiveTheme, Theme};
use crate::tooltip::tooltip_text;

/// Five-level activity intensity scale shared across calendar and token heatmaps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeatmapIntensity {
    Zero,
    One,
    Two,
    Three,
    Four,
}

impl HeatmapIntensity {
    pub const ALL: [Self; 5] = [Self::Zero, Self::One, Self::Two, Self::Three, Self::Four];
}

/// Maps `value` relative to `max_value` onto the 5-level `HeatmapIntensity` scale.
pub fn compute_heatmap_intensity(value: u64, max_value: u64) -> HeatmapIntensity {
    if value == 0 || max_value == 0 {
        return HeatmapIntensity::Zero;
    }

    let ratio = value as f64 / max_value as f64;

    if ratio <= 0.25 {
        HeatmapIntensity::One
    } else if ratio <= 0.5 {
        HeatmapIntensity::Two
    } else if ratio <= 0.75 {
        HeatmapIntensity::Three
    } else {
        HeatmapIntensity::Four
    }
}

/// Resolves `(fill, border)` colors for a heatmap cell intensity against the active `Theme`.
pub fn heatmap_intensity_colors(intensity: HeatmapIntensity, theme: &Theme) -> (Hsla, Hsla) {
    match intensity {
        HeatmapIntensity::Zero => (theme.bg_control.opacity(0.55), theme.border_subtle),
        HeatmapIntensity::One => (theme.accent.opacity(0.22), theme.accent.opacity(0.30)),
        HeatmapIntensity::Two => (theme.accent.opacity(0.45), theme.accent.opacity(0.50)),
        HeatmapIntensity::Three => (theme.accent.opacity(0.70), theme.accent.opacity(0.72)),
        HeatmapIntensity::Four => (theme.accent, theme.accent),
    }
}

/// Single grid cell inside an `IntensityHeatmapCard`.
#[derive(Clone, Debug)]
pub struct HeatmapCell {
    pub intensity: HeatmapIntensity,
    pub tooltip: SharedString,
}

/// Calendar/activity intensity grid card with optional peak badge and Less..More legend footer.
#[derive(IntoElement)]
pub struct IntensityHeatmapCard {
    id: SharedString,
    title: SharedString,
    subtitle: SharedString,
    cells: Vec<HeatmapCell>,
    cols_per_row: usize,
    badge: Option<SharedString>,
    first_label: SharedString,
    last_label: SharedString,
    less_label: SharedString,
    more_label: SharedString,
    debug_selector: Option<SharedString>,
}

impl IntensityHeatmapCard {
    pub fn new(
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        subtitle: impl Into<SharedString>,
        cells: Vec<HeatmapCell>,
        cols_per_row: usize,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            cells,
            cols_per_row: cols_per_row.max(1),
            badge: None,
            first_label: SharedString::default(),
            last_label: SharedString::default(),
            less_label: SharedString::new_static("Less"),
            more_label: SharedString::new_static("More"),
            debug_selector: None,
        }
    }

    pub fn badge(mut self, badge: Option<SharedString>) -> Self {
        self.badge = badge;
        self
    }

    pub fn range_labels(
        mut self,
        first: impl Into<SharedString>,
        last: impl Into<SharedString>,
    ) -> Self {
        self.first_label = first.into();
        self.last_label = last.into();
        self
    }

    pub fn scale_labels(
        mut self,
        less: impl Into<SharedString>,
        more: impl Into<SharedString>,
    ) -> Self {
        self.less_label = less.into();
        self.more_label = more.into();
        self
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }
}

impl RenderOnce for IntensityHeatmapCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let trailing = self
            .badge
            .map(|text| mono_pill(text, theme.fg_primary, theme).into_any_element());
        let header = analytics_card_header(self.title, self.subtitle, trailing, px(12.0), theme);

        let cols_per_row = self.cols_per_row;
        let cell_height = if cols_per_row <= 7 { 22.0 } else { 16.0 };
        let mut grid = div().flex().flex_col().gap(px(4.0));

        for (row_idx, chunk) in self.cells.chunks(cols_per_row).enumerate() {
            let mut row = div().flex().items_center().gap(px(4.0)).w_full();

            for (col_idx, cell) in chunk.iter().enumerate() {
                let (fill, border) = heatmap_intensity_colors(cell.intensity, theme);

                row = row.child(
                    div()
                        .id((self.id.clone(), row_idx * 100 + col_idx))
                        .flex_1()
                        .h(px(cell_height))
                        .rounded(px(3.0))
                        .border_1()
                        .border_color(border)
                        .bg(fill)
                        .tooltip(tooltip_text(cell.tooltip.clone())),
                );
            }

            // Pad short trailing row so cell widths stay uniform.
            for _ in chunk.len()..cols_per_row {
                row = row.child(div().flex_1().h(px(cell_height)));
            }

            grid = grid.child(row);
        }

        let mut swatches = div().flex().items_center().gap(px(3.0));

        for level in HeatmapIntensity::ALL {
            let (fill, border) = heatmap_intensity_colors(level, theme);

            swatches = swatches.child(
                div()
                    .size(px(10.0))
                    .rounded(px(2.0))
                    .border_1()
                    .border_color(border)
                    .bg(fill),
            );
        }

        let footer = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .mt(px(12.0))
            .text_size(px(10.0))
            .text_color(theme.fg_muted)
            .child(self.first_label)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(self.less_label)
                    .child(swatches)
                    .child(self.more_label),
            )
            .child(self.last_label);

        let mut card = Card::new().hairline().fill_height().padding(14.0);

        if let Some(sel) = self.debug_selector {
            card = card.debug_selector(move || sel.to_string());
        }

        card.child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .justify_between()
                .w_full()
                .child(header)
                .child(grid)
                .child(footer),
        )
    }
}
