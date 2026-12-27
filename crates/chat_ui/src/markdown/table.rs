//! Interactive column-resizable Markdown table widget and column width state.

use std::cell::RefCell;
use std::mem;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, Context, CursorStyle, DispatchPhase, Div, Entity, FontWeight, Hitbox,
    HitboxBehavior, Hsla, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseExitEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, RenderOnce, SharedString,
    Styled, Window, canvas, div, fill, point, px, size,
};
use nmd_ui::{ActiveTheme, HorizontalScrollArea, StyledExt, Theme, v_flex};
use smallvec::{SmallVec, smallvec};

use crate::markdown::TableAlignment;
use crate::markdown::parser::TABLE_COL_MIN_WIDTH;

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

        next.customized.iter().any(|&flag| flag).then_some(next)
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
    local_widths: Option<TableColWidths>,
}

impl TableResizeState {
    fn valid_widths<'a>(
        &'a self,
        external: Option<&'a TableColWidths>,
        col_count: usize,
    ) -> Option<&'a TableColWidths> {
        external.or_else(|| {
            self.local_widths
                .as_ref()
                .filter(|w| w.is_valid_for(col_count))
        })
    }

    fn finish_drag(&mut self, next_hover: Option<usize>, cx: &mut Context<Self>) {
        self.active_drag = None;
        self.hovered_col = next_hover;
        cx.notify();
    }
}

type ColBoundsSlots = Rc<RefCell<SmallVec<[Bounds<Pixels>; 8]>>>;

struct DividerDragCtx {
    state: Entity<TableResizeState>,
    col_bounds: ColBoundsSlots,
    hitboxes: SmallVec<[(usize, Hitbox); 8]>,
    col_count: usize,
    table_key: SharedString,
    default_widths: SmallVec<[f32; 8]>,
    current_override: Option<TableColWidths>,
    on_resize: Option<TableColResizeHandler>,
}

impl DividerDragCtx {
    fn hovered_col(&self, window: &Window) -> Option<usize> {
        self.hitboxes
            .iter()
            .find(|(_, hb)| hb.is_hovered(window))
            .map(|&(idx, _)| idx)
    }

    fn on_mouse_down(&self, event: &MouseDownEvent, window: &mut Window, cx: &mut App) {
        let Some(col_idx) = self.hovered_col(window) else {
            return;
        };

        window.prevent_default();
        cx.stop_propagation();

        if event.click_count >= 2 {
            let next = self
                .state
                .read(cx)
                .valid_widths(self.current_override.as_ref(), self.col_count)
                .map(|existing| {
                    let default_w = self
                        .default_widths
                        .get(col_idx)
                        .copied()
                        .unwrap_or(TABLE_COL_MIN_WIDTH);
                    existing.reset_column(col_idx, default_w, event.modifiers.shift)
                });

            let Some(next) = next else {
                self.state.update(cx, |s, cx| {
                    if s.active_drag.take().is_some() {
                        cx.notify();
                    }
                });
                return;
            };

            if let Some(handler) = &self.on_resize {
                self.state.update(cx, |s, _| s.active_drag = None);
                handler(self.table_key.clone(), next, window, cx);
            } else {
                self.state.update(cx, |s, cx| {
                    s.active_drag = None;
                    s.local_widths = next;
                    cx.notify();
                });
            }

            return;
        }

        let measured: SmallVec<[f32; 8]> = {
            let slots = self.col_bounds.borrow();

            (0..self.col_count)
                .map(|idx| {
                    let w = slots.get(idx).map_or(0.0, |b| f32::from(b.size.width));

                    if w > 0.5 {
                        w
                    } else {
                        self.default_widths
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

        let base_widths = self
            .state
            .read(cx)
            .valid_widths(self.current_override.as_ref(), self.col_count)
            .cloned()
            .unwrap_or_else(|| TableColWidths::from_measured(&measured));

        self.state.update(cx, |s, cx| {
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
    }

    fn on_mouse_move(&self, event: &MouseMoveEvent, window: &mut Window, cx: &mut App) {
        let drag_snapshot = self
            .state
            .read(cx)
            .active_drag
            .as_ref()
            .map(|d| (d.col_idx, d.start_x, d.start_width, d.last_width));

        if let Some((col_idx, start_x, start_width, last_width)) = drag_snapshot {
            if event.pressed_button != Some(MouseButton::Left) {
                let next_hover = self.hovered_col(window);
                self.state.update(cx, |s, cx| s.finish_drag(next_hover, cx));
                return;
            }

            cx.stop_propagation();
            let min_floor = TABLE_RESIZE_MIN_COL_WIDTH.min(start_width);
            let next_w = (start_width + f32::from(event.position.x) - start_x)
                .round()
                .clamp(min_floor, TABLE_RESIZE_MAX_COL_WIDTH);

            if (next_w - last_width).abs() < 1.0 {
                return;
            }

            let updated = self.state.update(cx, |s, cx| {
                let drag = s.active_drag.as_mut()?;
                drag.last_width = next_w;
                let mut next_widths = drag.base_widths.clone();

                if !next_widths.set_column_width(col_idx, next_w) {
                    return None;
                }
                if self.on_resize.is_none() {
                    s.local_widths = Some(next_widths.clone());
                    cx.notify();
                }

                Some(next_widths)
            });

            if let (Some(handler), Some(next_widths)) = (&self.on_resize, updated) {
                handler(self.table_key.clone(), Some(next_widths), window, cx);
            }

            return;
        }

        if event.pressed_button.is_some() {
            return;
        }

        let next_hover = self.hovered_col(window);

        if self.state.read(cx).hovered_col != next_hover {
            self.state.update(cx, |s, cx| {
                s.hovered_col = next_hover;
                cx.notify();
            });
        }
    }

    fn on_mouse_up(&self, window: &mut Window, cx: &mut App) {
        if self.state.read(cx).active_drag.is_none() {
            return;
        }
        cx.stop_propagation();
        let next_hover = self.hovered_col(window);
        self.state.update(cx, |s, cx| s.finish_drag(next_hover, cx));
    }

    fn on_mouse_exit(&self, cx: &mut App) {
        let needs_clear = {
            let s = self.state.read(cx);
            s.active_drag.is_none() && s.hovered_col.is_some()
        };

        if needs_clear {
            self.state.update(cx, |s, cx| {
                s.hovered_col = None;
                cx.notify();
            });
        }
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

        Self {
            table_id,
            table_key,
            alignments: (0..col_count)
                .map(|c| alignments.get(c).copied().unwrap_or_default())
                .collect(),
            col_min_widths: (0..col_count)
                .map(|c| {
                    col_min_widths_bits
                        .get(c)
                        .map_or(TABLE_COL_MIN_WIDTH, |&b| f32::from_bits(b))
                })
                .collect(),
            header_cells,
            body_rows,
            host_widths,
            on_resize,
        }
    }

    fn populate_row(
        &self,
        mut row_el: Div,
        cells: Vec<AnyElement>,
        active_override: Option<&TableColWidths>,
        layout: TableCellLayout,
        capture_bounds: Option<&ColBoundsSlots>,
        theme: &Theme,
    ) -> Div {
        for (col_idx, cell_content) in cells.into_iter().enumerate() {
            let align = self.alignments.get(col_idx).copied().unwrap_or_default();

            let min_w = self
                .col_min_widths
                .get(col_idx)
                .copied()
                .unwrap_or(TABLE_COL_MIN_WIDTH);

            let custom_w = active_override.and_then(|c| c.widths.get(col_idx).copied());

            let mut cell = v_flex()
                .relative()
                .pad_xy(layout.cell_px, 7.0)
                .text_size(px(layout.font_size))
                .text_color(theme.fg_primary);

            if layout.bold {
                cell = cell.font_weight(FontWeight::SEMIBOLD);
            }

            cell = if let Some(cw) = custom_w {
                if col_idx + 1 < layout.col_count {
                    cell.flex_shrink_0().w(px(cw)).min_w_0().overflow_hidden()
                } else {
                    cell.flex_1().min_w(px(cw)).overflow_hidden()
                }
            } else if layout.any_wide_col && min_w <= TABLE_COMPACT_COL_THRESHOLD {
                cell.flex_shrink_0().w(px(min_w))
            } else {
                cell.flex_1().min_w(px(min_w))
            };

            if col_idx > 0 {
                cell = cell.border_l_1().border_color(theme.border_subtle);
            }

            cell = match align {
                TableAlignment::Left => cell.items_start().text_left(),
                TableAlignment::Center => cell.items_center().text_center(),
                TableAlignment::Right => cell.items_end().text_right(),
            }
            .child(cell_content);

            if let Some(bounds_ref) = capture_bounds {
                let col_debug_key = self.table_key.clone();
                let bounds_ref = Rc::clone(bounds_ref);

                cell = cell
                    .debug_selector(move || format!("{col_debug_key}-col-{col_idx}"))
                    .child(
                        canvas(
                            move |bounds, _window, _cx| {
                                if let Some(slot) = bounds_ref.borrow_mut().get_mut(col_idx) {
                                    *slot = bounds;
                                }
                            },
                            |_bounds, _state, _window, _cx| {},
                        )
                        .absolute()
                        .inset_0(),
                    );
            }

            row_el = row_el.child(cell);
        }

        row_el
    }
}

impl RenderOnce for ResizableMarkdownTable {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let col_count = self.col_min_widths.len();
        let resizable = col_count >= 2;
        let cell_px = if col_count >= 5 { 8.0 } else { 10.0 };
        let any_wide_col = self
            .col_min_widths
            .iter()
            .any(|&w| w > TABLE_COMPACT_COL_THRESHOLD);

        let resize_state = resizable.then(|| {
            window.use_keyed_state((self.table_key.clone(), 1usize), cx, |_, _| {
                TableResizeState::default()
            })
        });

        let active_override: Option<TableColWidths> = self
            .host_widths
            .take()
            .filter(|w| w.is_valid_for(col_count))
            .or_else(|| {
                resize_state
                    .as_ref()
                    .and_then(|s| s.read(cx).local_widths.clone())
                    .filter(|w| w.is_valid_for(col_count))
            });

        let theme = cx.theme();

        let total_min_w: f32 = active_override
            .as_ref()
            .map_or(&self.col_min_widths[..], |c| c.widths.as_slice())
            .iter()
            .copied()
            .sum();

        let header_layout = TableCellLayout {
            col_count,
            any_wide_col,
            cell_px,
            font_size: 12.5,
            bold: true,
        };

        let body_layout = TableCellLayout {
            font_size: 13.0,
            bold: false,
            ..header_layout
        };

        let captured_col_bounds: Option<ColBoundsSlots> =
            resizable.then(|| Rc::new(RefCell::new(smallvec![Bounds::default(); col_count])));
        let capture_from_header = !self.header_cells.is_empty();
        let header_cells = mem::take(&mut self.header_cells);
        let body_rows = mem::take(&mut self.body_rows);
        let mut inner = v_flex().relative().w_full().min_w(px(total_min_w));

        if !header_cells.is_empty() {
            let header_row = div()
                .flex()
                .w_full()
                .bg(theme.bg_code)
                .border_b_1()
                .border_color(theme.border_subtle);

            inner = inner.child(self.populate_row(
                header_row,
                header_cells,
                active_override.as_ref(),
                header_layout,
                captured_col_bounds.as_ref(),
                theme,
            ));
        }

        for (row_idx, row_cells) in body_rows.into_iter().enumerate() {
            let mut row_el = div().flex().w_full();

            if row_idx > 0 {
                row_el = row_el.border_t_1().border_color(theme.border_subtle);
            }
            if row_idx % 2 == 1 {
                row_el = row_el.bg(theme.bg_control.opacity(0.35));
            }

            let capture = (!capture_from_header && row_idx == 0)
                .then_some(captured_col_bounds.as_ref())
                .flatten();

            inner = inner.child(self.populate_row(
                row_el,
                row_cells,
                active_override.as_ref(),
                body_layout,
                capture,
                theme,
            ));
        }

        if let (Some(state), Some(col_bounds_ref)) = (resize_state, captured_col_bounds) {
            let (hovered_col, dragging_col) = {
                let s = state.read(cx);
                (s.hovered_col, s.active_drag.as_ref().map(|d| d.col_idx))
            };

            let hover_color: Hsla = theme.border_strong;
            let drag_color: Hsla = theme.accent;
            let table_key = self.table_key.clone();
            let default_widths = self.col_min_widths;
            let on_resize = self.on_resize;
            let bounds_prepaint = Rc::clone(&col_bounds_ref);

            inner = inner.child(
                canvas(
                    move |inner_bounds, window, _cx| {
                        let slots = bounds_prepaint.borrow();
                        let mut dividers: SmallVec<[(usize, Pixels, Hitbox); 8]> = SmallVec::new();

                        if inner_bounds.size.height <= px(0.0) {
                            return dividers;
                        }

                        for col_idx in 0..col_count.saturating_sub(1) {
                            let Some(cb) = slots.get(col_idx).copied() else {
                                continue;
                            };
                            if cb.size.width <= px(0.0) {
                                continue;
                            }

                            let x = cb.right();

                            let strip = Bounds::new(
                                point(x - px(DIVIDER_HIT_HALF_WIDTH_PX), inner_bounds.top()),
                                size(
                                    px(DIVIDER_HIT_HALF_WIDTH_PX * 2.0),
                                    inner_bounds.size.height,
                                ),
                            );

                            dividers.push((
                                col_idx,
                                x,
                                window.insert_hitbox(strip, HitboxBehavior::Normal),
                            ));
                        }

                        dividers
                    },
                    move |inner_bounds, dividers, window, _cx| {
                        if dividers.is_empty() {
                            return;
                        }

                        for &(col_idx, x, ref hb) in &dividers {
                            window.set_cursor_style(CursorStyle::ResizeLeftRight, hb);

                            let color = if dragging_col == Some(col_idx) {
                                Some(drag_color)
                            } else if dragging_col.is_none() && hovered_col == Some(col_idx) {
                                Some(hover_color)
                            } else {
                                None
                            };

                            if let Some(color) = color {
                                let line_bounds = Bounds::new(
                                    point(
                                        x - px(DIVIDER_LINE_WIDTH_PX * 0.5 - 0.5),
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

                        let drag_ctx = Rc::new(DividerDragCtx {
                            state,
                            col_bounds: col_bounds_ref,
                            hitboxes: dividers.into_iter().map(|(c, _, hb)| (c, hb)).collect(),
                            col_count,
                            table_key,
                            default_widths,
                            current_override: active_override,
                            on_resize,
                        });

                        let d_down = Rc::clone(&drag_ctx);

                        window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                            if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left {
                                d_down.on_mouse_down(ev, window, cx);
                            }
                        });

                        let d_move = Rc::clone(&drag_ctx);

                        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                            if phase == DispatchPhase::Bubble {
                                d_move.on_mouse_move(ev, window, cx);
                            }
                        });

                        let d_up = Rc::clone(&drag_ctx);

                        window.on_mouse_event(move |ev: &MouseUpEvent, phase, window, cx| {
                            if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left {
                                d_up.on_mouse_up(window, cx);
                            }
                        });

                        window.on_mouse_event(move |_: &MouseExitEvent, phase, _window, cx| {
                            if phase == DispatchPhase::Bubble {
                                drag_ctx.on_mouse_exit(cx);
                            }
                        });
                    },
                )
                .absolute()
                .inset_0(),
            );
        }

        let scroll_selector_key = self.table_key;

        HorizontalScrollArea::new(self.table_id)
            .debug_selector(move || format!("{scroll_selector_key}-scroll"))
            .child(inner)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gpui::{Context, Modifiers, Render, TestAppContext, WindowAppearance};

    use super::*;
    use crate::markdown::{
        MarkdownBlock, MarkdownPendingRequests, MarkdownRenderContext, parse_markdown_blocks,
        render_markdown_blocks,
    };

    #[test]
    fn table_col_widths_snapshot_preserves_compact_columns_and_clamps_resized_column() {
        let mut widths = TableColWidths::from_measured(&[44.0, 325.0, 325.0]);
        assert!(widths.is_valid_for(3) && !widths.is_valid_for(4));
        assert_eq!(widths.widths.as_slice(), &[44.0, 325.0, 325.0]);
        assert_eq!(widths.customized.as_slice(), &[false, false, false]);

        assert!(widths.set_column_width(1, 20.0));
        assert_eq!(widths.widths[0], 44.0);
        assert_eq!(widths.widths[1], TABLE_RESIZE_MIN_COL_WIDTH);
        assert!(widths.customized[1]);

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
        assert!(widths.set_column_width(0, 120.0) && widths.set_column_width(1, 420.0));

        let after = widths
            .reset_column(1, 180.0, false)
            .expect("col 0 is still customized");
        assert_eq!(after.widths.as_slice(), &[120.0, 180.0, 300.0]);
        assert_eq!(after.customized.as_slice(), &[true, false, false]);
        assert!(after.reset_column(0, 50.0, false).is_none());
        assert!(after.reset_column(1, 180.0, false).is_none());
        assert!(widths.reset_column(0, 50.0, true).is_none());
    }

    #[gpui::test]
    fn standalone_markdown_table_resizes_and_resets_via_keyed_state_fallback(
        cx: &mut TestAppContext,
    ) {
        struct StandaloneTableHost {
            blocks: Vec<MarkdownBlock>,
            expanded: HashSet<SharedString>,
        }

        impl Render for StandaloneTableHost {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let (mut highlights, mut images, mut mermaid, mut math) =
                    (Vec::new(), Vec::new(), Vec::new(), Vec::new());

                let mut pending = MarkdownPendingRequests {
                    highlights: &mut highlights,
                    images: &mut images,
                    mermaid: &mut mermaid,
                    math: &mut math,
                };

                let md_ctx = MarkdownRenderContext::test_empty(
                    "standalone-q",
                    &self.expanded,
                    self.blocks.len(),
                );

                div().w(px(560.0)).child(render_markdown_blocks(
                    &self.blocks,
                    &md_ctx,
                    &mut pending,
                    cx,
                ))
            }
        }

        cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));
        let blocks =
            parse_markdown_blocks("| Key | Value |\n| --- | --- |\n| alpha | beta |", false);
        let (_view, visual_cx) = cx.add_window_view(|_window, _cx| StandaloneTableHost {
            blocks,
            expanded: HashSet::new(),
        });
        visual_cx.run_until_parked();

        const COL0: &str = "standalone-q-table-0-col-0";

        let initial = visual_cx.debug_bounds(COL0).expect("initial bounds");
        let start = point(initial.right(), initial.center().y);
        let end = point(initial.right() + px(90.0), initial.center().y);
        visual_cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        visual_cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::none());
        visual_cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();

        let resized = visual_cx.debug_bounds(COL0).expect("resized bounds");
        assert!(
            (f32::from(resized.size.width) - (f32::from(initial.size.width) + 90.0)).abs() <= 2.0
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

        let reset = visual_cx.debug_bounds(COL0).expect("reset bounds");
        assert!((f32::from(reset.size.width) - f32::from(initial.size.width)).abs() <= 2.0);
    }
}
