use std::cell::RefCell;
use std::mem;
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
    BlockEntry, BlockHandle, BlockSnapshot, LiveScrollbackSnapshot, PaneController, PtySize,
    PublishedFrame, Rgb, SearchMatchIndex, SearchMatchLocation, SelectionRange, TerminalSession,
};
use nmd_ui::TwoGenCache;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::block_list::{
    BlockChrome, ITEM_PAD_ROWS, block_item_px, frozen_item_accent, visible_rows,
};
use crate::config::{TerminalConfig, TerminalTheme, rgb_to_hsla};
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

const FROZEN_ROW_CACHE_GENERATION_LIMIT: usize = 384;
const FROZEN_ROW_OVERSCAN: usize = 32;
const FROZEN_ROW_PREFETCH_MARGIN: usize = 16;
const LIVE_SCROLLBACK_ROW_CACHE_GENERATION_LIMIT: usize = 256;
const LIVE_SCROLLBACK_OVERSCAN: usize = 256;
const LIVE_SCROLLBACK_REFETCH_MARGIN: usize = 64;

pub(crate) type FrozenRowCacheKey = (u64, u64, usize, Rgb, Rgb);

type LiveScrollbackRowCacheKey = (u64, usize, u64, Rgb, Rgb);

/// Off-thread frozen-block row read + `DisplayLine` build request queued on paint miss.
#[derive(Clone, Debug)]
pub(crate) struct FrozenRowFetchRequest {
    pub handle: BlockHandle,
    pub row_range: Range<usize>,
    pub default_fg: Rgb,
    pub default_bg: Rgb,
}

/// Off-thread frozen-block Kitty image decode request queued on paint miss.
#[derive(Clone, Debug)]
pub(crate) struct FrozenImageFetchRequest {
    pub handle: BlockHandle,
    pub image_ids: Vec<u32>,
}

/// Bounded two-generation cache of immutable frozen-block `DisplayLine`s so scrolling,
/// hovering, and selecting in frozen blocks avoid repeated `BlockRef::read_row` + shaping prep.
pub struct FrozenRowCache {
    cache: TwoGenCache<FrozenRowCacheKey, DisplayLine>,
}

impl Default for FrozenRowCache {
    fn default() -> Self {
        Self {
            cache: TwoGenCache::with_byte_estimator(
                FROZEN_ROW_CACHE_GENERATION_LIMIT,
                DisplayLine::estimated_bytes,
            ),
        }
    }
}

impl FrozenRowCache {
    pub fn get(&mut self, key: FrozenRowCacheKey) -> Option<DisplayLine> {
        self.cache.get_promoted(key).cloned()
    }

    pub fn contains_key(&self, key: &FrozenRowCacheKey) -> bool {
        self.cache.contains_key(key)
    }

    pub fn insert(&mut self, key: FrozenRowCacheKey, line: DisplayLine) {
        self.cache.insert(key, line);
    }

    pub fn retain_blocks(&mut self, live_ids: &FxHashSet<u64>) {
        self.cache
            .retain(|(block_id, ..), _| live_ids.contains(block_id));
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    pub fn estimated_bytes(&self) -> usize {
        self.cache.estimated_bytes()
    }
}

/// Bounded two-generation cache of live scrollback `DisplayLine`s so scrolling through
/// a running block's scrollback avoids repeated `build_display_line` work.
pub struct LiveScrollbackRowCache {
    cache: TwoGenCache<LiveScrollbackRowCacheKey, DisplayLine>,
}

impl Default for LiveScrollbackRowCache {
    fn default() -> Self {
        Self {
            cache: TwoGenCache::with_byte_estimator(
                LIVE_SCROLLBACK_ROW_CACHE_GENERATION_LIMIT,
                DisplayLine::estimated_bytes,
            ),
        }
    }
}

impl LiveScrollbackRowCache {
    pub fn get(&mut self, key: LiveScrollbackRowCacheKey) -> Option<DisplayLine> {
        self.cache.get_promoted(key).cloned()
    }

    pub fn insert(&mut self, key: LiveScrollbackRowCacheKey, line: DisplayLine) {
        self.cache.insert(key, line);
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    pub fn estimated_bytes(&self) -> usize {
        self.cache.estimated_bytes()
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
    pub frozen_block_cols: FxHashMap<(u64, u64), u16>,
    pub frozen_fetch_epoch: u64,
    pub in_flight_frozen_rows: FxHashMap<(u64, u64, Rgb, Rgb), Range<usize>>,
    pub in_flight_frozen_images: FxHashSet<(u64, u64, u32)>,
    pub pending_frozen_row_fetches: Vec<FrozenRowFetchRequest>,
    pub pending_frozen_image_fetches: Vec<FrozenImageFetchRequest>,
    pub live_scrollback_rows: LiveScrollbackRowCache,
    pub last_live_scrollback_request: Option<(Range<usize>, u64)>,
    pub hit_map: FrozenHitMap,
    pub last_pty_size: Option<PtySize>,
    pub last_cell: CellMetrics,
    font_key: Option<(SharedString, u32, u32)>,
}

impl TerminalRenderState {
    pub fn new(release: ReleaseQueue) -> Self {
        Self {
            frame_cache: TerminalFrameCache::default(),
            shaped_cache: ShapedLineCache::default(),
            frozen_images: FrozenImageCache::new(release),
            frozen_rows: FrozenRowCache::default(),
            frozen_block_cols: FxHashMap::default(),
            frozen_fetch_epoch: 0,
            in_flight_frozen_rows: FxHashMap::default(),
            in_flight_frozen_images: FxHashSet::default(),
            pending_frozen_row_fetches: Vec::new(),
            pending_frozen_image_fetches: Vec::new(),
            live_scrollback_rows: LiveScrollbackRowCache::default(),
            last_live_scrollback_request: None,
            hit_map: FrozenHitMap::default(),
            last_pty_size: None,
            last_cell: CellMetrics::default(),
            font_key: None,
        }
    }

    pub fn invalidate_theme(&mut self) {
        self.frame_cache.invalidate_theme();
        self.frozen_rows.clear();
        self.frozen_block_cols.clear();

        self.frozen_fetch_epoch = self.frozen_fetch_epoch.wrapping_add(1);

        self.in_flight_frozen_rows.clear();
        self.pending_frozen_row_fetches.clear();
        self.live_scrollback_rows.clear();
    }

    /// Returns `(history_ui_bytes, block_ui_bytes)` for this pane's cached lines and textures.
    pub fn estimated_memory_bytes(&self) -> (usize, usize) {
        let history_ui = self
            .frame_cache
            .estimated_bytes()
            .saturating_add(self.live_scrollback_rows.estimated_bytes())
            .saturating_add(self.shaped_cache.estimated_bytes());

        let block_ui = self
            .frozen_rows
            .estimated_bytes()
            .saturating_add(self.frozen_images.estimated_bytes());

        (history_ui, block_ui)
    }

    /// Re-measures font cell metrics only when family, size, or line-height changes.
    pub fn sync_font_and_theme(
        &mut self,
        config: &TerminalConfig,
        _theme: &TerminalTheme,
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

/// Immutable per-frame visual snapshot passed into `TerminalGridElement` and `BlockListElement`
/// via `Rc` so visible list items share it with O(1) cloning.
pub struct TerminalPaintInput {
    pub pane: Entity<TerminalPane>,
    pub focus_handle: FocusHandle,
    pub session: TerminalSession,
    pub frame: Arc<PublishedFrame>,
    pub config: TerminalConfig,
    pub theme: TerminalTheme,
    pub base_run: TextRun,
    pub focused: bool,
    pub selection: Option<SelectionRange>,
    pub hovered_link: Option<HoveredLink>,
    pub search_index: Arc<SearchMatchIndex>,
    pub active_match_index: Option<usize>,
    pub render_state: Rc<RefCell<TerminalRenderState>>,
    pub generations: Rc<RefCell<GenerationStore>>,
}

/// Cached immutable catalog of frozen command blocks, prefix line offsets, and formatted
/// header strings reused across frames while the `BlockSnapshot` remains unchanged.
pub struct BlockCatalogSnapshot {
    key: (u64, usize, u64, usize),
    pub entries: Vec<BlockEntry>,
    pub line_offsets: Vec<usize>,
    pub headers: Vec<Option<SharedString>>,
    pub frozen_total_rows: usize,
}

impl BlockCatalogSnapshot {
    pub fn key_for(blocks: &BlockSnapshot) -> (u64, usize, u64, usize) {
        (
            blocks.history_epoch(),
            blocks.entries().len(),
            blocks.evicted_items(),
            blocks.total_bytes(),
        )
    }

    pub fn from_snapshot(blocks: &BlockSnapshot) -> Self {
        let entries = blocks.entries().to_vec();

        let mut line_offsets = Vec::with_capacity(entries.len());
        let mut headers = Vec::with_capacity(entries.len());
        let mut acc = 0usize;

        for entry in &entries {
            line_offsets.push(acc);
            headers.push(nmd_terminal::format_block_header_text(entry).map(SharedString::from));

            acc += entry.rows;
        }

        Self {
            key: Self::key_for(blocks),
            entries,
            line_offsets,
            headers,
            frozen_total_rows: acc,
        }
    }

    pub fn matches(&self, blocks: &BlockSnapshot) -> bool {
        self.key == Self::key_for(blocks)
    }
}

/// Classic full-grid terminal canvas used for alternate-screen apps and non-block mode,
/// supporting Warp bottom-anchored prompt positioning via `bottom_slack`.
pub struct TerminalGridElement {
    input: Rc<TerminalPaintInput>,
}

impl TerminalGridElement {
    pub fn new(input: Rc<TerminalPaintInput>) -> Self {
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

            state.hit_map.rows.push(FrozenHitRow {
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

        let generations = self.input.generations.borrow();

        window.with_content_mask(Some(ContentMask::new(bounds)), |window| {
            paint_live_viewport_rows(
                &self.input,
                &mut state,
                &generations,
                &self.input.base_run,
                cell,
                origin_x,
                live_origin_y,
                0,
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
    catalog: Rc<BlockCatalogSnapshot>,
    live_rows: usize,
    live_scrollback_rows: usize,
    has_active_command: bool,
}

/// Command-block list canvas backed by GPUI's `ListState` (`FollowMode::Tail`).
/// Separators paint before the list; left 4px accents and right-aligned block headers
/// paint after the list outside the item mask; every visible item writes its hit rows
/// directly into the shared per-frame `FrozenHitMap`.
pub struct BlockListElement {
    input: Rc<TerminalPaintInput>,
    list_element: AnyElement,
}

impl BlockListElement {
    pub fn new(
        input: Rc<TerminalPaintInput>,
        list_state: ListState,
        catalog: Rc<BlockCatalogSnapshot>,
        live_rows: usize,
        has_active_command: bool,
    ) -> Self {
        let live_scrollback_rows = input.frame.live_scrollback_rows();

        let snapshot = Rc::new(BlockListFrameSnapshot {
            catalog,
            live_rows,
            live_scrollback_rows,
            has_active_command,
        });

        let item_input = Rc::clone(&input);

        let list_el = list(list_state, move |item_ix, _window, _cx| {
            BlockListItemElement {
                item_ix,
                input: Rc::clone(&item_input),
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

            let (_, measured) = state.sync_prepaint(
                &self.input.config,
                &self.input.theme,
                bounds,
                &self.input.session,
                window,
            );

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

        // 1. Paint full-width 1px separators before the masked list without cloning `hit_map.chrome`.
        {
            let state = self.input.render_state.borrow();

            paint_block_separators(&state.hit_map.chrome, bounds, theme, window);
        }

        // Forward wheel events before List consumes them only when mouse reporting is active.
        let modes = self.input.frame.modes;

        if modes.mouse_reporting_active() {
            let pane = self.input.pane.clone();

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
        }

        // 2. Paint masked list items (strictly non-blocking on frozen caches).
        self.list_element.paint(window, cx);

        // Flush any frozen row/image cache misses collected during paint onto a deferred
        // background fetch pass so `paint()` itself never acquires `BlockRef` or decodes pixels.
        let (row_reqs, img_reqs) = {
            let mut state = self.input.render_state.borrow_mut();

            (
                mem::take(&mut state.pending_frozen_row_fetches),
                mem::take(&mut state.pending_frozen_image_fetches),
            )
        };

        if !row_reqs.is_empty() || !img_reqs.is_empty() {
            let pane_weak = self.input.pane.downgrade();

            cx.defer(move |cx| {
                let _ = pane_weak.update(cx, |pane, cx| {
                    pane.dispatch_frozen_fetches(row_reqs, img_reqs, cx);
                });
            });
        }

        // 3. Paint full-width 4px status accent bars and cached top-right block headers outside list clip.
        {
            let mut state = self.input.render_state.borrow_mut();

            let state_ref = &mut *state;

            paint_block_chrome_foreground(
                &state_ref.hit_map.chrome,
                bounds,
                theme,
                &self.input.base_run.font,
                &mut state_ref.shaped_cache,
                window,
                cx,
            );
        }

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
    input: Rc<TerminalPaintInput>,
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
        let is_live = self.item_ix >= self.snapshot.catalog.entries.len();

        let height_px = if is_live {
            block_item_px(self.snapshot.live_rows, cell_h)
        } else {
            block_item_px(self.snapshot.catalog.entries[self.item_ix].rows, cell_h)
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

        let is_live = self.item_ix >= self.snapshot.catalog.entries.len();

        let (total_rows, unified_start, block_id, accent, header) = if is_live {
            state.hit_map.live_origin_y =
                content_top + self.snapshot.live_scrollback_rows as f32 * cell.height_px;

            let live_accent = if self.snapshot.has_active_command {
                self.input.theme.block_running
            } else {
                self.input.theme.block_input
            };

            (
                self.snapshot.live_rows,
                self.snapshot.catalog.frozen_total_rows,
                None,
                live_accent,
                None,
            )
        } else {
            let entry = &self.snapshot.catalog.entries[self.item_ix];

            (
                entry.rows,
                self.snapshot.catalog.line_offsets[self.item_ix],
                Some(entry.handle.id()),
                frozen_item_accent(&entry.meta, &self.input.theme),
                self.snapshot.catalog.headers[self.item_ix].clone(),
            )
        };

        let row_range = visible_rows(total_rows, item_top_in_vp, pane_height, cell.height_px);

        if is_live {
            sync_live_scrollback_window(
                &mut state,
                &self.input.session,
                &self.input.frame.live_scrollback,
                self.snapshot.live_scrollback_rows,
                &row_range,
            );
        }

        for local_row in row_range.clone() {
            let y_top = content_top + local_row as f32 * cell.height_px;

            state.hit_map.rows.push(FrozenHitRow {
                unified_line: unified_start + local_row,
                block_id,
                local_row,
                y_top,
                y_bottom: y_top + cell.height_px,
                cols: self.input.frame.cols,
            });
        }

        state.hit_map.chrome.push(BlockChrome {
            block_id,
            item_ix: self.item_ix,
            top: bounds_top,
            bottom: bounds_bottom,
            accent,
            header,
        });

        BlockItemPrepaint {
            is_live,
            cell,
            visible_row_range: row_range,
            content_top,
            unified_line_start: unified_start,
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
        let base_run = &self.input.base_run;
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
                base_run,
                cell,
                origin_x,
                prepaint.content_top,
                self.snapshot.live_scrollback_rows,
                prepaint.visible_row_range.clone(),
                prepaint.unified_line_start,
                viewport_bounds,
                window,
                cx,
            );
        } else {
            let entry = &self.snapshot.catalog.entries[self.item_ix];
            let block_id = entry.handle.id();
            let block_generation = entry.handle.generation();
            let cols = self.input.frame.cols;
            let default_fg = self.input.frame.colors.fg;
            let default_bg = self.input.frame.colors.bg;

            // Paint is strictly non-blocking: serve visible immutable frozen rows from cache,
            // leaving misses as canvas background placeholders while queueing an off-thread
            // overscan fetch (`±32` rows) via `cx.defer` after the list paints.
            let mut built_rows: Vec<(usize, DisplayLine)> =
                Vec::with_capacity(prepaint.visible_row_range.len());

            let mut any_visible_miss = false;

            for local_row in prepaint.visible_row_range.clone() {
                let cache_key = (
                    block_id,
                    block_generation,
                    local_row,
                    default_fg,
                    default_bg,
                );

                if let Some(cached) = state_ref.frozen_rows.get(cache_key) {
                    built_rows.push((local_row, cached));
                } else {
                    any_visible_miss = true;
                }
            }

            let vis_start = prepaint.visible_row_range.start.min(entry.rows);
            let vis_end = prepaint.visible_row_range.end.min(entry.rows);

            let needs_overscan_prefetch = !any_visible_miss
                && vis_start < vis_end
                && ((vis_start > 0 && {
                    let probe = vis_start.saturating_sub(FROZEN_ROW_PREFETCH_MARGIN);

                    !state_ref.frozen_rows.contains_key(&(
                        block_id,
                        block_generation,
                        probe,
                        default_fg,
                        default_bg,
                    ))
                }) || (vis_end < entry.rows && {
                    let probe = vis_end
                        .saturating_add(FROZEN_ROW_PREFETCH_MARGIN)
                        .min(entry.rows)
                        .saturating_sub(1);

                    !state_ref.frozen_rows.contains_key(&(
                        block_id,
                        block_generation,
                        probe,
                        default_fg,
                        default_bg,
                    ))
                }));

            if (any_visible_miss || needs_overscan_prefetch) && vis_start < vis_end {
                let desired_start = vis_start.saturating_sub(FROZEN_ROW_OVERSCAN);
                let desired_end = vis_end.saturating_add(FROZEN_ROW_OVERSCAN).min(entry.rows);
                let flight_key = (block_id, block_generation, default_fg, default_bg);

                let already_covered = state_ref
                    .in_flight_frozen_rows
                    .get(&flight_key)
                    .is_some_and(|active| {
                        active.start <= desired_start && active.end >= desired_end
                    });

                if !already_covered {
                    let merged = match state_ref.in_flight_frozen_rows.get(&flight_key) {
                        Some(existing) => {
                            existing.start.min(desired_start)..existing.end.max(desired_end)
                        }
                        None => desired_start..desired_end,
                    };

                    state_ref.in_flight_frozen_rows.insert(flight_key, merged);

                    state_ref
                        .pending_frozen_row_fetches
                        .push(FrozenRowFetchRequest {
                            handle: entry.handle,
                            row_range: desired_start..desired_end,
                            default_fg,
                            default_bg,
                        });
                }
            }

            let paint_cols = state_ref
                .frozen_block_cols
                .get(&(block_id, block_generation))
                .copied()
                .unwrap_or(cols);

            for (local_row, line) in &built_rows {
                let row_matches =
                    self.input
                        .search_index
                        .matches_for(&SearchMatchLocation::FrozenBlock {
                            block_id,
                            row: *local_row,
                        });

                let params = RowPaintParams {
                    origin_x,
                    origin_y: prepaint.content_top + *local_row as f32 * cell.height_px,
                    cell_w: cell.width_px,
                    cell_h: cell.height_px,
                    font_size,
                    cols: paint_cols,
                    unified_line: prepaint.unified_line_start + *local_row,
                    base_run,
                    theme,
                    selection: self.input.selection,
                    hovered_link: self.input.hovered_link.as_ref(),
                    search_matches: row_matches,
                    active_match_index: self.input.active_match_index,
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
                    base_run,
                    theme,
                    selection: None,
                    hovered_link: self.input.hovered_link.as_ref(),
                    search_matches: &[],
                    active_match_index: None,
                };

                paint_row_foreground(line, &mut state_ref.shaped_cache, &params, window, cx);
            }

            if !entry.placements.is_empty() {
                let mut missing_image_ids = Vec::new();

                paint_frozen_block_images(
                    block_id,
                    &entry.placements,
                    &mut state_ref.frozen_images,
                    &mut missing_image_ids,
                    origin_x,
                    prepaint.content_top,
                    cell.width_px,
                    cell.height_px,
                    viewport_bounds,
                    window,
                );

                missing_image_ids.retain(|&image_id| {
                    state_ref
                        .in_flight_frozen_images
                        .insert((block_id, block_generation, image_id))
                });

                if !missing_image_ids.is_empty() {
                    state_ref
                        .pending_frozen_image_fetches
                        .push(FrozenImageFetchRequest {
                            handle: entry.handle,
                            image_ids: missing_image_ids,
                        });
                }
            }
        }
    }
}

/// Computes the height-driving row count of the trailing live item inside `BlockListElement`.
pub fn live_rows_for_block_list(frame: &PublishedFrame) -> usize {
    let scrollback = frame.live_scrollback_rows();

    let active = if scrollback > 0 && !frame.cursor.in_viewport {
        frame.rows_data.len().max(1)
    } else {
        used_live_rows(frame)
    };

    scrollback.saturating_add(active).max(1)
}

fn sync_live_scrollback_window(
    state: &mut TerminalRenderState,
    session: &TerminalSession,
    sb: &LiveScrollbackSnapshot,
    scrollback_rows: usize,
    visible_row_range: &Range<usize>,
) {
    let vis_start = visible_row_range.start.min(scrollback_rows);
    let vis_end = visible_row_range.end.min(scrollback_rows);

    if scrollback_rows == 0 || vis_start >= vis_end {
        if state.last_live_scrollback_request.take().is_some() {
            session.set_live_scrollback_window(None);
        }

        return;
    }

    let sb_start = sb.start_row;
    let sb_end = sb.end_row();
    let missing_visible = vis_start < sb_start || vis_end > sb_end;

    let needs_more_above =
        vis_start > 0 && vis_start.saturating_sub(LIVE_SCROLLBACK_REFETCH_MARGIN) < sb_start;

    let needs_more_below = vis_end < scrollback_rows
        && vis_end.saturating_add(LIVE_SCROLLBACK_REFETCH_MARGIN) > sb_end;

    if !missing_visible && !needs_more_above && !needs_more_below {
        return;
    }

    let desired = vis_start.saturating_sub(LIVE_SCROLLBACK_OVERSCAN)
        ..(vis_end.saturating_add(LIVE_SCROLLBACK_OVERSCAN)).min(scrollback_rows);

    let key = (desired.clone(), sb.epoch);

    if state.last_live_scrollback_request.as_ref() != Some(&key) {
        state.last_live_scrollback_request = Some(key);

        session.set_live_scrollback_window(Some(desired));
    }
}

/// Shared 6-layer live terminal painter used by both `TerminalGridElement`
/// and `BlockListItemElement`, supporting live scrollback rows above the active viewport.
#[allow(clippy::too_many_arguments)]
fn paint_live_viewport_rows(
    input: &TerminalPaintInput,
    state: &mut TerminalRenderState,
    generations: &GenerationStore,
    base_run: &TextRun,
    cell: CellMetrics,
    origin_x: f32,
    origin_y: f32,
    scrollback_rows: usize,
    visible_rows: Range<usize>,
    unified_line_start: usize,
    clip_bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let frame = &input.frame;
    let theme = &input.theme;
    let font_size = px(cell.font_size_px);
    let active_origin_y = origin_y + scrollback_rows as f32 * cell.height_px;

    let sb_range = visible_rows.start.min(scrollback_rows)..visible_rows.end.min(scrollback_rows);

    let active_start = visible_rows
        .start
        .saturating_sub(scrollback_rows)
        .min(frame.rows_data.len());

    let active_end = visible_rows
        .end
        .saturating_sub(scrollback_rows)
        .min(frame.rows_data.len());

    let active_range = active_start..active_end;

    let mut sb_built: Vec<(usize, DisplayLine)> = Vec::with_capacity(sb_range.len());

    if !sb_range.is_empty() {
        let sb = &frame.live_scrollback;
        let default_fg = frame.colors.fg;
        let default_bg = frame.colors.bg;
        let sb_cols = sb.cols.max(frame.cols);

        for local_row in sb_range {
            let Some(snapshot_row) = sb.row(local_row) else {
                continue;
            };

            let cache_key = (
                sb.epoch,
                local_row,
                snapshot_row.version,
                default_fg,
                default_bg,
            );

            let display = if let Some(cached) = state.live_scrollback_rows.get(cache_key) {
                cached
            } else {
                let built = build_display_line(
                    snapshot_row,
                    sb_cols,
                    default_fg,
                    default_bg,
                    None,
                    (default_bg, default_fg),
                );

                state.live_scrollback_rows.insert(cache_key, built.clone());

                built
            };

            sb_built.push((local_row, display));
        }
    }

    let display_lines = state.frame_cache.sync_frame(frame, theme, input.focused);

    // Layer 1: Kitty images below backgrounds.
    paint_live_kitty_layer(
        &frame.placements,
        KittyZLayer::BelowBackground,
        generations,
        origin_x,
        active_origin_y,
        cell.width_px,
        cell.height_px,
        clip_bounds,
        window,
    );

    // Layer 2: Batched cell backgrounds, selection, and search highlights.
    for (local_row, line) in &sb_built {
        let row_matches = input
            .search_index
            .matches_for(&SearchMatchLocation::LiveViewport { row: *local_row });

        let params = RowPaintParams {
            origin_x,
            origin_y: origin_y + *local_row as f32 * cell.height_px,
            cell_w: cell.width_px,
            cell_h: cell.height_px,
            font_size,
            cols: frame.cols,
            unified_line: unified_line_start + *local_row,
            base_run,
            theme,
            selection: input.selection,
            hovered_link: input.hovered_link.as_ref(),
            search_matches: row_matches,
            active_match_index: input.active_match_index,
        };

        paint_row_backgrounds(line, &params, window);
    }

    for row_idx in active_range.clone() {
        let Some(line) = display_lines.get(row_idx) else {
            continue;
        };

        let row_matches = input
            .search_index
            .matches_for(&SearchMatchLocation::LiveViewport {
                row: scrollback_rows + row_idx,
            });

        let params = RowPaintParams {
            origin_x,
            origin_y: active_origin_y + row_idx as f32 * cell.height_px,
            cell_w: cell.width_px,
            cell_h: cell.height_px,
            font_size,
            cols: frame.cols,
            unified_line: unified_line_start + scrollback_rows + row_idx,
            base_run,
            theme,
            selection: input.selection,
            hovered_link: input.hovered_link.as_ref(),
            search_matches: row_matches,
            active_match_index: input.active_match_index,
        };

        paint_row_backgrounds(line, &params, window);
    }

    // Layer 3: Kitty images below text.
    paint_live_kitty_layer(
        &frame.placements,
        KittyZLayer::BelowText,
        generations,
        origin_x,
        active_origin_y,
        cell.width_px,
        cell.height_px,
        clip_bounds,
        window,
    );

    // Layer 4: Shaped text, procedural vector glyphs, SGR decorations, virtual images.
    for (local_row, line) in &sb_built {
        let params = RowPaintParams {
            origin_x,
            origin_y: origin_y + *local_row as f32 * cell.height_px,
            cell_w: cell.width_px,
            cell_h: cell.height_px,
            font_size,
            cols: frame.cols,
            unified_line: unified_line_start + *local_row,
            base_run,
            theme,
            selection: None,
            hovered_link: input.hovered_link.as_ref(),
            search_matches: &[],
            active_match_index: None,
        };

        paint_row_foreground(line, &mut state.shaped_cache, &params, window, cx);

        if let Some(raw_row) = frame.live_scrollback.row(*local_row) {
            paint_virtual_placeholders_for_row(
                raw_row,
                &frame.placements,
                generations,
                origin_x,
                origin_y,
                cell.width_px,
                cell.height_px,
                *local_row,
                clip_bounds,
                window,
            );
        }
    }

    for row_idx in active_range.clone() {
        let Some(line) = display_lines.get(row_idx) else {
            continue;
        };

        let params = RowPaintParams {
            origin_x,
            origin_y: active_origin_y + row_idx as f32 * cell.height_px,
            cell_w: cell.width_px,
            cell_h: cell.height_px,
            font_size,
            cols: frame.cols,
            unified_line: unified_line_start + scrollback_rows + row_idx,
            base_run,
            theme,
            selection: None,
            hovered_link: input.hovered_link.as_ref(),
            search_matches: &[],
            active_match_index: None,
        };

        paint_row_foreground(line, &mut state.shaped_cache, &params, window, cx);

        if let Some(raw_row) = frame.row(row_idx) {
            paint_virtual_placeholders_for_row(
                raw_row,
                &frame.placements,
                generations,
                origin_x,
                active_origin_y,
                cell.width_px,
                cell.height_px,
                row_idx,
                clip_bounds,
                window,
            );
        }
    }

    // Layer 5: Cursor.
    let cursor_row = frame.cursor.row as usize;

    if scrollback_rows == 0 || active_range.contains(&cursor_row) {
        let cursor_occupied = frame
            .row(cursor_row)
            .is_some_and(|row| row.cells.iter().any(|c| c.col == frame.cursor.col));

        let cursor_color = frame
            .colors
            .cursor
            .map_or(theme.cursor, |c| rgb_to_hsla(c, 1.0));

        paint_cursor(
            &frame.cursor,
            origin_x,
            active_origin_y,
            cell.width_px,
            cell.height_px,
            cursor_color,
            input.focused,
            cursor_occupied,
            window,
        );
    }

    // Layer 6: Kitty images above text.
    paint_live_kitty_layer(
        &frame.placements,
        KittyZLayer::AboveText,
        generations,
        origin_x,
        active_origin_y,
        cell.width_px,
        cell.height_px,
        clip_bounds,
        window,
    );
}

pub fn base_text_run(config: &TerminalConfig, theme: &TerminalTheme) -> TextRun {
    TextRun {
        len: 0,
        font: terminal_font(config),
        color: theme.foreground,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}
