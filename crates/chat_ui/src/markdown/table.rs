//! Interactive column-resizable Markdown table widget and column width state.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, CursorStyle, DispatchPhase, FontWeight, Hitbox, HitboxBehavior,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, RenderOnce, SharedString, Styled, Window, canvas, div,
    fill, point, px, size,
};
use nmd_ui::{ActiveTheme, HorizontalScrollArea, Theme};
use smallvec::{SmallVec, smallvec};

use super::TableAlignment;
use super::parser::TABLE_COL_MIN_WIDTH;

/// Minimum width (in logical pixels) allowed when interactively dragging a table column divider.
pub const TABLE_RESIZE_MIN_COL_WIDTH: f32 = 48.0;

/// Maximum width (in logical pixels) allowed when interactively dragging a table column divider.
pub const TABLE_RESIZE_MAX_COL_WIDTH: f32 = 1200.0;

const TABLE_COMPACT_COL_THRESHOLD: f32 = 76.0;
const DIVIDER_HIT_HALF_WIDTH_PX: f32 = 4.0;
const DIVIDER_LINE_WIDTH_PX: f32 = 2.0;

/// User-adjusted column widths for a single Markdown table, keyed by `table_key`.
#[derive(Clone, Debug, PartialEq)]
pub struct TableColWidths {
    /// Materialized logical widths in px for every column `0..col_count`.
    pub widths: SmallVec<[f32; 8]>,
    /// Tracks which columns were user-resized so resetting the last customized
    /// column cleanly drops the override and restores automatic flex layout.
    pub customized: SmallVec<[bool; 8]>,
}

impl TableColWidths {
    /// Snapshots the currently rendered column widths before applying the first user drag.
    /// Non-dragged columns keep their exact measured width so adjacent compact columns do not jump.
    pub fn from_measured(measured: &[f32]) -> Self {
        Self {
            widths: measured.iter().map(|&w| w.max(1.0)).collect(),
            customized: smallvec![false; measured.len()],
        }
    }

    pub fn is_valid_for(&self, col_count: usize) -> bool {
        col_count > 0 && self.widths.len() == col_count && self.customized.len() == col_count
    }

    /// Updates a single column width, clamped to `[min_floor, TABLE_RESIZE_MAX_COL_WIDTH]`
    /// where `min_floor` is `TABLE_RESIZE_MIN_COL_WIDTH` (or the column's existing narrower
    /// compact width so dragging left never unexpectedly widens a compact column).
    /// Returns `true` when the stored value or customized flag changed.
    pub fn set_column_width(&mut self, col_idx: usize, width: f32) -> bool {
        if col_idx >= self.widths.len() || !width.is_finite() {
            return false;
        }

        let min_floor = TABLE_RESIZE_MIN_COL_WIDTH.min(self.widths[col_idx]);

        let clamped = width.round().clamp(min_floor, TABLE_RESIZE_MAX_COL_WIDTH);

        if (self.widths[col_idx] - clamped).abs() < 0.5 && self.customized[col_idx] {
            return false;
        }

        self.widths[col_idx] = clamped;
        self.customized[col_idx] = true;

        true
    }

    /// Resets `col_idx` back to its auto-estimated `default_width` (or resets the entire table
    /// when `reset_all` is true, when `col_idx` was not customized, or when no other customized
    /// columns remain). Returns `None` when the table should return to pure automatic layout.
    pub fn reset_column(
        &self,
        col_idx: usize,
        default_width: f32,
        reset_all: bool,
    ) -> Option<Self> {
        if reset_all || col_idx >= self.widths.len() || !self.customized[col_idx] {
            return None;
        }

        let mut next = self.clone();

        next.widths[col_idx] = default_width.max(1.0);
        next.customized[col_idx] = false;

        if next.customized.iter().any(|&flag| flag) {
            Some(next)
        } else {
            None
        }
    }
}

/// Callback invoked when a table's column widths are dragged (`Some`) or reset to auto (`None`).
pub type TableColResizeHandler =
    Rc<dyn Fn(SharedString, Option<TableColWidths>, &mut Window, &mut App)>;

#[derive(Clone, Copy)]
struct TableCellLayout {
    col_count: usize,
    any_wide_col: bool,
    cell_px: f32,
    font_size: f32,
    bold: bool,
}

struct ActiveColumnDrag {
    col_idx: usize,
    start_x: f32,
    start_width: f32,
    last_width: f32,
    base_widths: TableColWidths,
}

#[derive(Default)]
struct TableResizeState {
    hovered_col: Option<usize>,
    active_drag: Option<ActiveColumnDrag>,
    /// Local fallback storage when the host does not supply an external `on_resize` store
    /// (for example, standalone `QuestionCard` markdown).
    local_widths: Option<TableColWidths>,
}

type ColBoundsSlots = Rc<RefCell<SmallVec<[Bounds<Pixels>; 8]>>>;

fn attach_col_bounds_probe(
    cell_el: gpui::Div,
    col_idx: usize,
    captured_col_bounds: Option<&ColBoundsSlots>,
) -> gpui::Div {
    let Some(bounds_ref) = captured_col_bounds.map(Rc::clone) else {
        return cell_el;
    };

    cell_el.child(
        canvas(
            move |bounds, _window, _cx| {
                let mut slots = bounds_ref.borrow_mut();

                if let Some(slot) = slots.get_mut(col_idx) {
                    *slot = bounds;
                }
            },
            |_bounds, _state, _window, _cx| {},
        )
        .absolute()
        .inset_0(),
    )
}

fn hovered_divider_col(hitboxes: &[(usize, Hitbox)], window: &Window) -> Option<usize> {
    hitboxes
        .iter()
        .find(|(_, hb)| hb.is_hovered(window))
        .map(|&(idx, _)| idx)
}

fn build_table_cell(
    col_idx: usize,
    min_w: f32,
    custom_width: Option<f32>,
    align: TableAlignment,
    layout: TableCellLayout,
    theme: &Theme,
) -> gpui::Div {
    let mut cell_el = div()
        .relative()
        .flex()
        .flex_col()
        .px(px(layout.cell_px))
        .py(px(7.0))
        .text_size(px(layout.font_size))
        .text_color(theme.fg_primary);

    if layout.bold {
        cell_el = cell_el.font_weight(FontWeight::SEMIBOLD);
    }

    if let Some(custom_w) = custom_width {
        if col_idx + 1 < layout.col_count {
            cell_el = cell_el
                .flex_shrink_0()
                .w(px(custom_w))
                .min_w_0()
                .overflow_hidden();
        } else {
            cell_el = cell_el.flex_1().min_w(px(custom_w)).overflow_hidden();
        }
    } else if layout.any_wide_col && min_w <= TABLE_COMPACT_COL_THRESHOLD {
        cell_el = cell_el.flex_shrink_0().w(px(min_w));
    } else {
        cell_el = cell_el.flex_1().min_w(px(min_w));
    }

    if col_idx > 0 {
        cell_el = cell_el.border_l_1().border_color(theme.border_subtle);
    }

    match align {
        TableAlignment::Left => cell_el.items_start().text_left(),
        TableAlignment::Center => cell_el.items_center().text_center(),
        TableAlignment::Right => cell_el.items_end().text_right(),
    }
}

/// Self-contained Markdown table grid wrapped in `HorizontalScrollArea` with interactive
/// drag-to-resize column dividers and double-click auto-width reset.
#[derive(IntoElement)]
pub(super) struct ResizableMarkdownTable {
    table_id: SharedString,
    table_key: SharedString,
    alignments: SmallVec<[TableAlignment; 8]>,
    col_min_widths: SmallVec<[f32; 8]>,
    header_cells: Vec<AnyElement>,
    body_rows: Vec<Vec<AnyElement>>,
    host_widths: Option<TableColWidths>,
    on_resize: Option<TableColResizeHandler>,
}

impl ResizableMarkdownTable {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        table_id: SharedString,
        table_key: SharedString,
        alignments: &[TableAlignment],
        col_min_widths_bits: &[u32],
        header_cells: Vec<AnyElement>,
        body_rows: Vec<Vec<AnyElement>>,
        host_widths: Option<TableColWidths>,
        on_resize: Option<TableColResizeHandler>,
    ) -> Self {
        let col_count = col_min_widths_bits
            .len()
            .max(header_cells.len())
            .max(body_rows.first().map_or(0, Vec::len));

        let mut col_min_widths = SmallVec::with_capacity(col_count);

        for col_idx in 0..col_count {
            let min_w = col_min_widths_bits
                .get(col_idx)
                .map_or(TABLE_COL_MIN_WIDTH, |&bits| f32::from_bits(bits));

            col_min_widths.push(min_w);
        }

        let mut align_vec = SmallVec::with_capacity(col_count);

        for col_idx in 0..col_count {
            align_vec.push(alignments.get(col_idx).copied().unwrap_or_default());
        }

        Self {
            table_id,
            table_key,
            alignments: align_vec,
            col_min_widths,
            header_cells,
            body_rows,
            host_widths,
            on_resize,
        }
    }
}

impl RenderOnce for ResizableMarkdownTable {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let col_count = self.col_min_widths.len();
        let resizable = col_count >= 2;

        let cell_px = if col_count >= 5 { 8.0 } else { 10.0 };

        let any_wide_col = self
            .col_min_widths
            .iter()
            .any(|&min_w| min_w > TABLE_COMPACT_COL_THRESHOLD);

        let resize_state = resizable.then(|| {
            window.use_keyed_state((self.table_key.clone(), 1usize), cx, |_, _| {
                TableResizeState::default()
            })
        });

        let active_override: Option<TableColWidths> = self
            .host_widths
            .filter(|w| w.is_valid_for(col_count))
            .or_else(|| {
                resize_state
                    .as_ref()
                    .and_then(|state| state.read(cx).local_widths.clone())
                    .filter(|w| w.is_valid_for(col_count))
            });

        let theme = cx.theme();

        let total_min_w: f32 = if let Some(custom) = &active_override {
            custom.widths.iter().copied().sum()
        } else {
            self.col_min_widths.iter().copied().sum()
        };

        let header_layout = TableCellLayout {
            col_count,
            any_wide_col,
            cell_px,
            font_size: 12.5,
            bold: true,
        };

        let body_layout = TableCellLayout {
            col_count,
            any_wide_col,
            cell_px,
            font_size: 13.0,
            bold: false,
        };

        let captured_col_bounds: Option<ColBoundsSlots> =
            resizable.then(|| Rc::new(RefCell::new(smallvec![Bounds::default(); col_count])));

        let capture_from_header = !self.header_cells.is_empty();

        let mut inner = div()
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .min_w(px(total_min_w));

        if !self.header_cells.is_empty() {
            let mut header_row = div()
                .flex()
                .w_full()
                .bg(theme.bg_code)
                .border_b_1()
                .border_color(theme.border_subtle);

            for (col_idx, cell_content) in self.header_cells.into_iter().enumerate() {
                let align = self.alignments.get(col_idx).copied().unwrap_or_default();

                let min_w = self
                    .col_min_widths
                    .get(col_idx)
                    .copied()
                    .unwrap_or(TABLE_COL_MIN_WIDTH);

                let custom_w = active_override
                    .as_ref()
                    .and_then(|custom| custom.widths.get(col_idx).copied());

                let col_debug_key = self.table_key.clone();

                let cell_el = attach_col_bounds_probe(
                    build_table_cell(col_idx, min_w, custom_w, align, header_layout, theme)
                        .debug_selector(move || format!("{col_debug_key}-col-{col_idx}"))
                        .child(cell_content),
                    col_idx,
                    captured_col_bounds.as_ref(),
                );

                header_row = header_row.child(cell_el);
            }

            inner = inner.child(header_row);
        }

        for (row_idx, row_cells) in self.body_rows.into_iter().enumerate() {
            let mut row_el = div().flex().w_full();

            if row_idx > 0 {
                row_el = row_el.border_t_1().border_color(theme.border_subtle);
            }

            if row_idx % 2 == 1 {
                row_el = row_el.bg(theme.bg_control.opacity(0.35));
            }

            let capture_this_row = !capture_from_header && row_idx == 0;

            for (col_idx, cell_content) in row_cells.into_iter().enumerate() {
                let align = self.alignments.get(col_idx).copied().unwrap_or_default();

                let min_w = self
                    .col_min_widths
                    .get(col_idx)
                    .copied()
                    .unwrap_or(TABLE_COL_MIN_WIDTH);

                let custom_w = active_override
                    .as_ref()
                    .and_then(|custom| custom.widths.get(col_idx).copied());

                let mut cell_el =
                    build_table_cell(col_idx, min_w, custom_w, align, body_layout, theme)
                        .child(cell_content);

                if capture_this_row {
                    let col_debug_key = self.table_key.clone();

                    cell_el = attach_col_bounds_probe(
                        cell_el.debug_selector(move || format!("{col_debug_key}-col-{col_idx}")),
                        col_idx,
                        captured_col_bounds.as_ref(),
                    );
                }

                row_el = row_el.child(cell_el);
            }

            inner = inner.child(row_el);
        }

        if let (Some(state), Some(col_bounds_ref)) = (resize_state, captured_col_bounds) {
            let hover_color = theme.border_strong;
            let drag_color = theme.accent;
            let table_key = self.table_key.clone();
            let default_widths = self.col_min_widths;
            let on_resize = self.on_resize;
            let current_override = active_override;

            let (hovered_col, dragging_col) = {
                let s = state.read(cx);

                (s.hovered_col, s.active_drag.as_ref().map(|d| d.col_idx))
            };

            let bounds_for_prepaint = Rc::clone(&col_bounds_ref);
            let bounds_for_paint = col_bounds_ref;

            let overlay = canvas(
                move |inner_bounds, window, _cx| {
                    let slots = bounds_for_prepaint.borrow();

                    let mut dividers: SmallVec<[(usize, Pixels, Hitbox); 8]> = SmallVec::new();

                    if inner_bounds.size.height <= px(0.0) {
                        return dividers;
                    }

                    for col_idx in 0..col_count.saturating_sub(1) {
                        let Some(col_bounds) = slots.get(col_idx).copied() else {
                            continue;
                        };

                        if col_bounds.size.width <= px(0.0) {
                            continue;
                        }

                        let divider_x = col_bounds.right();

                        let strip = Bounds::new(
                            point(
                                divider_x - px(DIVIDER_HIT_HALF_WIDTH_PX),
                                inner_bounds.top(),
                            ),
                            size(
                                px(DIVIDER_HIT_HALF_WIDTH_PX * 2.0),
                                inner_bounds.size.height,
                            ),
                        );

                        let hitbox = window.insert_hitbox(strip, HitboxBehavior::Normal);

                        dividers.push((col_idx, divider_x, hitbox));
                    }

                    dividers
                },
                move |inner_bounds, dividers, window, _cx| {
                    if dividers.is_empty() {
                        return;
                    }

                    for &(col_idx, divider_x, ref hitbox) in &dividers {
                        window.set_cursor_style(CursorStyle::ResizeLeftRight, hitbox);

                        let line_color = if dragging_col == Some(col_idx) {
                            Some(drag_color)
                        } else if dragging_col.is_none() && hovered_col == Some(col_idx) {
                            Some(hover_color)
                        } else {
                            None
                        };

                        if let Some(color) = line_color {
                            let line_bounds = Bounds::new(
                                point(
                                    divider_x - px(DIVIDER_LINE_WIDTH_PX * 0.5 - 0.5),
                                    inner_bounds.top(),
                                ),
                                size(px(DIVIDER_LINE_WIDTH_PX), inner_bounds.size.height),
                            );

                            window.paint_quad(fill(line_bounds, color));
                        }
                    }

                    if dragging_col.is_some() {
                        window.set_window_cursor_style(CursorStyle::ResizeLeftRight);
                    }

                    let hitboxes: Rc<SmallVec<[(usize, Hitbox); 8]>> = Rc::new(
                        dividers
                            .into_iter()
                            .map(|(col_idx, _, hb)| (col_idx, hb))
                            .collect(),
                    );

                    // MouseDown: start column drag or double-click reset, stopping propagation so
                    // ChatView text selection / word-expansion never fires on divider interaction.
                    {
                        let hitboxes_down = Rc::clone(&hitboxes);
                        let bounds_down = Rc::clone(&bounds_for_paint);
                        let state_down = state.clone();
                        let on_resize_down = on_resize.clone();
                        let table_key_down = table_key.clone();
                        let default_widths_down = default_widths.clone();
                        let override_down = current_override.clone();

                        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                                return;
                            }

                            let Some(col_idx) = hovered_divider_col(&hitboxes_down, window) else {
                                return;
                            };

                            window.prevent_default();
                            cx.stop_propagation();

                            if event.click_count >= 2 {
                                let existing = override_down.as_ref().or_else(|| {
                                    state_down
                                        .read(cx)
                                        .local_widths
                                        .as_ref()
                                        .filter(|w| w.is_valid_for(col_count))
                                });

                                let Some(existing_widths) = existing else {
                                    state_down.update(cx, |s, cx| {
                                        if s.active_drag.take().is_some() {
                                            cx.notify();
                                        }
                                    });

                                    return;
                                };

                                let default_w = default_widths_down
                                    .get(col_idx)
                                    .copied()
                                    .unwrap_or(TABLE_COL_MIN_WIDTH);

                                let next = existing_widths.reset_column(
                                    col_idx,
                                    default_w,
                                    event.modifiers.shift,
                                );

                                if let Some(handler) = &on_resize_down {
                                    state_down.update(cx, |s, _cx| {
                                        s.active_drag = None;
                                    });

                                    handler(table_key_down.clone(), next, window, cx);
                                } else {
                                    state_down.update(cx, |s, cx| {
                                        s.active_drag = None;
                                        s.local_widths = next;

                                        cx.notify();
                                    });
                                }

                                return;
                            }

                            let measured: SmallVec<[f32; 8]> = {
                                let slots = bounds_down.borrow();

                                (0..col_count)
                                    .map(|idx| {
                                        let w =
                                            slots.get(idx).map_or(0.0, |b| f32::from(b.size.width));

                                        if w > 0.5 {
                                            w
                                        } else {
                                            default_widths_down
                                                .get(idx)
                                                .copied()
                                                .unwrap_or(TABLE_COL_MIN_WIDTH)
                                        }
                                    })
                                    .collect()
                            };

                            let start_width = measured
                                .get(col_idx)
                                .copied()
                                .unwrap_or(TABLE_RESIZE_MIN_COL_WIDTH);

                            let base_widths = override_down
                                .clone()
                                .or_else(|| {
                                    state_down
                                        .read(cx)
                                        .local_widths
                                        .clone()
                                        .filter(|w| w.is_valid_for(col_count))
                                })
                                .unwrap_or_else(|| TableColWidths::from_measured(&measured));

                            state_down.update(cx, |s, cx| {
                                s.hovered_col = Some(col_idx);

                                s.active_drag = Some(ActiveColumnDrag {
                                    col_idx,
                                    start_x: f32::from(event.position.x),
                                    start_width,
                                    last_width: start_width,
                                    base_widths,
                                });

                                cx.notify();
                            });
                        });
                    }

                    // MouseMove: live column drag update or divider hover highlight transition.
                    {
                        let hitboxes_move = Rc::clone(&hitboxes);
                        let state_move = state.clone();
                        let on_resize_move = on_resize.clone();
                        let table_key_move = table_key.clone();

                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase != DispatchPhase::Bubble {
                                return;
                            }

                            let drag_snapshot = state_move
                                .read(cx)
                                .active_drag
                                .as_ref()
                                .map(|d| (d.col_idx, d.start_x, d.start_width, d.last_width));

                            if let Some((col_idx, start_x, start_width, last_width)) = drag_snapshot
                            {
                                if event.pressed_button != Some(MouseButton::Left) {
                                    let next_hover = hovered_divider_col(&hitboxes_move, window);

                                    state_move.update(cx, |s, cx| {
                                        s.active_drag = None;
                                        s.hovered_col = next_hover;

                                        cx.notify();
                                    });

                                    return;
                                }

                                cx.stop_propagation();

                                let delta = f32::from(event.position.x) - start_x;
                                let min_floor = TABLE_RESIZE_MIN_COL_WIDTH.min(start_width);

                                let next_w = (start_width + delta)
                                    .round()
                                    .clamp(min_floor, TABLE_RESIZE_MAX_COL_WIDTH);

                                if (next_w - last_width).abs() < 1.0 {
                                    return;
                                }

                                let updated = state_move.update(cx, |s, cx| {
                                    let drag = s.active_drag.as_mut()?;

                                    drag.last_width = next_w;

                                    let mut next_widths = drag.base_widths.clone();

                                    if !next_widths.set_column_width(col_idx, next_w) {
                                        return None;
                                    }

                                    if on_resize_move.is_none() {
                                        s.local_widths = Some(next_widths.clone());

                                        cx.notify();
                                    }

                                    Some(next_widths)
                                });

                                if let (Some(handler), Some(next_widths)) =
                                    (&on_resize_move, updated)
                                {
                                    handler(table_key_move.clone(), Some(next_widths), window, cx);
                                }

                                return;
                            }

                            // Do not trigger divider hover churn while another pointer drag
                            // (such as ChatView text selection) is moving across the table.
                            if event.pressed_button.is_some() {
                                return;
                            }

                            let next_hover = hovered_divider_col(&hitboxes_move, window);

                            if state_move.read(cx).hovered_col != next_hover {
                                state_move.update(cx, |s, cx| {
                                    s.hovered_col = next_hover;

                                    cx.notify();
                                });
                            }
                        });
                    }

                    // MouseUp: end active drag.
                    {
                        let hitboxes_up = Rc::clone(&hitboxes);
                        let state_up = state.clone();

                        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                            if phase != DispatchPhase::Bubble
                                || event.button != MouseButton::Left
                                || state_up.read(cx).active_drag.is_none()
                            {
                                return;
                            }

                            cx.stop_propagation();

                            let next_hover = hovered_divider_col(&hitboxes_up, window);

                            state_up.update(cx, |s, cx| {
                                s.active_drag = None;
                                s.hovered_col = next_hover;

                                cx.notify();
                            });
                        });
                    }

                    // MouseExit: clear stale hover highlight when leaving the window.
                    {
                        let state_exit = state;

                        window.on_mouse_event(move |_: &MouseExitEvent, phase, _window, cx| {
                            if phase != DispatchPhase::Bubble {
                                return;
                            }

                            let needs_clear = {
                                let s = state_exit.read(cx);

                                s.active_drag.is_none() && s.hovered_col.is_some()
                            };

                            if needs_clear {
                                state_exit.update(cx, |s, cx| {
                                    s.hovered_col = None;

                                    cx.notify();
                                });
                            }
                        });
                    }
                },
            );

            inner = inner.child(overlay.absolute().inset_0());
        }

        let scroll_selector_key = self.table_key;

        HorizontalScrollArea::new(self.table_id)
            .debug_selector(move || format!("{scroll_selector_key}-scroll"))
            .child(inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_col_widths_snapshot_preserves_compact_columns_and_clamps_resized_column() {
        let mut widths = TableColWidths::from_measured(&[44.0, 325.0, 325.0]);

        assert!(widths.is_valid_for(3));
        assert!(!widths.is_valid_for(4));
        assert_eq!(widths.widths.as_slice(), &[44.0, 325.0, 325.0]);
        assert_eq!(widths.customized.as_slice(), &[false, false, false]);

        assert!(widths.set_column_width(1, 20.0));
        assert_eq!(widths.widths[0], 44.0);
        assert_eq!(widths.widths[1], TABLE_RESIZE_MIN_COL_WIDTH);
        assert!(widths.customized[1]);

        // Dragging a narrower compact column (44px) further left must not widen it to 48px.
        assert!(widths.set_column_width(0, 20.0));
        assert_eq!(widths.widths[0], 44.0);
        assert!(!widths.set_column_width(0, 20.0));

        assert!(!widths.set_column_width(1, TABLE_RESIZE_MIN_COL_WIDTH));

        assert!(widths.set_column_width(1, 2500.0));
        assert_eq!(widths.widths[1], TABLE_RESIZE_MAX_COL_WIDTH);
        assert!(!widths.set_column_width(1, f32::NAN));
        assert!(!widths.set_column_width(99, 200.0));
    }

    #[test]
    fn table_col_widths_reset_column_restores_single_column_or_drops_override() {
        let mut widths = TableColWidths::from_measured(&[50.0, 300.0, 300.0]);

        assert!(widths.set_column_width(0, 120.0));
        assert!(widths.set_column_width(1, 420.0));

        // Resetting one of two customized columns keeps the other column's override.
        let after_col1_reset = widths
            .reset_column(1, 180.0, false)
            .expect("col 0 is still customized");

        assert_eq!(after_col1_reset.widths.as_slice(), &[120.0, 180.0, 300.0]);
        assert_eq!(
            after_col1_reset.customized.as_slice(),
            &[true, false, false]
        );

        // Resetting the last remaining customized column drops the entire override.
        assert!(after_col1_reset.reset_column(0, 50.0, false).is_none());

        // Resetting an uncustomized column or using shift-reset drops the entire override.
        assert!(after_col1_reset.reset_column(1, 180.0, false).is_none());
        assert!(widths.reset_column(0, 50.0, true).is_none());
    }

    #[gpui::test]
    fn standalone_markdown_table_resizes_and_resets_via_keyed_state_fallback(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::collections::HashSet;

        use gpui::{Context, Modifiers, Render, WindowAppearance};

        use crate::markdown::{
            MarkdownBlock, MarkdownPendingRequests, MarkdownRenderContext, parse_markdown_blocks,
            render_markdown_blocks,
        };

        struct StandaloneTableHost {
            blocks: Vec<MarkdownBlock>,
            expanded: HashSet<SharedString>,
        }

        impl Render for StandaloneTableHost {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let mut highlights = Vec::new();
                let mut images = Vec::new();
                let mut mermaid = Vec::new();
                let mut math = Vec::new();

                let mut pending = MarkdownPendingRequests {
                    highlights: &mut highlights,
                    images: &mut images,
                    mermaid: &mut mermaid,
                    math: &mut math,
                };

                let md_ctx = MarkdownRenderContext {
                    row_key: "standalone-q",
                    workspace_root: None,
                    local_media_epoch: 0,
                    allow_local_file_images: true,
                    auto_load_external_images: false,
                    message_image_gallery: None,
                    resolved_markdown_images: None,
                    expanded_code_blocks: &self.expanded,
                    markdown_view_toggles: None,
                    table_col_widths: None,
                    selection: None,
                    stream_fade: None,
                    stable_block_count: self.blocks.len(),
                    on_copy_code: None,
                    on_toggle_code_expand: None,
                    on_toggle_markdown_view: None,
                    on_resize_table_columns: None,
                    on_open_image: None,
                    on_image_context_menu: None,
                    on_open_mermaid: None,
                    on_open_url: None,
                    on_open_file: None,
                    // Inline native WebViews are disabled inside table-cell markdown.
                    html_preview_owner: None,
                    on_html_preview_action: None,
                };

                div().w(px(560.0)).child(render_markdown_blocks(
                    &self.blocks,
                    &md_ctx,
                    &mut pending,
                    cx,
                ))
            }
        }

        cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

        let md = concat!("| Key | Value |\n", "| --- | --- |\n", "| alpha | beta |");
        let blocks = parse_markdown_blocks(md, false);

        let (_view, visual_cx) = cx.add_window_view(|_window, _cx| StandaloneTableHost {
            blocks,
            expanded: HashSet::new(),
        });

        visual_cx.run_until_parked();

        const COL0: &str = "standalone-q-table-0-col-0";

        let initial = visual_cx
            .debug_bounds(COL0)
            .expect("standalone col 0 initial bounds");

        let start = point(initial.right(), initial.center().y);
        let end = point(initial.right() + px(90.0), initial.center().y);

        visual_cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        visual_cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::none());
        visual_cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();

        let resized = visual_cx
            .debug_bounds(COL0)
            .expect("standalone col 0 resized bounds");

        assert!(
            (f32::from(resized.size.width) - (f32::from(initial.size.width) + 90.0)).abs() <= 2.0,
            "standalone keyed-state fallback must resize col 0 by +90px (initial={}, resized={})",
            f32::from(initial.size.width),
            f32::from(resized.size.width)
        );

        let reset_pt = point(resized.right(), resized.center().y);

        visual_cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: reset_pt,
            modifiers: Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });

        visual_cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: reset_pt,
            modifiers: Modifiers::none(),
            click_count: 2,
        });

        visual_cx.run_until_parked();

        let reset = visual_cx
            .debug_bounds(COL0)
            .expect("standalone col 0 reset bounds");

        assert!(
            (f32::from(reset.size.width) - f32::from(initial.size.width)).abs() <= 2.0,
            "double-click must reset standalone keyed-state table back to initial width"
        );
    }
}
