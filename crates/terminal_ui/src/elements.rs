use std::cell::RefCell;
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Bounds, ContentMask, DispatchPhase, Element, ElementId, ElementInputHandler,
    Entity, FocusHandle, GlobalElementId, InspectorElementId, IntoElement, LayoutId, ListState,
    Pixels, ScrollDelta, ScrollEvent, SharedString, Style, Styled, TextRun, Window, fill, list, px,
    relative,
};
use nmt_terminal::{
    BlockEntry, BlockReader, MouseAction, MouseButton, MouseEventInput, PtySize, PublishedFrame,
    Rgb, SearchMatch, SearchMatchLocation, SelectionRange, TerminalModifiers, TerminalSession,
};

use crate::block_list::{
    BlockChrome, ITEM_PAD_ROWS, block_item_px, format_block_header, frozen_item_accent,
    live_item_px, visible_rows,
};
use crate::config::{TerminalConfig, TerminalTheme, rgb_to_hsla};
use crate::controller::PaneController;
use crate::display_line::{DisplayLine, ShapedLineCache, build_display_line};
use crate::frame_cache::TerminalFrameCache;
use crate::graphics::{FrozenImageCache, GenerationStore, ReleaseQueue};
use crate::paint::{
    KittyZLayer, RowPaintParams, paint_block_chrome_foreground, paint_block_separators,
    paint_cursor, paint_frozen_block_images, paint_live_kitty_layer, paint_row_backgrounds,
    paint_row_foreground, paint_virtual_placeholders_for_row,
};
use crate::pane::TerminalPane;
use crate::viewport::{
    CellMetrics, FrozenHitMap, FrozenHitRow, HoveredLink, TERMINAL_PADDING_X, TERMINAL_PADDING_Y,
    ViewportMode, bottom_slack, terminal_font, used_live_rows,
};

/// Mutable rendering caches shared across elements within a single `TerminalPane`
/// via `Rc<RefCell<_>>` so prepaint/paint update hit maps and line caches without
/// triggering recursive GPUI entity updates.
pub struct TerminalRenderState {
    pub frame_cache: TerminalFrameCache,
    pub shaped_cache: ShapedLineCache,
    pub frozen_images: FrozenImageCache,
    pub hit_map: FrozenHitMap,
    pub last_pty_size: Option<PtySize>,
    pub last_cell: CellMetrics,
    font_key: Option<(SharedString, u32, u32)>,
    theme_key: Option<(Rgb, Rgb)>,
}

impl TerminalRenderState {
    pub fn new(release: ReleaseQueue) -> Self {
        Self {
            frame_cache: TerminalFrameCache::default(),
            shaped_cache: ShapedLineCache::default(),
            frozen_images: FrozenImageCache::new(release),
            hit_map: FrozenHitMap::default(),
            last_pty_size: None,
            last_cell: CellMetrics::default(),
            font_key: None,
            theme_key: None,
        }
    }

    /// Re-measures font cell metrics only when family, size, or line-height changes.
    pub fn sync_font_and_theme(
        &mut self,
        config: &TerminalConfig,
        theme: &TerminalTheme,
        window: &mut Window,
    ) -> CellMetrics {
        let next_font = (
            config.font_family.clone(),
            config.font_size.to_bits(),
            config.line_height.to_bits(),
        );

        if self.font_key.as_ref() != Some(&next_font) {
            self.last_cell = CellMetrics::measure(config, window);

            self.shaped_cache.invalidate_font();

            self.font_key = Some(next_font);
        }

        let next_theme = (theme.palette.background, theme.palette.foreground);

        if self.theme_key != Some(next_theme) {
            self.frame_cache.invalidate_theme();

            self.theme_key = Some(next_theme);
        }

        self.last_cell
    }
}

/// Immutable per-frame visual snapshot passed into `TerminalGridElement` and `BlockListElement`.
#[derive(Clone)]
pub struct TerminalPaintInput {
    pub pane: Entity<TerminalPane>,
    pub focus_handle: FocusHandle,
    pub session: TerminalSession,
    pub frame: Arc<PublishedFrame>,
    pub config: TerminalConfig,
    pub theme: TerminalTheme,
    pub focused: bool,
    pub selection: Option<SelectionRange>,
    pub hovered_link: Option<HoveredLink>,
    pub search_matches: Arc<[SearchMatch]>,
    pub active_match_index: Option<usize>,
    pub render_state: Rc<RefCell<TerminalRenderState>>,
    pub generations: Rc<RefCell<GenerationStore>>,
}

/// Classic full-grid terminal canvas used for alternate-screen apps and non-block mode,
/// supporting Warp bottom-anchored prompt positioning via `bottom_slack`.
pub struct TerminalGridElement {
    input: TerminalPaintInput,
}

impl TerminalGridElement {
    pub fn new(input: TerminalPaintInput) -> Self {
        Self { input }
    }
}

impl Element for TerminalGridElement {
    type RequestLayoutState = ();

    type PrepaintState = (CellMetrics, f32);

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();

        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();

        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let mut state = self.input.render_state.borrow_mut();

        let cell = state.sync_font_and_theme(&self.input.config, &self.input.theme, window);

        let pty_size =
            cell.grid_size_for_bounds(f32::from(bounds.size.width), f32::from(bounds.size.height));

        if state.last_pty_size != Some(pty_size) {
            state.last_pty_size = Some(pty_size);

            self.input.session.resize(pty_size);
        }

        state
            .hit_map
            .reset_for_frame(bounds, cell, ViewportMode::ClassicGrid);

        let frame = &self.input.frame;
        let has_scrollback = frame.scrollbar.total > frame.scrollbar.len;
        let used = used_live_rows(frame);

        let slack = if frame.alt_screen {
            0.0
        } else {
            bottom_slack(
                self.input.config.prompt_position,
                has_scrollback,
                usize::from(frame.rows),
                used,
                cell.height_px,
                state.hit_map.content_height,
            )
        };

        let live_origin_y = state.hit_map.content_top + slack;

        state.hit_map.live_origin_y = live_origin_y;

        for row_idx in 0..frame.rows_data.len() {
            let y_top = live_origin_y + row_idx as f32 * cell.height_px;

            state.hit_map.push_row(FrozenHitRow {
                unified_line: row_idx,
                block_id: None,
                local_row: row_idx,
                y_top,
                y_bottom: y_top + cell.height_px,
                cols: frame.cols,
            });
        }

        (cell, live_origin_y)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (cell, live_origin_y) = *prepaint;
        let frame = &self.input.frame;
        let theme = &self.input.theme;
        let origin_x = f32::from(bounds.left()) + TERMINAL_PADDING_X;

        // Fill terminal viewport background.
        let canvas_bg = frame
            .colors
            .bg_override
            .map_or(theme.background, |color| rgb_to_hsla(color, 1.0));

        window.paint_quad(fill(bounds, canvas_bg));

        let mut state = self.input.render_state.borrow_mut();

        let state_ref = &mut *state;

        let display_lines: Vec<DisplayLine> = state_ref
            .frame_cache
            .sync_frame(frame, theme, self.input.focused)
            .to_vec();

        let base_run = base_text_run(&self.input.config, theme);
        let font_size = px(cell.font_size_px);
        let generations = self.input.generations.borrow();

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            // Layer 1: Kitty images below backgrounds.
            paint_live_kitty_layer(
                &frame.placements,
                KittyZLayer::BelowBackground,
                &generations,
                origin_x,
                live_origin_y,
                cell.width_px,
                cell.height_px,
                bounds,
                window,
            );

            // Layer 2: Batched cell backgrounds, selection, and search highlights.
            for (row_idx, line) in display_lines.iter().enumerate() {
                let row_matches = collect_live_row_matches(
                    &self.input.search_matches,
                    self.input.active_match_index,
                    row_idx,
                );

                let params = RowPaintParams {
                    origin_x,
                    origin_y: live_origin_y + row_idx as f32 * cell.height_px,
                    cell_w: cell.width_px,
                    cell_h: cell.height_px,
                    font_size,
                    cols: frame.cols,
                    unified_line: row_idx,
                    base_run: &base_run,
                    theme,
                    selection: self.input.selection,
                    hovered_link: self.input.hovered_link.as_ref(),
                    search_matches: &row_matches,
                };

                paint_row_backgrounds(line, &params, window);
            }

            // Layer 3: Kitty images below text.
            paint_live_kitty_layer(
                &frame.placements,
                KittyZLayer::BelowText,
                &generations,
                origin_x,
                live_origin_y,
                cell.width_px,
                cell.height_px,
                bounds,
                window,
            );

            // Layer 4: Shaped text, procedural vector glyphs, SGR decorations, virtual images.
            for (row_idx, line) in display_lines.iter().enumerate() {
                let row_matches = collect_live_row_matches(
                    &self.input.search_matches,
                    self.input.active_match_index,
                    row_idx,
                );

                let params = RowPaintParams {
                    origin_x,
                    origin_y: live_origin_y + row_idx as f32 * cell.height_px,
                    cell_w: cell.width_px,
                    cell_h: cell.height_px,
                    font_size,
                    cols: frame.cols,
                    unified_line: row_idx,
                    base_run: &base_run,
                    theme,
                    selection: self.input.selection,
                    hovered_link: self.input.hovered_link.as_ref(),
                    search_matches: &row_matches,
                };

                paint_row_foreground(line, &mut state_ref.shaped_cache, &params, window, cx);

                if let Some(raw_row) = frame.row(row_idx) {
                    paint_virtual_placeholders_for_row(
                        raw_row,
                        &frame.placements,
                        &generations,
                        origin_x,
                        live_origin_y,
                        cell.width_px,
                        cell.height_px,
                        row_idx,
                        bounds,
                        window,
                    );
                }
            }

            // Layer 5: Cursor.
            let cursor_occupied = frame
                .row(frame.cursor.row as usize)
                .is_some_and(|row| row.cells.iter().any(|c| c.col == frame.cursor.col));

            let cursor_color = frame
                .colors
                .cursor
                .map_or(theme.cursor, |c| rgb_to_hsla(c, 1.0));

            paint_cursor(
                &frame.cursor,
                origin_x,
                live_origin_y,
                cell.width_px,
                cell.height_px,
                cursor_color,
                self.input.focused,
                cursor_occupied,
                window,
            );

            // Layer 6: Kitty images above text.
            paint_live_kitty_layer(
                &frame.placements,
                KittyZLayer::AboveText,
                &generations,
                origin_x,
                live_origin_y,
                cell.width_px,
                cell.height_px,
                bounds,
                window,
            );
        });

        drop(generations);
        drop(state);

        // Register native IME handler spanning the terminal canvas.
        window.handle_input(
            &self.input.focus_handle,
            ElementInputHandler::new(bounds, self.input.pane.clone()),
            cx,
        );
    }
}

/// Snapshot of frozen blocks shared by `BlockListElement` and its visible items for one frame.
struct BlockListFrameSnapshot {
    entries: Vec<BlockEntry>,
    line_offsets: Vec<usize>,
    frozen_total_rows: usize,
    live_rows: usize,
    has_active_command: bool,
    block_reader: BlockReader,
}

/// Command-block list canvas backed by GPUI's `ListState` (`FollowMode::Tail`).
/// Separators paint before the list; left 4px accents and right-aligned block headers
/// paint after the list outside the item mask; every visible item writes its hit rows
/// directly into the shared per-frame `FrozenHitMap`.
pub struct BlockListElement {
    input: TerminalPaintInput,
    list_element: AnyElement,
    snapshot: Rc<BlockListFrameSnapshot>,
}

impl BlockListElement {
    pub fn new(
        input: TerminalPaintInput,
        list_state: ListState,
        entries: Vec<BlockEntry>,
        has_active_command: bool,
    ) -> Self {
        let mut line_offsets = Vec::with_capacity(entries.len());
        let mut acc = 0usize;

        for entry in &entries {
            line_offsets.push(acc);

            acc += entry.rows;
        }

        let live_rows = live_rows_for_block_list(&input.frame);
        let block_reader = input.session.block_reader().clone();

        let snapshot = Rc::new(BlockListFrameSnapshot {
            entries,
            line_offsets,
            frozen_total_rows: acc,
            live_rows,
            has_active_command,
            block_reader,
        });

        let item_input = input.clone();
        let item_snapshot = Rc::clone(&snapshot);

        let list_el = list(list_state, move |item_ix, _window, _cx| {
            BlockListItemElement {
                item_ix,
                input: item_input.clone(),
                snapshot: Rc::clone(&item_snapshot),
            }
            .into_any_element()
        })
        .size_full()
        .into_any_element();

        Self {
            input,
            list_element: list_el,
            snapshot,
        }
    }
}

impl Element for BlockListElement {
    type RequestLayoutState = ();

    type PrepaintState = CellMetrics;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();

        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();

        let child_id = self.list_element.request_layout(window, cx);
        let layout_id = window.request_layout(style, [child_id], cx);

        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let cell = {
            let mut state = self.input.render_state.borrow_mut();

            let prev_cell = state.last_cell;
            let measured = state.sync_font_and_theme(&self.input.config, &self.input.theme, window);

            let pty_size = measured
                .grid_size_for_bounds(f32::from(bounds.size.width), f32::from(bounds.size.height));

            if state.last_pty_size != Some(pty_size) {
                state.last_pty_size = Some(pty_size);

                self.input.session.resize(pty_size);
            }

            if (measured.height_px - prev_cell.height_px).abs() > 0.1 {
                window.refresh();
            }

            state
                .hit_map
                .reset_for_frame(bounds, measured, ViewportMode::BlockList);

            measured
        };

        // Prepaint visible list items; each item records its hit rows and chrome in `hit_map`.
        self.list_element.prepaint(window, cx);

        cell
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = &self.input.theme;

        let canvas_bg = self
            .input
            .frame
            .colors
            .bg_override
            .map_or(theme.background, |color| rgb_to_hsla(color, 1.0));

        window.paint_quad(fill(bounds, canvas_bg));

        let chrome_snapshot: Vec<BlockChrome> =
            self.input.render_state.borrow().hit_map.chrome.clone();

        // 1. Paint full-width 1px separators before the masked list.
        paint_block_separators(&chrome_snapshot, bounds, theme, window);

        // Forward wheel events before List consumes them so mouse-tracking apps receive wheel buttons.
        let session = self.input.session.clone();
        let frame = Arc::clone(&self.input.frame);
        let render_state = Rc::clone(&self.input.render_state);

        window.on_mouse_event(move |event: &ScrollEvent, phase, _window, cx| {
            if phase != DispatchPhase::Capture || !bounds.contains(&event.position) {
                return;
            }

            if !PaneController::should_report_mouse(frame.modes, event.modifiers.shift) {
                return;
            }

            let state = render_state.borrow();
            let cell = state.last_cell;

            let Some((col, row)) =
                state
                    .hit_map
                    .hit_test_live_cell(event.position, frame.cols, frame.rows)
            else {
                return;
            };

            let delta_lines = match event.delta {
                ScrollDelta::Lines(delta) => delta.y,
                ScrollDelta::Pixels(delta) => f32::from(delta.y) / cell.height_px.max(1.0),
            };

            let steps = (delta_lines.abs().round() as usize).clamp(1, 5);

            let button = if delta_lines >= 0.0 {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };

            for _ in 0..steps {
                session.send_mouse(MouseEventInput {
                    action: MouseAction::Press,
                    button: Some(button),
                    modifiers: TerminalModifiers::empty(),
                    col,
                    row,
                    cols: frame.cols,
                    rows: frame.rows,
                    cell_width: cell.width_px.round().max(1.0) as u16,
                    cell_height: cell.height_px.round().max(1.0) as u16,
                });
            }

            cx.stop_propagation();
        });

        // 2. Paint masked list items.
        self.list_element.paint(window, cx);

        // 3. Paint full-width 4px status accent bars and top-right block headers outside list clip.
        let font = terminal_font(&self.input.config);

        paint_block_chrome_foreground(&chrome_snapshot, bounds, theme, &font, window, cx);

        // Keep `snapshot` alive for the full frame lifetime.
        let _ = &self.snapshot;

        // 4. Register native IME input handler.
        window.handle_input(
            &self.input.focus_handle,
            ElementInputHandler::new(bounds, self.input.pane.clone()),
            cx,
        );
    }
}

/// One row-paginated item inside `BlockListElement` (either a frozen command block or the live item).
struct BlockListItemElement {
    item_ix: usize,
    input: TerminalPaintInput,
    snapshot: Rc<BlockListFrameSnapshot>,
}

struct BlockItemPrepaint {
    is_live: bool,
    cell: CellMetrics,
    visible_row_range: Range<usize>,
    content_top: f32,
    unified_line_start: usize,
}

impl Element for BlockListItemElement {
    type RequestLayoutState = ();

    type PrepaintState = BlockItemPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let cell_h = self.input.render_state.borrow().last_cell.height_px;
        let is_live = self.item_ix >= self.snapshot.entries.len();

        let height_px = if is_live {
            live_item_px(self.snapshot.live_rows, cell_h)
        } else {
            block_item_px(self.snapshot.entries[self.item_ix].rows, cell_h)
        };

        let mut style = Style::default();

        style.size.width = relative(1.0).into();
        style.size.height = px(height_px).into();

        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let mut state = self.input.render_state.borrow_mut();

        let cell = state.last_cell;
        let pad_px = ITEM_PAD_ROWS * cell.height_px;
        let bounds_top = f32::from(bounds.top());
        let bounds_bottom = f32::from(bounds.bottom());
        let content_top = bounds_top + pad_px;

        let pane_top = state
            .hit_map
            .pane_bounds
            .map_or(bounds_top, |b| f32::from(b.top()));

        let pane_height = state
            .hit_map
            .pane_bounds
            .map_or(f32::from(bounds.size.height), |b| f32::from(b.size.height));

        let item_top_in_vp = bounds_top - pane_top;

        let is_live = self.item_ix >= self.snapshot.entries.len();

        if is_live {
            let total_rows = self.snapshot.live_rows;
            let row_range = visible_rows(total_rows, item_top_in_vp, pane_height, cell.height_px);
            let unified_start = self.snapshot.frozen_total_rows;

            state.hit_map.live_origin_y = content_top;

            for local_row in row_range.clone() {
                let y_top = content_top + local_row as f32 * cell.height_px;

                state.hit_map.push_row(FrozenHitRow {
                    unified_line: unified_start + local_row,
                    block_id: None,
                    local_row,
                    y_top,
                    y_bottom: y_top + cell.height_px,
                    cols: self.input.frame.cols,
                });
            }

            let live_accent = if self.snapshot.has_active_command {
                self.input.theme.block_running
            } else {
                self.input.theme.block_input
            };

            state.hit_map.push_chrome(BlockChrome {
                block_id: None,
                item_ix: self.item_ix,
                top: bounds_top,
                bottom: bounds_bottom,
                header_y: bounds_top + 4.0,
                accent: live_accent,
                header: None,
            });

            BlockItemPrepaint {
                is_live: true,
                cell,
                visible_row_range: row_range,
                content_top,
                unified_line_start: unified_start,
            }
        } else {
            let entry = &self.snapshot.entries[self.item_ix];
            let row_range = visible_rows(entry.rows, item_top_in_vp, pane_height, cell.height_px);
            let unified_start = self.snapshot.line_offsets[self.item_ix];

            for local_row in row_range.clone() {
                let y_top = content_top + local_row as f32 * cell.height_px;

                state.hit_map.push_row(FrozenHitRow {
                    unified_line: unified_start + local_row,
                    block_id: Some(entry.handle.id),
                    local_row,
                    y_top,
                    y_bottom: y_top + cell.height_px,
                    cols: self.input.frame.cols,
                });
            }

            state.hit_map.push_chrome(BlockChrome {
                block_id: Some(entry.handle.id),
                item_ix: self.item_ix,
                top: bounds_top,
                bottom: bounds_bottom,
                header_y: bounds_top + 4.0,
                accent: frozen_item_accent(&entry.meta, &self.input.theme),
                header: format_block_header(entry),
            });

            BlockItemPrepaint {
                is_live: false,
                cell,
                visible_row_range: row_range,
                content_top,
                unified_line_start: unified_start,
            }
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let cell = prepaint.cell;
        let origin_x = f32::from(bounds.left()) + TERMINAL_PADDING_X;
        let theme = &self.input.theme;
        let base_run = base_text_run(&self.input.config, theme);
        let font_size = px(cell.font_size_px);

        let mut state = self.input.render_state.borrow_mut();

        let state_ref = &mut *state;
        let viewport_bounds = state_ref.hit_map.pane_bounds.unwrap_or(bounds);

        if prepaint.is_live {
            let frame = &self.input.frame;

            let display_lines: Vec<DisplayLine> = state_ref
                .frame_cache
                .sync_frame(frame, theme, self.input.focused)
                .to_vec();

            let generations = self.input.generations.borrow();

            paint_live_kitty_layer(
                &frame.placements,
                KittyZLayer::BelowBackground,
                &generations,
                origin_x,
                prepaint.content_top,
                cell.width_px,
                cell.height_px,
                viewport_bounds,
                window,
            );

            for local_row in prepaint.visible_row_range.clone() {
                let Some(line) = display_lines.get(local_row) else {
                    continue;
                };

                let row_matches = collect_live_row_matches(
                    &self.input.search_matches,
                    self.input.active_match_index,
                    local_row,
                );

                let params = RowPaintParams {
                    origin_x,
                    origin_y: prepaint.content_top + local_row as f32 * cell.height_px,
                    cell_w: cell.width_px,
                    cell_h: cell.height_px,
                    font_size,
                    cols: frame.cols,
                    unified_line: prepaint.unified_line_start + local_row,
                    base_run: &base_run,
                    theme,
                    selection: self.input.selection,
                    hovered_link: self.input.hovered_link.as_ref(),
                    search_matches: &row_matches,
                };

                paint_row_backgrounds(line, &params, window);
            }

            paint_live_kitty_layer(
                &frame.placements,
                KittyZLayer::BelowText,
                &generations,
                origin_x,
                prepaint.content_top,
                cell.width_px,
                cell.height_px,
                viewport_bounds,
                window,
            );

            for local_row in prepaint.visible_row_range.clone() {
                let Some(line) = display_lines.get(local_row) else {
                    continue;
                };

                let row_matches = collect_live_row_matches(
                    &self.input.search_matches,
                    self.input.active_match_index,
                    local_row,
                );

                let params = RowPaintParams {
                    origin_x,
                    origin_y: prepaint.content_top + local_row as f32 * cell.height_px,
                    cell_w: cell.width_px,
                    cell_h: cell.height_px,
                    font_size,
                    cols: frame.cols,
                    unified_line: prepaint.unified_line_start + local_row,
                    base_run: &base_run,
                    theme,
                    selection: self.input.selection,
                    hovered_link: self.input.hovered_link.as_ref(),
                    search_matches: &row_matches,
                };

                paint_row_foreground(line, &mut state_ref.shaped_cache, &params, window, cx);

                if let Some(raw_row) = frame.row(local_row) {
                    paint_virtual_placeholders_for_row(
                        raw_row,
                        &frame.placements,
                        &generations,
                        origin_x,
                        prepaint.content_top,
                        cell.width_px,
                        cell.height_px,
                        local_row,
                        viewport_bounds,
                        window,
                    );
                }
            }

            let cursor_occupied = frame
                .row(frame.cursor.row as usize)
                .is_some_and(|row| row.cells.iter().any(|c| c.col == frame.cursor.col));

            let cursor_color = frame
                .colors
                .cursor
                .map_or(theme.cursor, |c| rgb_to_hsla(c, 1.0));

            paint_cursor(
                &frame.cursor,
                origin_x,
                prepaint.content_top,
                cell.width_px,
                cell.height_px,
                cursor_color,
                self.input.focused,
                cursor_occupied,
                window,
            );

            paint_live_kitty_layer(
                &frame.placements,
                KittyZLayer::AboveText,
                &generations,
                origin_x,
                prepaint.content_top,
                cell.width_px,
                cell.height_px,
                viewport_bounds,
                window,
            );
        } else {
            let entry = &self.snapshot.entries[self.item_ix];

            let Some(block_ref) = self.snapshot.block_reader.acquire(entry.handle) else {
                return;
            };

            let palette = self.snapshot.block_reader.palette();
            let cols = block_ref.cols();
            let default_fg = self.input.frame.colors.fg;
            let default_bg = self.input.frame.colors.bg;

            // Paint visible rows read directly from the lock-free frozen BlockRef.
            let mut built_rows: Vec<(usize, DisplayLine)> =
                Vec::with_capacity(prepaint.visible_row_range.len());

            for local_row in prepaint.visible_row_range.clone() {
                if let Ok(Some(snapshot_row)) = block_ref.read_row(local_row, &palette) {
                    let display = build_display_line(
                        &snapshot_row,
                        cols,
                        default_fg,
                        default_bg,
                        None,
                        (default_bg, default_fg),
                    );

                    built_rows.push((local_row, display));
                }
            }

            drop(block_ref);

            for (local_row, line) in &built_rows {
                let row_matches = collect_frozen_row_matches(
                    &self.input.search_matches,
                    self.input.active_match_index,
                    entry.handle.id,
                    *local_row,
                );

                let params = RowPaintParams {
                    origin_x,
                    origin_y: prepaint.content_top + *local_row as f32 * cell.height_px,
                    cell_w: cell.width_px,
                    cell_h: cell.height_px,
                    font_size,
                    cols,
                    unified_line: prepaint.unified_line_start + *local_row,
                    base_run: &base_run,
                    theme,
                    selection: self.input.selection,
                    hovered_link: self.input.hovered_link.as_ref(),
                    search_matches: &row_matches,
                };

                paint_row_backgrounds(line, &params, window);
            }

            for (local_row, line) in &built_rows {
                let row_matches = collect_frozen_row_matches(
                    &self.input.search_matches,
                    self.input.active_match_index,
                    entry.handle.id,
                    *local_row,
                );

                let params = RowPaintParams {
                    origin_x,
                    origin_y: prepaint.content_top + *local_row as f32 * cell.height_px,
                    cell_w: cell.width_px,
                    cell_h: cell.height_px,
                    font_size,
                    cols,
                    unified_line: prepaint.unified_line_start + *local_row,
                    base_run: &base_run,
                    theme,
                    selection: self.input.selection,
                    hovered_link: self.input.hovered_link.as_ref(),
                    search_matches: &row_matches,
                };

                paint_row_foreground(line, &mut state_ref.shaped_cache, &params, window, cx);
            }

            if !entry.placements.is_empty() {
                paint_frozen_block_images(
                    entry.handle.id,
                    entry.handle,
                    &entry.placements,
                    &self.snapshot.block_reader,
                    &mut state_ref.frozen_images,
                    origin_x,
                    prepaint.content_top,
                    cell.width_px,
                    cell.height_px,
                    viewport_bounds,
                    window,
                );
            }
        }
    }
}

/// Computes the height-driving row count of the trailing live item inside `BlockListElement`.
pub fn live_rows_for_block_list(frame: &PublishedFrame) -> usize {
    if frame.scrollbar.total > frame.scrollbar.len {
        frame.rows_data.len().max(1)
    } else {
        used_live_rows(frame)
    }
}

fn base_text_run(config: &TerminalConfig, theme: &TerminalTheme) -> TextRun {
    TextRun {
        len: 0,
        font: terminal_font(config),
        color: theme.foreground,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

fn collect_live_row_matches(
    matches: &[SearchMatch],
    active_index: Option<usize>,
    row: usize,
) -> Vec<(u16, u16, bool)> {
    matches
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| match item.location {
            SearchMatchLocation::LiveViewport { row: r } if r == row => {
                Some((item.start_col, item.end_col, active_index == Some(idx)))
            }
            _ => None,
        })
        .collect()
}

fn collect_frozen_row_matches(
    matches: &[SearchMatch],
    active_index: Option<usize>,
    block_id: u64,
    row: usize,
) -> Vec<(u16, u16, bool)> {
    matches
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| match item.location {
            SearchMatchLocation::FrozenBlock {
                block_id: bid,
                row: r,
            } if bid == block_id && r == row => {
                Some((item.start_col, item.end_col, active_index == Some(idx)))
            }
            _ => None,
        })
        .collect()
}

/// Keeps `TERMINAL_PADDING_Y` referenced for shared vertical inset alignment across overlays.
pub const fn overlay_top_inset() -> f32 {
    TERMINAL_PADDING_Y
}
