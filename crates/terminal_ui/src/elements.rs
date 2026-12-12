use std::cell::RefCell;
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Bounds, ContentMask, DispatchPhase, Element, ElementId, ElementInputHandler,
    Entity, FocusHandle, GlobalElementId, InspectorElementId, IntoElement, LayoutId, ListState,
    Pixels, ScrollEvent, SharedString, Style, Styled, TextRun, Window, fill, list, px, relative,
};
use nmd_terminal::{
    BlockEntry, BlockReader, PtySize, PublishedFrame, Rgb, SearchMatch, SearchMatchLocation,
    SelectionRange, TerminalSession,
};
use rustc_hash::{FxHashMap, FxHashSet};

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
    CellMetrics, FrozenHitMap, FrozenHitRow, HoveredLink, TERMINAL_PADDING_X, ViewportMode,
    bottom_slack, terminal_font, used_live_rows,
};

const FROZEN_ROW_CACHE_GENERATION_LIMIT: usize = 256;

type FrozenRowCacheKey = (u64, usize, u16, Rgb, Rgb);

/// Bounded two-generation cache of immutable frozen-block `DisplayLine`s so scrolling,
/// hovering, and selecting in frozen blocks avoid repeated `BlockRef::read_row` + shaping prep.
#[derive(Default)]
pub struct FrozenRowCache {
    current: FxHashMap<FrozenRowCacheKey, DisplayLine>,
    previous: FxHashMap<FrozenRowCacheKey, DisplayLine>,
}

impl FrozenRowCache {
    pub fn get(&mut self, key: FrozenRowCacheKey) -> Option<DisplayLine> {
        if let Some(line) = self.current.get(&key) {
            return Some(line.clone());
        }

        if let Some(line) = self.previous.remove(&key) {
            self.insert(key, line.clone());

            return Some(line);
        }

        None
    }

    pub fn insert(&mut self, key: FrozenRowCacheKey, line: DisplayLine) {
        if self.current.len() >= FROZEN_ROW_CACHE_GENERATION_LIMIT {
            self.previous = std::mem::take(&mut self.current);
        }

        self.current.insert(key, line);
    }

    pub fn retain_blocks(&mut self, live_ids: &FxHashSet<u64>) {
        self.current
            .retain(|(block_id, ..), _| live_ids.contains(block_id));
        self.previous
            .retain(|(block_id, ..), _| live_ids.contains(block_id));
    }

    pub fn clear(&mut self) {
        self.current.clear();
        self.previous.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.current.is_empty() && self.previous.is_empty()
    }
}

/// Mutable rendering caches shared across elements within a single `TerminalPane`
/// via `Rc<RefCell<_>>` so prepaint/paint update hit maps and line caches without
/// triggering recursive GPUI entity updates.
pub struct TerminalRenderState {
    pub frame_cache: TerminalFrameCache,
    pub shaped_cache: ShapedLineCache,
    pub frozen_images: FrozenImageCache,
    pub frozen_rows: FrozenRowCache,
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
            frozen_rows: FrozenRowCache::default(),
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
            self.frozen_rows.clear();

            self.theme_key = Some(next_theme);
        }

        self.last_cell
    }

    /// Synchronizes font/theme metrics and resizes the PTY when grid dimensions change.
    /// Returns `(prev_cell, measured_cell)`.
    fn sync_prepaint(
        &mut self,
        config: &TerminalConfig,
        theme: &TerminalTheme,
        bounds: Bounds<Pixels>,
        session: &TerminalSession,
        window: &mut Window,
    ) -> (CellMetrics, CellMetrics) {
        let prev_cell = self.last_cell;
        let measured = self.sync_font_and_theme(config, theme, window);

        let pty_size = measured
            .grid_size_for_bounds(f32::from(bounds.size.width), f32::from(bounds.size.height));

        if self.last_pty_size != Some(pty_size) {
            self.last_pty_size = Some(pty_size);

            session.resize(pty_size);
        }

        (prev_cell, measured)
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

        let (_, cell) = state.sync_prepaint(
            &self.input.config,
            &self.input.theme,
            bounds,
            &self.input.session,
            window,
        );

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
        let base_run = base_text_run(&self.input.config, theme);
        let generations = self.input.generations.borrow();

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            paint_live_viewport_rows(
                &self.input,
                &mut state,
                &generations,
                &base_run,
                cell,
                origin_x,
                live_origin_y,
                0..frame.rows_data.len(),
                0,
                bounds,
                window,
                cx,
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

        let list_el = list(list_state, move |item_ix, _window, _cx| {
            BlockListItemElement {
                item_ix,
                input: item_input.clone(),
                snapshot: Rc::clone(&snapshot),
            }
            .into_any_element()
        })
        .size_full()
        .into_any_element();

        Self {
            input,
            list_element: list_el,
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

            let (prev_cell, measured) = state.sync_prepaint(
                &self.input.config,
                &self.input.theme,
                bounds,
                &self.input.session,
                window,
            );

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
        let pane = self.input.pane.clone();
        let modes = self.input.frame.modes;

        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture || !bounds.contains(&event.position) {
                return;
            }

            if !PaneController::should_report_mouse(modes, event.modifiers.shift) {
                return;
            }

            pane.update(cx, |this, cx| {
                this.handle_scroll_wheel(event, window, cx);
            });
        });

        // 2. Paint masked list items.
        self.list_element.paint(window, cx);

        // 3. Paint full-width 4px status accent bars and top-right block headers outside list clip.
        let font = terminal_font(&self.input.config);

        paint_block_chrome_foreground(&chrome_snapshot, bounds, theme, &font, window, cx);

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
            let generations = self.input.generations.borrow();

            paint_live_viewport_rows(
                &self.input,
                state_ref,
                &generations,
                &base_run,
                cell,
                origin_x,
                prepaint.content_top,
                prepaint.visible_row_range.clone(),
                prepaint.unified_line_start,
                viewport_bounds,
                window,
                cx,
            );
        } else {
            let entry = &self.snapshot.entries[self.item_ix];
            let block_id = entry.handle.id;
            let cols = self.input.frame.cols;
            let default_fg = self.input.frame.colors.fg;
            let default_bg = self.input.frame.colors.bg;

            // Serve visible immutable frozen rows from cache; acquire the BlockRef lazily only on miss.
            let mut built_rows: Vec<(usize, DisplayLine)> =
                Vec::with_capacity(prepaint.visible_row_range.len());
            let mut acquired = None;

            for local_row in prepaint.visible_row_range.clone() {
                let cache_key = (block_id, local_row, cols, default_fg, default_bg);

                if let Some(cached) = state_ref.frozen_rows.get(cache_key) {
                    built_rows.push((local_row, cached));

                    continue;
                }

                if acquired.is_none() {
                    let Some(block_ref) = self.snapshot.block_reader.acquire(entry.handle) else {
                        return;
                    };

                    let palette = self.snapshot.block_reader.palette();
                    let block_cols = block_ref.cols();

                    acquired = Some((block_ref, palette, block_cols));
                }

                if let Some((block_ref, palette, block_cols)) = &acquired
                    && let Ok(Some(snapshot_row)) = block_ref.read_row(local_row, palette)
                {
                    let display = build_display_line(
                        &snapshot_row,
                        *block_cols,
                        default_fg,
                        default_bg,
                        None,
                        (default_bg, default_fg),
                    );

                    state_ref.frozen_rows.insert(cache_key, display.clone());
                    built_rows.push((local_row, display));
                }
            }

            let paint_cols = acquired.as_ref().map_or(cols, |(_, _, c)| *c);

            drop(acquired);

            for (local_row, line) in &built_rows {
                let row_matches = collect_frozen_row_matches(
                    &self.input.search_matches,
                    self.input.active_match_index,
                    block_id,
                    *local_row,
                );

                let params = RowPaintParams {
                    origin_x,
                    origin_y: prepaint.content_top + *local_row as f32 * cell.height_px,
                    cell_w: cell.width_px,
                    cell_h: cell.height_px,
                    font_size,
                    cols: paint_cols,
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
                let params = RowPaintParams {
                    origin_x,
                    origin_y: prepaint.content_top + *local_row as f32 * cell.height_px,
                    cell_w: cell.width_px,
                    cell_h: cell.height_px,
                    font_size,
                    cols: paint_cols,
                    unified_line: prepaint.unified_line_start + *local_row,
                    base_run: &base_run,
                    theme,
                    selection: None,
                    hovered_link: self.input.hovered_link.as_ref(),
                    search_matches: &[],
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

/// Shared 6-layer live terminal viewport painter used by both `TerminalGridElement`
/// and `BlockListItemElement`.
#[allow(clippy::too_many_arguments)]
fn paint_live_viewport_rows(
    input: &TerminalPaintInput,
    state: &mut TerminalRenderState,
    generations: &GenerationStore,
    base_run: &TextRun,
    cell: CellMetrics,
    origin_x: f32,
    origin_y: f32,
    visible_rows: Range<usize>,
    unified_line_start: usize,
    clip_bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let frame = &input.frame;
    let theme = &input.theme;
    let font_size = px(cell.font_size_px);

    let display_lines = state.frame_cache.sync_frame(frame, theme, input.focused);

    // Layer 1: Kitty images below backgrounds.
    paint_live_kitty_layer(
        &frame.placements,
        KittyZLayer::BelowBackground,
        generations,
        origin_x,
        origin_y,
        cell.width_px,
        cell.height_px,
        clip_bounds,
        window,
    );

    // Layer 2: Batched cell backgrounds, selection, and search highlights.
    for row_idx in visible_rows.clone() {
        let Some(line) = display_lines.get(row_idx) else {
            continue;
        };

        let row_matches =
            collect_live_row_matches(&input.search_matches, input.active_match_index, row_idx);

        let params = RowPaintParams {
            origin_x,
            origin_y: origin_y + row_idx as f32 * cell.height_px,
            cell_w: cell.width_px,
            cell_h: cell.height_px,
            font_size,
            cols: frame.cols,
            unified_line: unified_line_start + row_idx,
            base_run,
            theme,
            selection: input.selection,
            hovered_link: input.hovered_link.as_ref(),
            search_matches: &row_matches,
        };

        paint_row_backgrounds(line, &params, window);
    }

    // Layer 3: Kitty images below text.
    paint_live_kitty_layer(
        &frame.placements,
        KittyZLayer::BelowText,
        generations,
        origin_x,
        origin_y,
        cell.width_px,
        cell.height_px,
        clip_bounds,
        window,
    );

    // Layer 4: Shaped text, procedural vector glyphs, SGR decorations, virtual images.
    for row_idx in visible_rows {
        let Some(line) = display_lines.get(row_idx) else {
            continue;
        };

        let params = RowPaintParams {
            origin_x,
            origin_y: origin_y + row_idx as f32 * cell.height_px,
            cell_w: cell.width_px,
            cell_h: cell.height_px,
            font_size,
            cols: frame.cols,
            unified_line: unified_line_start + row_idx,
            base_run,
            theme,
            selection: None,
            hovered_link: input.hovered_link.as_ref(),
            search_matches: &[],
        };

        paint_row_foreground(line, &mut state.shaped_cache, &params, window, cx);

        if let Some(raw_row) = frame.row(row_idx) {
            paint_virtual_placeholders_for_row(
                raw_row,
                &frame.placements,
                generations,
                origin_x,
                origin_y,
                cell.width_px,
                cell.height_px,
                row_idx,
                clip_bounds,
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
        origin_y,
        cell.width_px,
        cell.height_px,
        cursor_color,
        input.focused,
        cursor_occupied,
        window,
    );

    // Layer 6: Kitty images above text.
    paint_live_kitty_layer(
        &frame.placements,
        KittyZLayer::AboveText,
        generations,
        origin_x,
        origin_y,
        cell.width_px,
        cell.height_px,
        clip_bounds,
        window,
    );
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
