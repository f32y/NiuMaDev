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
    BlockEntry, BlockHandle, BlockReader, BlockSnapshot, ITEM_PAD_ROWS, LiveScrollbackSnapshot,
    PaneController, PtySize, PublishedFrame, Rgb, SearchMatchLocation, TerminalSession,
    block_item_px, format_block_header_text, visible_rows,
};
use nmd_ui::TwoGenCache;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::config::{TerminalConfig, TerminalTheme, rgb_to_hsla};
use crate::display_line::{DisplayLine, ShapedLineCache, TerminalFrameCache, build_display_line};
use crate::graphics::{DecodedGraphic, FrozenImageCache, GenerationStore, ReleaseQueue};
use crate::paint::{
    KittyZLayer, RowPaintStyle, RowSurface, paint_block_chrome_foreground, paint_block_separators,
};
use crate::pane::TerminalPane;
use crate::viewport::{
    BlockChrome, CellMetrics, FrozenHitMap, TERMINAL_PADDING_X, ViewportMode, bottom_slack,
    frozen_item_accent, terminal_font, used_live_rows,
};

const FROZEN_ROW_CACHE_GEN_LIMIT: usize = 384;
const FROZEN_ROW_OVERSCAN: usize = 32;
const FROZEN_ROW_PREFETCH_MARGIN: usize = 16;
const LIVE_SCROLLBACK_CACHE_GEN_LIMIT: usize = 256;
const LIVE_SCROLLBACK_OVERSCAN: usize = 256;
const LIVE_SCROLLBACK_REFETCH_MARGIN: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BlockColorKey(u64, u64, Rgb, Rgb);

type LiveScrollbackKey = (u64, usize, u64, Rgb, Rgb);

type DecodedRowGroup = (BlockColorKey, u16, Vec<(usize, DisplayLine)>);

type DecodedImageGroup = (u64, u64, Vec<u32>, Vec<DecodedGraphic>);

/// Deferred off-thread frozen-block row and Kitty image fetch batch collected during paint.
#[derive(Default)]
pub(crate) struct FrozenFetchBatch {
    rows: Vec<(BlockHandle, Range<usize>, Rgb, Rgb)>,
    images: Vec<(BlockHandle, Vec<u32>)>,
}

impl FrozenFetchBatch {
    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.images.is_empty()
    }
}

/// Off-thread decoded frozen row and image batch ready to apply on the UI thread.
pub(crate) struct DecodedFrozenBatch {
    rows: Vec<DecodedRowGroup>,
    images: Vec<DecodedImageGroup>,
}

/// Acquires `BlockRef`s and decodes frozen rows and Kitty images on a background worker thread.
pub(crate) fn decode_frozen_fetches(
    reader: &BlockReader,
    batch: FrozenFetchBatch,
) -> DecodedFrozenBatch {
    let palette = reader.palette();

    let rows = batch
        .rows
        .into_iter()
        .map(|(handle, range, fg, bg)| {
            let key = BlockColorKey(handle.id(), handle.generation(), fg, bg);

            let Some(block_ref) = reader.acquire(handle) else {
                return (key, 0, Vec::new());
            };

            let cols = block_ref.cols();

            let lines = range
                .filter_map(|row| {
                    let snap = block_ref.read_row(row, &palette).ok().flatten()?;
                    Some((row, build_display_line(&snap, cols, fg, bg, None)))
                })
                .collect();

            (key, cols, lines)
        })
        .collect();

    let images = batch
        .images
        .into_iter()
        .map(|(handle, ids)| {
            let decoded = reader
                .acquire(handle)
                .map(|block_ref| {
                    ids.iter()
                        .filter_map(|&id| {
                            DecodedGraphic::from_graphic_data(id, &block_ref.image_pixels(id)?)
                        })
                        .collect()
                })
                .unwrap_or_default();

            (handle.id(), handle.generation(), ids, decoded)
        })
        .collect();

    DecodedFrozenBatch { rows, images }
}

/// Grouped frozen-block caches, in-flight fetch tracking, and deferred request queues.
pub struct FrozenCacheBundle {
    pub images: FrozenImageCache,
    rows: TwoGenCache<(BlockColorKey, usize), DisplayLine>,
    block_cols: FxHashMap<(u64, u64), u16>,
    pub fetch_epoch: u64,
    in_flight_rows: FxHashMap<BlockColorKey, Range<usize>>,
    in_flight_images: FxHashSet<(u64, u64, u32)>,
    pending: FrozenFetchBatch,
}

impl FrozenCacheBundle {
    pub fn new(release: ReleaseQueue) -> Self {
        Self {
            images: FrozenImageCache::new(release),
            rows: TwoGenCache::with_byte_estimator(
                FROZEN_ROW_CACHE_GEN_LIMIT,
                DisplayLine::estimated_bytes,
            ),
            block_cols: FxHashMap::default(),
            fetch_epoch: 0,
            in_flight_rows: FxHashMap::default(),
            in_flight_images: FxHashSet::default(),
            pending: FrozenFetchBatch::default(),
        }
    }

    pub fn invalidate_rows(&mut self) {
        self.rows.clear();
        self.block_cols.clear();
        self.fetch_epoch = self.fetch_epoch.wrapping_add(1);
        self.in_flight_rows.clear();
        self.pending.rows.clear();
    }

    /// Drops cached frozen rows and releases backing hash table capacity while hidden.
    pub fn release_rows(&mut self) {
        self.invalidate_rows();
        self.rows.clear_and_release();
        self.block_cols = FxHashMap::default();
    }

    pub fn has_allocated_row_capacity(&self) -> bool {
        self.rows.capacity() > 0 || self.block_cols.capacity() > 0
    }

    pub fn clear_all(&mut self) {
        self.images.clear();
        self.release_rows();
        self.in_flight_images.clear();
        self.pending.images.clear();
    }

    pub fn has_cached_entries(&self) -> bool {
        !self.images.is_empty() || !self.rows.is_empty()
    }

    pub fn retain_blocks(&mut self, live_ids: &FxHashSet<u64>) {
        self.images.retain_blocks(live_ids);
        self.rows.retain(|(k, _), _| live_ids.contains(&k.0));
        self.block_cols.retain(|(id, _), _| live_ids.contains(id));
        self.in_flight_rows.retain(|k, _| live_ids.contains(&k.0));
        self.in_flight_images
            .retain(|(id, ..)| live_ids.contains(id));
    }

    pub(crate) fn take_pending_fetches(&mut self) -> FrozenFetchBatch {
        mem::take(&mut self.pending)
    }

    pub fn estimated_bytes(&self) -> usize {
        self.rows
            .estimated_bytes()
            .saturating_add(self.rows.table_capacity_bytes())
            .saturating_add(self.images.estimated_bytes())
    }

    fn collect_visible_rows(
        &mut self,
        entry: &BlockEntry,
        visible: &Range<usize>,
        fg: Rgb,
        bg: Rgb,
    ) -> Vec<(usize, DisplayLine)> {
        let key = BlockColorKey(entry.handle.id(), entry.handle.generation(), fg, bg);
        let mut built = Vec::with_capacity(visible.len());
        let mut any_miss = false;

        for local_row in visible.clone() {
            if let Some(cached) = self.rows.get_promoted((key, local_row)).cloned() {
                built.push((local_row, cached));
            } else {
                any_miss = true;
            }
        }

        let (vis_start, vis_end) = (visible.start.min(entry.rows), visible.end.min(entry.rows));

        if vis_start < vis_end {
            let has = |r| self.rows.contains_key(&(key, r));
            let top = vis_start.saturating_sub(FROZEN_ROW_PREFETCH_MARGIN);
            let bot = vis_end
                .saturating_add(FROZEN_ROW_PREFETCH_MARGIN)
                .min(entry.rows)
                .saturating_sub(1);
            let needs_prefetch =
                !any_miss && ((vis_start > 0 && !has(top)) || (vis_end < entry.rows && !has(bot)));

            if any_miss || needs_prefetch {
                let start = vis_start.saturating_sub(FROZEN_ROW_OVERSCAN);
                let end = vis_end.saturating_add(FROZEN_ROW_OVERSCAN).min(entry.rows);

                if !self
                    .in_flight_rows
                    .get(&key)
                    .is_some_and(|a| a.start <= start && a.end >= end)
                {
                    let merged = self
                        .in_flight_rows
                        .get(&key)
                        .map_or(start..end, |e| e.start.min(start)..e.end.max(end));
                    self.in_flight_rows.insert(key, merged);
                    self.pending.rows.push((entry.handle, start..end, fg, bg));
                }
            }
        }

        built
    }

    fn enqueue_image_fetches(&mut self, handle: BlockHandle, mut missing_ids: Vec<u32>) {
        let (id, block_gen) = (handle.id(), handle.generation());
        missing_ids.retain(|&img_id| self.in_flight_images.insert((id, block_gen, img_id)));
        if !missing_ids.is_empty() {
            self.pending.images.push((handle, missing_ids));
        }
    }

    pub(crate) fn apply_fetch_results(&mut self, epoch: u64, batch: DecodedFrozenBatch) -> bool {
        if self.fetch_epoch != epoch {
            return false;
        }

        let mut inserted = false;

        for (key, cols, lines) in batch.rows {
            self.in_flight_rows.remove(&key);

            if cols > 0 {
                self.block_cols.insert((key.0, key.1), cols);
            }

            for (local_row, line) in lines {
                self.rows.insert((key, local_row), line);
                inserted = true;
            }
        }

        for (block_id, block_gen, ids, decoded) in batch.images {
            for id in ids {
                self.in_flight_images.remove(&(block_id, block_gen, id));
            }

            for item in decoded {
                self.images.insert_decoded(block_id, item);
                inserted = true;
            }
        }

        inserted
    }
}

/// Mutable rendering caches shared across elements within one `TerminalPane` via `Rc<RefCell<_>>`.
pub struct TerminalRenderState {
    pub frame_cache: TerminalFrameCache,
    pub shaped_cache: ShapedLineCache,
    pub frozen: FrozenCacheBundle,
    pub live_scrollback_rows: TwoGenCache<LiveScrollbackKey, DisplayLine>,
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
            frozen: FrozenCacheBundle::new(release),
            live_scrollback_rows: TwoGenCache::with_byte_estimator(
                LIVE_SCROLLBACK_CACHE_GEN_LIMIT,
                DisplayLine::estimated_bytes,
            ),
            last_live_scrollback_request: None,
            hit_map: FrozenHitMap::default(),
            last_pty_size: None,
            last_cell: CellMetrics::default(),
            font_key: None,
        }
    }

    pub fn invalidate_theme(&mut self) {
        self.frame_cache.invalidate_theme();
        self.frozen.invalidate_rows();
        self.live_scrollback_rows.clear();
    }

    pub fn has_releasable_caches(&self) -> bool {
        self.frame_cache.has_allocated_capacity()
            || self.shaped_cache.has_allocated_capacity()
            || self.frozen.has_allocated_row_capacity()
            || self.live_scrollback_rows.capacity() > 0
            || self.last_live_scrollback_request.is_some()
    }

    /// Releases transient row and shaped-line caches (including backing table capacity) once a
    /// hidden terminal passes its grace period.
    pub fn release_hidden_caches(&mut self) {
        self.frame_cache.clear_and_release();
        self.shaped_cache.clear_and_release();
        self.frozen.release_rows();
        self.live_scrollback_rows.clear_and_release();
        self.last_live_scrollback_request = None;
    }

    pub fn estimated_memory_bytes(&self) -> (usize, usize) {
        let history_ui = self
            .frame_cache
            .estimated_bytes()
            .saturating_add(self.live_scrollback_rows.estimated_bytes())
            .saturating_add(self.live_scrollback_rows.table_capacity_bytes())
            .saturating_add(self.shaped_cache.estimated_bytes());

        (history_ui, self.frozen.estimated_bytes())
    }

    pub fn sync_font(&mut self, config: &TerminalConfig, window: &mut Window) -> CellMetrics {
        let next = (
            config.font_family.clone(),
            config.font_size.to_bits(),
            config.line_height.to_bits(),
        );

        if self.font_key.as_ref() != Some(&next) {
            self.last_cell = CellMetrics::measure(config, window);
            self.shaped_cache.invalidate_font();
            self.font_key = Some(next);
        }

        self.last_cell
    }

    fn sync_prepaint(
        &mut self,
        config: &TerminalConfig,
        bounds: Bounds<Pixels>,
        session: &TerminalSession,
        window: &mut Window,
    ) -> CellMetrics {
        let measured = self.sync_font(config, window);
        let pty = measured
            .grid_size_for_bounds(f32::from(bounds.size.width), f32::from(bounds.size.height));

        if self.last_pty_size != Some(pty) {
            self.last_pty_size = Some(pty);
            session.resize(pty);
        }

        measured
    }
}

struct PaintSlice {
    cell: CellMetrics,
    origin_x: f32,
    origin_y: f32,
    visible_rows: Range<usize>,
    unified_start: usize,
    clip_bounds: Bounds<Pixels>,
}

/// Immutable per-frame visual snapshot shared by `TerminalCanvasShell` and list items via `Rc`.
pub struct TerminalPaintInput {
    pub pane: Entity<TerminalPane>,
    pub focus_handle: FocusHandle,
    pub session: TerminalSession,
    pub frame: Arc<PublishedFrame>,
    pub config: TerminalConfig,
    pub style: RowPaintStyle,
    pub focused: bool,
    pub render_state: Rc<RefCell<TerminalRenderState>>,
    pub generations: Rc<RefCell<GenerationStore>>,
}

impl TerminalPaintInput {
    fn row_surface(&self, slice: &PaintSlice, cols: u16) -> RowSurface<'_> {
        RowSurface {
            origin_x: slice.origin_x,
            origin_y: slice.origin_y,
            unified_start: slice.unified_start,
            cell: slice.cell,
            cols,
            clip_bounds: slice.clip_bounds,
            style: &self.style,
        }
    }

    /// Shared 6-layer live terminal painter for both `ClassicGrid` (0 scrollback) and `BlockList`.
    fn paint_live_rows(
        &self,
        slice: &PaintSlice,
        scrollback_rows: usize,
        state: &mut TerminalRenderState,
        generations: &GenerationStore,
        window: &mut Window,
        cx: &mut App,
    ) {
        let frame = &self.frame;
        let surface = self.row_surface(slice, frame.cols);
        let active_origin_y = slice.origin_y + scrollback_rows as f32 * slice.cell.height_px;
        let sb_range = slice.visible_rows.start.min(scrollback_rows)
            ..slice.visible_rows.end.min(scrollback_rows);

        let active_range = slice
            .visible_rows
            .start
            .saturating_sub(scrollback_rows)
            .min(frame.rows_data.len())
            ..slice
                .visible_rows
                .end
                .saturating_sub(scrollback_rows)
                .min(frame.rows_data.len());

        let sb_built: Vec<(usize, DisplayLine)> = sb_range
            .filter_map(|local_row| {
                let sb = &frame.live_scrollback;
                let snap = sb.row(local_row)?;
                let (fg, bg) = (frame.colors.fg, frame.colors.bg);
                let key = (sb.epoch, local_row, snap.version, fg, bg);

                let display = state
                    .live_scrollback_rows
                    .get_promoted(key)
                    .cloned()
                    .unwrap_or_else(|| {
                        let built = build_display_line(snap, sb.cols.max(frame.cols), fg, bg, None);
                        state.live_scrollback_rows.insert(key, built.clone());
                        built
                    });

                Some((local_row, display))
            })
            .collect();

        let display_lines = state
            .frame_cache
            .sync_frame(frame, &self.style.theme, self.focused);

        let all_rows = || {
            sb_built.iter().map(|(r, l)| (*r, l)).chain(
                active_range
                    .clone()
                    .filter_map(|i| display_lines.get(i).map(|l| (scrollback_rows + i, l))),
            )
        };

        let paint_kitty = |layer, window: &mut Window| {
            surface.paint_live_kitty_layer(
                &frame.placements,
                layer,
                generations,
                active_origin_y,
                window,
            );
        };

        // Layers 1-3: Kitty below-bg, batched row backgrounds/highlights, Kitty below-text.
        paint_kitty(KittyZLayer::BelowBackground, window);

        surface.paint_backgrounds(
            all_rows(),
            |row| SearchMatchLocation::LiveViewport { row },
            window,
        );

        paint_kitty(KittyZLayer::BelowText, window);

        // Layer 4: Shaped text, vector glyphs, decorations, and virtual placeholder images.
        surface.paint_foregrounds(all_rows(), &mut state.shaped_cache, window, cx);

        let raw_rows = sb_built
            .iter()
            .filter_map(|(r, _)| frame.live_scrollback.row(*r).map(|raw| (*r, raw)))
            .chain(
                active_range
                    .clone()
                    .filter_map(|i| frame.row(i).map(|raw| (scrollback_rows + i, raw))),
            );
        surface.paint_virtual_placeholders(raw_rows, &frame.placements, generations, window);

        // Layer 5: Cursor.
        let cursor_row = frame.cursor.row as usize;

        if scrollback_rows == 0 || active_range.contains(&cursor_row) {
            let occupied = frame
                .row(cursor_row)
                .is_some_and(|r| r.cells.iter().any(|c| c.col == frame.cursor.col));
            let color = frame
                .colors
                .cursor
                .map_or(self.style.theme.cursor, |c| rgb_to_hsla(c, 1.0));

            surface.paint_cursor(
                &frame.cursor,
                active_origin_y,
                color,
                self.focused,
                occupied,
                window,
            );
        }

        // Layer 6: Kitty images above text.
        paint_kitty(KittyZLayer::AboveText, window);
    }

    fn paint_frozen_block(
        &self,
        slice: &PaintSlice,
        entry: &BlockEntry,
        state: &mut TerminalRenderState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (block_id, block_gen) = (entry.handle.id(), entry.handle.generation());

        let built = state.frozen.collect_visible_rows(
            entry,
            &slice.visible_rows,
            self.frame.colors.fg,
            self.frame.colors.bg,
        );

        let cols = state
            .frozen
            .block_cols
            .get(&(block_id, block_gen))
            .copied()
            .unwrap_or(self.frame.cols);
        let surface = self.row_surface(slice, cols);

        surface.paint_backgrounds(
            built.iter().map(|(r, l)| (*r, l)),
            |row| SearchMatchLocation::FrozenBlock { block_id, row },
            window,
        );

        surface.paint_foregrounds(
            built.iter().map(|(r, l)| (*r, l)),
            &mut state.shaped_cache,
            window,
            cx,
        );

        if !entry.placements.is_empty() {
            let mut missing_ids = Vec::new();

            surface.paint_frozen_images(
                block_id,
                &entry.placements,
                &mut state.frozen.images,
                &mut missing_ids,
                window,
            );

            state
                .frozen
                .enqueue_image_fetches(entry.handle, missing_ids);
        }
    }
}

struct CatalogBlock {
    entry: BlockEntry,
    line_offset: usize,
    header: Option<SharedString>,
}

/// Cached immutable catalog of frozen command blocks, prefix line offsets, and formatted headers.
pub struct BlockCatalogSnapshot {
    key: (u64, usize, u64, usize),
    items: Vec<CatalogBlock>,
    frozen_total_rows: usize,
}

impl BlockCatalogSnapshot {
    fn key_for(blocks: &BlockSnapshot) -> (u64, usize, u64, usize) {
        (
            blocks.history_epoch(),
            blocks.entries().len(),
            blocks.evicted_items(),
            blocks.total_bytes(),
        )
    }

    pub fn from_snapshot(blocks: &BlockSnapshot) -> Self {
        let mut acc = 0usize;

        let items = blocks
            .entries()
            .iter()
            .map(|entry| {
                let line_offset = acc;
                acc += entry.rows;

                CatalogBlock {
                    header: format_block_header_text(entry).map(SharedString::from),
                    entry: entry.clone(),
                    line_offset,
                }
            })
            .collect();

        Self {
            key: Self::key_for(blocks),
            items,
            frozen_total_rows: acc,
        }
    }

    pub fn matches(&self, blocks: &BlockSnapshot) -> bool {
        self.key == Self::key_for(blocks)
    }
}

struct BlockListFrameSnapshot {
    catalog: Rc<BlockCatalogSnapshot>,
    live_rows: usize,
    live_scrollback_rows: usize,
    has_active_command: bool,
}

enum CanvasContent {
    Grid,
    BlockList(AnyElement),
}

/// Unified terminal canvas element handling both `ClassicGrid` (0 frozen blocks with
/// bottom-slack prompt positioning) and `BlockList` (virtualized command blocks + live item).
pub struct TerminalCanvasShell {
    input: Rc<TerminalPaintInput>,
    content: CanvasContent,
}

impl TerminalCanvasShell {
    pub fn grid(input: Rc<TerminalPaintInput>) -> Self {
        Self {
            input,
            content: CanvasContent::Grid,
        }
    }

    pub fn block_list(
        input: Rc<TerminalPaintInput>,
        list_state: ListState,
        catalog: Rc<BlockCatalogSnapshot>,
        live_rows: usize,
        has_active_command: bool,
    ) -> Self {
        let snapshot = Rc::new(BlockListFrameSnapshot {
            catalog,
            live_rows,
            live_scrollback_rows: input.frame.live_scrollback_rows(),
            has_active_command,
        });

        let item_input = Rc::clone(&input);

        let list_el = list(list_state, move |item_ix, _, _| {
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
            content: CanvasContent::BlockList(list_el),
        }
    }
}

impl Element for TerminalCanvasShell {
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
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let child = match &mut self.content {
            CanvasContent::Grid => None,
            CanvasContent::BlockList(el) => Some(el.request_layout(window, cx)),
        };

        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();

        (window.request_layout(style, child, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let is_grid = matches!(self.content, CanvasContent::Grid);

        let mode = if is_grid {
            ViewportMode::ClassicGrid
        } else {
            ViewportMode::BlockList
        };

        let (cell, live_origin_y) = {
            let mut state = self.input.render_state.borrow_mut();
            let cell = state.sync_prepaint(&self.input.config, bounds, &self.input.session, window);
            state.hit_map.reset_for_frame(bounds, cell, mode);

            let origin_y = if is_grid {
                let f = &self.input.frame;

                let slack = if f.alt_screen {
                    0.0
                } else {
                    bottom_slack(
                        self.input.config.prompt_position,
                        f.scrollbar.total > f.scrollbar.len,
                        usize::from(f.rows),
                        used_live_rows(f),
                        cell.height_px,
                        state.hit_map.content_height,
                    )
                };

                let y = state.hit_map.content_top + slack;
                state.hit_map.live_origin_y = y;
                state
                    .hit_map
                    .push_rows(0..f.rows_data.len(), y, 0, None, f.cols);

                y
            } else {
                state.hit_map.live_origin_y
            };

            (cell, origin_y)
        };

        if let CanvasContent::BlockList(list_el) = &mut self.content {
            list_el.prepaint(window, cx);
        }

        (cell, live_origin_y)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = &self.input.style.theme;

        let bg = self
            .input
            .frame
            .colors
            .bg_override
            .map_or(theme.background, |c| rgb_to_hsla(c, 1.0));
        window.paint_quad(fill(bounds, bg));

        match &mut self.content {
            CanvasContent::Grid => {
                let (cell, origin_y) = *prepaint;

                let slice = PaintSlice {
                    cell,
                    origin_x: f32::from(bounds.left()) + TERMINAL_PADDING_X,
                    origin_y,
                    visible_rows: 0..self.input.frame.rows_data.len(),
                    unified_start: 0,
                    clip_bounds: bounds,
                };

                let mut state = self.input.render_state.borrow_mut();
                let generations = self.input.generations.borrow();
                window.with_content_mask(Some(ContentMask::new(bounds)), |window| {
                    self.input
                        .paint_live_rows(&slice, 0, &mut state, &generations, window, cx);
                });
            }
            CanvasContent::BlockList(list_el) => {
                paint_block_separators(
                    &self.input.render_state.borrow().hit_map.chrome,
                    bounds,
                    theme,
                    window,
                );

                let modes = self.input.frame.modes;

                if modes.mouse_reporting_active() {
                    let pane = self.input.pane.clone();

                    window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture
                            && bounds.contains(&event.position)
                            && PaneController::should_report_mouse(modes, event.modifiers.shift)
                        {
                            pane.update(cx, |this, cx| this.handle_scroll_wheel(event, window, cx));
                        }
                    });
                }

                list_el.paint(window, cx);

                // Flush frozen cache misses onto a deferred worker pass outside `paint()`.
                let pending = self
                    .input
                    .render_state
                    .borrow_mut()
                    .frozen
                    .take_pending_fetches();

                if !pending.is_empty() {
                    let pane_weak = self.input.pane.downgrade();
                    cx.defer(move |cx| {
                        let _ = pane_weak
                            .update(cx, |pane, cx| pane.dispatch_frozen_fetches(pending, cx));
                    });
                }

                let mut state = self.input.render_state.borrow_mut();
                let s = &mut *state;

                paint_block_chrome_foreground(
                    &s.hit_map.chrome,
                    bounds,
                    theme,
                    &self.input.style.base_run.font,
                    &mut s.shaped_cache,
                    window,
                    cx,
                );
            }
        }

        window.handle_input(
            &self.input.focus_handle,
            ElementInputHandler::new(bounds, self.input.pane.clone()),
            cx,
        );
    }
}

struct BlockListItemElement {
    item_ix: usize,
    input: Rc<TerminalPaintInput>,
    snapshot: Rc<BlockListFrameSnapshot>,
}

struct BlockItemPrepaint {
    is_live: bool,
    cell: CellMetrics,
    visible_rows: Range<usize>,
    content_top: f32,
    unified_start: usize,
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
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let cell_h = self.input.render_state.borrow().last_cell.height_px;

        let rows = self
            .snapshot
            .catalog
            .items
            .get(self.item_ix)
            .map_or(self.snapshot.live_rows, |item| item.entry.rows);

        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = px(block_item_px(rows, cell_h)).into();

        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        let mut state = self.input.render_state.borrow_mut();
        let cell = state.last_cell;
        let bounds_top = f32::from(bounds.top());
        let content_top = bounds_top + ITEM_PAD_ROWS * cell.height_px;
        let item_top_in_vp = bounds_top - state.hit_map.pane_top(bounds_top);
        let pane_height = state.hit_map.pane_height(f32::from(bounds.size.height));
        let catalog_item = self.snapshot.catalog.items.get(self.item_ix);
        let is_live = catalog_item.is_none();

        let (total_rows, unified_start, block_id, accent, header) = match catalog_item {
            Some(item) => (
                item.entry.rows,
                item.line_offset,
                Some(item.entry.handle.id()),
                frozen_item_accent(&item.entry.meta, &self.input.style.theme),
                item.header.clone(),
            ),
            None => {
                state.hit_map.live_origin_y =
                    content_top + self.snapshot.live_scrollback_rows as f32 * cell.height_px;

                let accent = if self.snapshot.has_active_command {
                    self.input.style.theme.block_running
                } else {
                    self.input.style.theme.block_input
                };

                (
                    self.snapshot.live_rows,
                    self.snapshot.catalog.frozen_total_rows,
                    None,
                    accent,
                    None,
                )
            }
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

        state.hit_map.push_rows(
            row_range.clone(),
            content_top,
            unified_start,
            block_id,
            self.input.frame.cols,
        );

        state.hit_map.chrome.push(BlockChrome {
            block_id,
            item_ix: self.item_ix,
            top: bounds_top,
            bottom: f32::from(bounds.bottom()),
            accent,
            header,
        });

        BlockItemPrepaint {
            is_live,
            cell,
            visible_rows: row_range,
            content_top,
            unified_start,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut state = self.input.render_state.borrow_mut();

        let slice = PaintSlice {
            cell: prepaint.cell,
            origin_x: f32::from(bounds.left()) + TERMINAL_PADDING_X,
            origin_y: prepaint.content_top,
            visible_rows: prepaint.visible_rows.clone(),
            unified_start: prepaint.unified_start,
            clip_bounds: state.hit_map.pane_bounds.unwrap_or(bounds),
        };

        if prepaint.is_live {
            let generations = self.input.generations.borrow();

            self.input.paint_live_rows(
                &slice,
                self.snapshot.live_scrollback_rows,
                &mut state,
                &generations,
                window,
                cx,
            );
        } else {
            let entry = &self.snapshot.catalog.items[self.item_ix].entry;
            self.input
                .paint_frozen_block(&slice, entry, &mut state, window, cx);
        }
    }
}

/// Computes the height-driving row count of the trailing live item inside `TerminalCanvasShell`.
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
    let (vis_start, vis_end) = (
        visible_row_range.start.min(scrollback_rows),
        visible_row_range.end.min(scrollback_rows),
    );

    if scrollback_rows == 0 || vis_start >= vis_end {
        if state.last_live_scrollback_request.take().is_some() {
            session.set_live_scrollback_window(None);
        }
        return;
    }

    let (sb_start, sb_end) = (sb.start_row, sb.end_row());

    let needs_fetch = vis_start < sb_start
        || vis_end > sb_end
        || (vis_start > 0 && vis_start.saturating_sub(LIVE_SCROLLBACK_REFETCH_MARGIN) < sb_start)
        || (vis_end < scrollback_rows
            && vis_end.saturating_add(LIVE_SCROLLBACK_REFETCH_MARGIN) > sb_end);

    if !needs_fetch {
        return;
    }

    let desired = vis_start.saturating_sub(LIVE_SCROLLBACK_OVERSCAN)
        ..vis_end
            .saturating_add(LIVE_SCROLLBACK_OVERSCAN)
            .min(scrollback_rows);
    let key = (desired.clone(), sb.epoch);

    if state.last_live_scrollback_request.as_ref() != Some(&key) {
        state.last_live_scrollback_request = Some(key);
        session.set_live_scrollback_window(Some(desired));
    }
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
