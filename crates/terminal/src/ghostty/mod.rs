pub use crate::ghostty::block::{BlockHandle, BlockReader, BlockRef};
pub use crate::ghostty::error::{VtError, VtResult};
pub use crate::ghostty::key_encoder::{
    KeyAction, KeyEncoder, KeyInput, OptionAsAlt, TerminalKey, TerminalModifiers,
};
pub use crate::ghostty::kitty::{
    BlockPlacement, GraphicData, GraphicId, ImageDelta, IncompletePlacement, PLACEHOLDER,
    PixelFormat, PlaceholderRun, RunGeometry, SnapshotPlacement, compute_run_geometry,
};
pub use crate::ghostty::mouse_encoder::{
    MouseAction, MouseButton, MouseEncoder, MouseEventInput, encode_focus,
};
pub use crate::ghostty::paste::{
    PasteOutcome, encode_paste, format_shell_command_for_input, is_paste_safe,
};
pub use crate::ghostty::types::{
    CellFlags, CellStyle, CellText, CellWide, ClipboardKind, ColorsSnapshot, CursorShape,
    CursorSnapshot, HyperlinkSpan, ProgressReport, ProgressState, RawPalette, Rgb, RowMeta,
    ScrollbarInfo, SnapshotRow, TerminalCell, TerminalModes, TerminalPalette, UnderlineStyle,
};

/// Ghostty packed VT mode tags (DEC private raw number, ANSI mode sets bit 15).
pub mod mode {
    pub const CURSOR_KEYS: u16 = 1;
    pub const INSERT: u16 = 4 | 0x8000;
    pub const WRAPAROUND: u16 = 7;
    pub const CURSOR_VISIBLE: u16 = 25;
    pub const KEYPAD_KEYS: u16 = 66;
    pub const MOUSE_NORMAL: u16 = 1000;
    pub const MOUSE_BUTTON: u16 = 1002;
    pub const MOUSE_ANY: u16 = 1003;
    pub const FOCUS_EVENT: u16 = 1004;
    pub const MOUSE_UTF8: u16 = 1005;
    pub const MOUSE_SGR: u16 = 1006;
    pub const MOUSE_ALTERNATE_SCROLL: u16 = 1007;
    pub const MOUSE_URXVT: u16 = 1015;
    pub const MOUSE_SGR_PIXELS: u16 = 1016;
    pub const ALT_ESC_PREFIX: u16 = 1036;
    pub const ALT_SCREEN: u16 = 1049;
    pub const BRACKETED_PASTE: u16 = 2004;
    pub const SYNC_OUTPUT: u16 = 2026;
}

mod block;
mod callbacks;
mod error;
mod format;
mod grid_read;
mod key_encoder;
mod kitty;
mod mouse_encoder;
mod paste;
mod render_extract;
mod types;

use std::path::PathBuf;
use std::sync::Arc;
use std::{mem, ptr, slice};

use libghostty_vt_sys::{
    ColorRgb as VtColorRgb, FormatterFormat as VtFormatterFormat,
    FormatterTerminalExtra as VtFormatterTerminalExtra, GridRef as VtGridRef,
    KITTY_KEY_DISAMBIGUATE, KITTY_KEY_REPORT_ALL, KITTY_KEY_REPORT_ALTERNATES,
    KITTY_KEY_REPORT_ASSOCIATED, KITTY_KEY_REPORT_EVENTS, KittyGraphics as VtKittyGraphics,
    Point as VtPoint, PointCoordinate as VtPointCoordinate, PointTag as VtPointTag,
    PointValue as VtPointValue, Result as VtResultCode, Selection as VtSelection,
    String as VtString, Terminal as VtTerminal, TerminalCursorStyle as VtTerminalCursorStyle,
    TerminalData as VtTerminalData, TerminalModeConfig as VtTerminalModeConfig,
    TerminalOption as VtTerminalOption, TerminalScrollViewport as VtTerminalScrollViewport,
    TerminalScrollViewportTag as VtTerminalScrollViewportTag,
    TerminalScrollViewportValue as VtTerminalScrollViewportValue,
    TerminalScrollbar as VtTerminalScrollbar, ghostty_kitty_graphics_image,
    ghostty_terminal_block_at, ghostty_terminal_block_count, ghostty_terminal_block_row_count,
    ghostty_terminal_blocks_bytes, ghostty_terminal_clear_blocks, ghostty_terminal_finish_block,
    ghostty_terminal_free, ghostty_terminal_get, ghostty_terminal_grid_ref, ghostty_terminal_new,
    ghostty_terminal_point_from_grid_ref, ghostty_terminal_remove_block, ghostty_terminal_resize,
    ghostty_terminal_scroll_viewport, ghostty_terminal_set, ghostty_terminal_vt_write,
    sized as vt_sized,
};
use nmt_protocol::terminal::{
    TERMINAL_BLOCK_BUDGET_DEFAULT_BYTES, TERMINAL_KITTY_STORAGE_LIMIT_BYTES,
    TERMINAL_SCROLLBACK_DEFAULT_BYTES,
};

use crate::ghostty::block::BlockSetLifetime;
use crate::ghostty::callbacks::{Callbacks, install_callbacks, register_png_decoder};
use crate::ghostty::format::{format_terminal, full_state_extra};
use crate::ghostty::grid_read::{read_grid_ref_row, row_is_blank};
use crate::ghostty::kitty::{KittyState, set_kitty_storage_limit};
use crate::ghostty::paste::paste_into_terminal;
use crate::ghostty::render_extract::RenderStateReader;
use crate::pty::USES_CONPTY;

/// Extracted live-viewport frame bundle returned by `GhosttyTerminal::extract_frame`.
pub(crate) struct ExtractedFrame {
    pub rows: Vec<Arc<SnapshotRow>>,
    pub cursor: CursorSnapshot,
    pub colors: ColorsSnapshot,
    pub placements: Vec<SnapshotPlacement>,
    pub scrollbar: ScrollbarInfo,
    pub palette: RawPalette,
}

/// Construction parameters for `GhosttyTerminal` with bounded memory budgets.
#[derive(Clone, Debug)]
pub struct TerminalInitConfig {
    pub cols: u16,
    pub rows: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    pub scrollback_bytes: usize,
    pub block_budget_bytes: usize,
    pub kitty_storage_limit_bytes: usize,
    pub enable_conpty_grapheme_clustering: bool,
    pub palette: TerminalPalette,
}

impl Default for TerminalInitConfig {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            cell_width_px: 8,
            cell_height_px: 16,
            scrollback_bytes: TERMINAL_SCROLLBACK_DEFAULT_BYTES,
            block_budget_bytes: TERMINAL_BLOCK_BUDGET_DEFAULT_BYTES,
            kitty_storage_limit_bytes: TERMINAL_KITTY_STORAGE_LIMIT_BYTES,
            enable_conpty_grapheme_clustering: USES_CONPTY,
            palette: TerminalPalette::default(),
        }
    }
}

/// Single-owner wrapper around `libghostty-vt` (`Send`, `!Sync`).
pub struct GhosttyTerminal {
    terminal: VtTerminal,
    render: RenderStateReader,
    kitty: KittyState,
    key_encoder: KeyEncoder,
    mouse_encoder: MouseEncoder,
    cols: u16,
    rows: u16,
    palette_epoch: u64,
    block_lifetime: Arc<BlockSetLifetime>,
    // Owned behind a Box so its userdata pointer stays stable; dropped after
    // `Drop::drop` calls `ghostty_terminal_free`.
    callbacks: Box<Callbacks>,
    scrollbar_override: Option<ScrollbarInfo>,
    override_stale: bool,
}

unsafe impl Send for GhosttyTerminal {}

impl Drop for GhosttyTerminal {
    fn drop(&mut self) {
        // Drain any cross-thread BlockRefs before freeing the terminal and its BlockSet.
        self.block_lifetime.close_and_wait();

        unsafe { ghostty_terminal_free(self.terminal) };
    }
}

impl GhosttyTerminal {
    pub fn new(config: TerminalInitConfig) -> VtResult<Self> {
        if config.cols == 0 || config.rows == 0 {
            return Err(VtError::InvalidValue);
        }

        let mut terminal = ptr::null_mut();

        VtError::from_code(unsafe {
            ghostty_terminal_new(ptr::null(), &mut terminal, config.cols, config.rows)
        })?;

        let cleanup_on_err = |term: VtTerminal| unsafe { ghostty_terminal_free(term) };

        if let Err(err) = VtError::from_code(unsafe {
            ghostty_terminal_set(
                terminal,
                VtTerminalOption::SCROLLBACK_MAX_BYTES,
                (&config.scrollback_bytes as *const usize).cast(),
            )
        }) {
            cleanup_on_err(terminal);

            return Err(err);
        }

        if let Err(err) = VtError::from_code(unsafe {
            ghostty_terminal_set(
                terminal,
                VtTerminalOption::BLOCK_BUDGET_BYTES,
                (&config.block_budget_bytes as *const usize).cast(),
            )
        }) {
            cleanup_on_err(terminal);

            return Err(err);
        }

        let render = match RenderStateReader::new(config.cols, config.rows) {
            Ok(reader) => reader,
            Err(err) => {
                cleanup_on_err(terminal);

                return Err(err);
            }
        };

        let kitty = match KittyState::new() {
            Ok(state) => state,
            Err(err) => {
                cleanup_on_err(terminal);

                return Err(err);
            }
        };

        let key_encoder = match KeyEncoder::new() {
            Ok(enc) => enc,
            Err(err) => {
                cleanup_on_err(terminal);

                return Err(err);
            }
        };

        let mouse_encoder = match MouseEncoder::new() {
            Ok(enc) => enc,
            Err(err) => {
                cleanup_on_err(terminal);

                return Err(err);
            }
        };

        // Seed non-zero pixel cell metrics immediately so Kitty placements compute
        // valid grid sizes before the first UI layout resize arrives.
        if let Err(err) = VtError::from_code(unsafe {
            ghostty_terminal_resize(
                terminal,
                config.cols,
                config.rows,
                config.cell_width_px.max(1),
                config.cell_height_px.max(1),
            )
        }) {
            cleanup_on_err(terminal);

            return Err(err);
        }

        register_png_decoder();
        set_kitty_storage_limit(terminal, config.kitty_storage_limit_bytes as u64);

        let callbacks = unsafe { install_callbacks(terminal) };

        if config.enable_conpty_grapheme_clustering {
            // Align grapheme width measurement with ConPTY's permanent mode 2027.
            let seq = b"\x1b[?2027h";

            unsafe {
                ghostty_terminal_vt_write(terminal, seq.as_ptr(), seq.len());
            }
        }

        let initial_palette = config.palette.to_256_vt_palette();
        let block_lifetime = Arc::new(BlockSetLifetime::new(terminal, initial_palette));

        let mut instance = Self {
            terminal,
            render,
            kitty,
            key_encoder,
            mouse_encoder,
            cols: config.cols,
            rows: config.rows,
            palette_epoch: 0,
            block_lifetime,
            callbacks,
            scrollbar_override: None,
            override_stale: false,
        };

        instance.set_palette(&config.palette);

        Ok(instance)
    }

    /// Returns a cloneable, thread-safe reader for frozen blocks.
    pub fn block_reader(&self) -> BlockReader {
        BlockReader::new(Arc::clone(&self.block_lifetime))
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn write_vt(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        unsafe { ghostty_terminal_vt_write(self.terminal, data.as_ptr(), data.len()) };

        if self.scrollbar_override.is_some() {
            self.override_stale = true;
        }
    }

    pub fn set_palette(&mut self, palette: &TerminalPalette) {
        let fg = palette.foreground.to_vt();
        let bg = palette.background.to_vt();
        let cursor = palette.cursor.to_vt();
        let raw_palette = palette.to_256_vt_palette();

        unsafe {
            ghostty_terminal_set(
                self.terminal,
                VtTerminalOption::COLOR_FOREGROUND,
                (&fg as *const VtColorRgb).cast(),
            );

            ghostty_terminal_set(
                self.terminal,
                VtTerminalOption::COLOR_BACKGROUND,
                (&bg as *const VtColorRgb).cast(),
            );

            ghostty_terminal_set(
                self.terminal,
                VtTerminalOption::COLOR_CURSOR,
                (&cursor as *const VtColorRgb).cast(),
            );

            ghostty_terminal_set(
                self.terminal,
                VtTerminalOption::COLOR_PALETTE,
                raw_palette.as_ptr().cast(),
            );
        }

        self.palette_epoch = self.palette_epoch.wrapping_add(1);

        self.block_lifetime.update_palette(raw_palette);
    }

    pub fn set_default_cursor_shape(&mut self, shape: CursorShape) -> VtResult<()> {
        let style = match shape {
            CursorShape::Bar => VtTerminalCursorStyle::BAR,
            CursorShape::Underline => VtTerminalCursorStyle::UNDERLINE,
            CursorShape::Block | CursorShape::Hidden => VtTerminalCursorStyle::BLOCK,
        };

        VtError::from_code(unsafe {
            ghostty_terminal_set(
                self.terminal,
                VtTerminalOption::DEFAULT_CURSOR_STYLE,
                (&style as *const VtTerminalCursorStyle::Type).cast(),
            )
        })
    }

    pub fn color_palette(&self) -> RawPalette {
        let mut palette = [VtColorRgb::default(); 256];

        unsafe {
            let _ = ghostty_terminal_get(
                self.terminal,
                VtTerminalData::COLOR_PALETTE,
                palette.as_mut_ptr().cast(),
            );
        }

        palette
    }

    pub fn mode(&self, id: u16) -> bool {
        let mut config = VtTerminalModeConfig {
            mode: id,
            value: false,
        };

        let ok = unsafe {
            ghostty_terminal_get(
                self.terminal,
                VtTerminalData::MODE,
                (&mut config as *mut VtTerminalModeConfig).cast(),
            )
        };

        ok == VtResultCode::SUCCESS && config.value
    }

    pub fn read_modes(&self) -> TerminalModes {
        let mut modes = TerminalModes::empty();

        modes.set(TerminalModes::SHOW_CURSOR, self.mode(mode::CURSOR_VISIBLE));
        modes.set(TerminalModes::APP_CURSOR, self.mode(mode::CURSOR_KEYS));
        modes.set(TerminalModes::APP_KEYPAD, self.mode(mode::KEYPAD_KEYS));

        modes.set(
            TerminalModes::MOUSE_REPORT_CLICK,
            self.mode(mode::MOUSE_NORMAL),
        );

        modes.set(TerminalModes::MOUSE_DRAG, self.mode(mode::MOUSE_BUTTON));
        modes.set(TerminalModes::MOUSE_MOTION, self.mode(mode::MOUSE_ANY));
        modes.set(TerminalModes::SGR_MOUSE, self.mode(mode::MOUSE_SGR));
        modes.set(TerminalModes::UTF8_MOUSE, self.mode(mode::MOUSE_UTF8));
        modes.set(TerminalModes::URXVT_MOUSE, self.mode(mode::MOUSE_URXVT));

        modes.set(
            TerminalModes::SGR_PIXELS_MOUSE,
            self.mode(mode::MOUSE_SGR_PIXELS),
        );

        modes.set(
            TerminalModes::ALTERNATE_SCROLL,
            self.mode(mode::MOUSE_ALTERNATE_SCROLL),
        );

        modes.set(
            TerminalModes::BRACKETED_PASTE,
            self.mode(mode::BRACKETED_PASTE),
        );

        modes.set(TerminalModes::FOCUS_IN_OUT, self.mode(mode::FOCUS_EVENT));
        modes.set(TerminalModes::LINE_WRAP, self.mode(mode::WRAPAROUND));
        modes.set(TerminalModes::INSERT, self.mode(mode::INSERT));
        modes.set(TerminalModes::ALT_SCREEN, self.mode(mode::ALT_SCREEN));

        modes.set(
            TerminalModes::ALT_ESC_PREFIX,
            self.mode(mode::ALT_ESC_PREFIX),
        );

        modes.set(TerminalModes::SYNC_OUTPUT, self.mode(mode::SYNC_OUTPUT));

        let mut kitty_flags: u8 = 0;

        if unsafe {
            ghostty_terminal_get(
                self.terminal,
                VtTerminalData::KITTY_KEYBOARD_FLAGS,
                (&mut kitty_flags as *mut u8).cast(),
            )
        } == VtResultCode::SUCCESS
        {
            modes.set(
                TerminalModes::DISAMBIGUATE_ESC_CODES,
                kitty_flags & KITTY_KEY_DISAMBIGUATE != 0,
            );

            modes.set(
                TerminalModes::REPORT_EVENT_TYPES,
                kitty_flags & KITTY_KEY_REPORT_EVENTS != 0,
            );

            modes.set(
                TerminalModes::REPORT_ALTERNATE_KEYS,
                kitty_flags & KITTY_KEY_REPORT_ALTERNATES != 0,
            );

            modes.set(
                TerminalModes::REPORT_ALL_KEYS_AS_ESC,
                kitty_flags & KITTY_KEY_REPORT_ALL != 0,
            );

            modes.set(
                TerminalModes::REPORT_ASSOCIATED_TEXT,
                kitty_flags & KITTY_KEY_REPORT_ASSOCIATED != 0,
            );
        }

        modes
    }

    pub fn encode_key(&mut self, option_as_alt: OptionAsAlt, input: &KeyInput) -> Option<Vec<u8>> {
        self.key_encoder
            .encode_for_terminal(self.terminal, option_as_alt, input)
    }

    pub fn encode_mouse(&mut self, input: MouseEventInput) -> Option<Vec<u8>> {
        self.mouse_encoder.encode_for_terminal(self.terminal, input)
    }

    pub fn reset_mouse_encoder(&mut self) {
        self.mouse_encoder.reset();
    }

    pub fn paste(&mut self, text: &str, from_clipboard: bool, allow_unsafe: bool) -> PasteOutcome {
        paste_into_terminal(self.terminal, text, from_clipboard, allow_unsafe)
    }

    /// Resizes the terminal grid. Dual-axis changes resize columns first against
    /// the old row count, then rows, avoiding Ghostty's `resizeCols` underflow
    /// when both axes shrink simultaneously.
    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> VtResult<()> {
        if cols == 0 || rows == 0 || cell_width_px == 0 || cell_height_px == 0 {
            return Err(VtError::InvalidValue);
        }

        if cols != self.cols && rows != self.rows {
            VtError::from_code(unsafe {
                ghostty_terminal_resize(
                    self.terminal,
                    cols,
                    self.rows,
                    cell_width_px,
                    cell_height_px,
                )
            })?;
        }

        VtError::from_code(unsafe {
            ghostty_terminal_resize(self.terminal, cols, rows, cell_width_px, cell_height_px)
        })?;

        self.cols = cols;
        self.rows = rows;

        self.update_scrollbar_override();

        Ok(())
    }

    /// Bounded reverse blank scan replacing full-scrollback string formatting.
    /// Pins the viewport to top only when every row at or past `self.rows` is
    /// blank after a resize created trailing blank space.
    fn update_scrollbar_override(&mut self) {
        let was_overridden = self.scrollbar_override.take().is_some();

        self.override_stale = false;

        let raw = self.raw_scrollbar();

        if self.has_only_trailing_blanks(raw) {
            self.scroll_viewport_raw(VtTerminalScrollViewportTag::TOP, 0);

            self.scrollbar_override = Some(ScrollbarInfo {
                total: raw.len,
                offset: 0,
                len: raw.len,
            });
        } else if was_overridden {
            // Restore bottom follow once real content reaches past the first screen.
            self.scroll_viewport_raw(VtTerminalScrollViewportTag::BOTTOM, 0);
        }
    }

    fn has_only_trailing_blanks(&self, raw: ScrollbarInfo) -> bool {
        if raw.total <= raw.len {
            return false;
        }

        let visible_rows = u64::from(self.rows);

        // If scrollback far exceeds one extra screen, real content has scrolled.
        if raw.total > visible_rows.saturating_add(256) {
            return false;
        }

        let total = raw.total as u32;
        let rows_limit = u32::from(self.rows);

        // Reverse scan stops at the first non-blank row past the visible screen.
        for row in (rows_limit..total).rev() {
            let Ok(grid_ref) = self.grid_ref_at(VtPointTag::SCREEN, 0, row) else {
                return false;
            };

            match row_is_blank(grid_ref, self.cols) {
                Ok(true) => continue,
                Ok(false) | Err(_) => return false,
            }
        }

        true
    }

    pub fn scrollbar(&self) -> ScrollbarInfo {
        if let Some(override_info) = self.scrollbar_override {
            return override_info;
        }

        self.raw_scrollbar()
    }

    fn raw_scrollbar(&self) -> ScrollbarInfo {
        let mut sb = VtTerminalScrollbar::default();

        unsafe {
            ghostty_terminal_get(
                self.terminal,
                VtTerminalData::SCROLLBAR,
                (&mut sb as *mut VtTerminalScrollbar).cast(),
            );
        }

        ScrollbarInfo {
            total: sb.total,
            offset: sb.offset,
            len: sb.len,
        }
    }

    pub fn scroll_viewport_delta(&mut self, delta: isize) {
        if self.override_stale {
            self.update_scrollbar_override();
        }

        if self.scrollbar_override.is_some() {
            return;
        }

        self.scroll_viewport_raw(VtTerminalScrollViewportTag::DELTA, delta);
    }

    pub fn scroll_viewport_bottom(&mut self) {
        if self.override_stale {
            self.update_scrollbar_override();
        }

        if self.scrollbar_override.is_some() {
            return;
        }

        self.scroll_viewport_raw(VtTerminalScrollViewportTag::BOTTOM, 0);
    }

    pub fn scroll_viewport_top(&mut self) {
        if self.override_stale {
            self.update_scrollbar_override();
        }

        if self.scrollbar_override.is_some() {
            return;
        }

        self.scroll_viewport_raw(VtTerminalScrollViewportTag::TOP, 0);
    }

    fn scroll_viewport_raw(&mut self, tag: VtTerminalScrollViewportTag::Type, delta: isize) {
        let behavior = VtTerminalScrollViewport {
            tag,
            value: VtTerminalScrollViewportValue { delta },
        };

        unsafe { ghostty_terminal_scroll_viewport(self.terminal, behavior) };
    }

    pub fn take_pty_writes(&mut self) -> Vec<u8> {
        mem::take(&mut self.callbacks.pty_writes)
    }

    pub fn take_bell(&mut self) -> u32 {
        mem::replace(&mut self.callbacks.bell_count, 0)
    }

    pub fn take_clipboard_writes(&mut self) -> Vec<(ClipboardKind, String)> {
        mem::take(&mut self.callbacks.clipboard_writes)
    }

    pub fn take_notifications(&mut self) -> Vec<(String, String)> {
        mem::take(&mut self.callbacks.notifications)
    }

    pub fn take_progress_report(&mut self) -> Option<ProgressReport> {
        self.callbacks.progress.take()
    }

    pub fn progress_active(&self) -> bool {
        self.callbacks.progress_active
    }

    pub fn take_title_change(&mut self) -> Option<String> {
        mem::take(&mut self.callbacks.title_changed).then(|| self.title())
    }

    pub fn take_pwd_change(&mut self) -> Option<String> {
        mem::take(&mut self.callbacks.pwd_changed).then(|| self.read_string(VtTerminalData::PWD))
    }

    pub fn title(&self) -> String {
        self.read_string(VtTerminalData::TITLE)
    }

    pub fn current_directory(&self) -> Option<PathBuf> {
        let pwd = self.read_string(VtTerminalData::PWD);

        if pwd.is_empty() {
            None
        } else {
            Some(pwd_to_path(&pwd))
        }
    }

    pub fn active_cursor_row(&self) -> Option<u16> {
        let mut out: u16 = 0;

        let ok = unsafe {
            ghostty_terminal_get(
                self.terminal,
                VtTerminalData::CURSOR_Y,
                (&mut out as *mut u16).cast(),
            )
        };

        (ok == VtResultCode::SUCCESS).then_some(out)
    }

    pub fn finish_block(&mut self) -> VtResult<Option<BlockHandle>> {
        let mut handle = BlockHandle::default();

        let finished = VtError::optional(unsafe {
            ghostty_terminal_finish_block(self.terminal, &mut handle)
        })?;

        Ok(finished.then_some(handle))
    }

    pub fn clear_blocks(&mut self) {
        unsafe { ghostty_terminal_clear_blocks(self.terminal) }
    }

    pub fn remove_block(&mut self, handle: BlockHandle) -> bool {
        (unsafe { ghostty_terminal_remove_block(self.terminal, handle) }) == VtResultCode::SUCCESS
    }

    pub fn block_count(&self) -> usize {
        unsafe { ghostty_terminal_block_count(self.terminal) }
    }

    pub fn block_at(&self, index: usize) -> Option<BlockHandle> {
        let mut handle = BlockHandle::default();

        (unsafe { ghostty_terminal_block_at(self.terminal, index, &mut handle) }
            == VtResultCode::SUCCESS)
            .then_some(handle)
    }

    pub fn block_row_count(&self, handle: BlockHandle) -> Option<usize> {
        let mut rows: usize = 0;

        (unsafe { ghostty_terminal_block_row_count(self.terminal, handle, &mut rows) }
            == VtResultCode::SUCCESS)
            .then_some(rows)
    }

    pub fn blocks_bytes(&self) -> usize {
        unsafe { ghostty_terminal_blocks_bytes(self.terminal) }
    }

    pub fn set_block_budget_bytes(&mut self, bytes: usize) -> VtResult<()> {
        VtError::from_code(unsafe {
            ghostty_terminal_set(
                self.terminal,
                VtTerminalOption::BLOCK_BUDGET_BYTES,
                (&bytes as *const usize).cast(),
            )
        })
    }

    pub fn set_kitty_storage_limit(&mut self, bytes: u64) {
        set_kitty_storage_limit(self.terminal, bytes);
    }

    pub fn kitty_image_exists(&self, image_id: u32) -> bool {
        let mut graphics: VtKittyGraphics = ptr::null_mut();

        let have = unsafe {
            ghostty_terminal_get(
                self.terminal,
                VtTerminalData::KITTY_GRAPHICS,
                (&mut graphics as *mut VtKittyGraphics).cast(),
            )
        } == VtResultCode::SUCCESS
            && !graphics.is_null();

        have && !unsafe { ghostty_kitty_graphics_image(graphics, image_id) }.is_null()
    }

    pub fn block_placements(&mut self, handle: BlockHandle) -> Vec<BlockPlacement> {
        let Some(block) = self.block_reader().acquire(handle) else {
            return Vec::new();
        };

        self.kitty.block_placements(self.terminal, &block)
    }

    pub fn take_image_deltas(&mut self, placements: &[SnapshotPlacement]) -> ImageDelta {
        self.kitty.take_image_deltas(self.terminal, placements)
    }

    pub fn viewport_top_screen(&self) -> Option<u32> {
        let grid_ref = self.grid_ref_at(VtPointTag::VIEWPORT, 0, 0).ok()?;

        let mut out = VtPointCoordinate::default();

        let found = VtError::optional(unsafe {
            ghostty_terminal_point_from_grid_ref(
                self.terminal,
                &grid_ref,
                VtPointTag::SCREEN,
                &mut out,
            )
        })
        .ok()?;

        found.then_some(out.y)
    }

    pub fn read_screen_row(&self, row: u32, palette: &RawPalette) -> VtResult<Option<SnapshotRow>> {
        let grid_ref = match self.grid_ref_at(VtPointTag::SCREEN, 0, row) {
            Ok(grid_ref) => grid_ref,
            Err(VtError::InvalidValue | VtError::NoValue) => return Ok(None),
            Err(err) => return Err(err),
        };

        read_grid_ref_row(grid_ref, self.cols, palette, 0).map(Some)
    }

    pub fn format_text(
        &mut self,
        selection: Option<&VtSelection>,
        unwrap: bool,
        trim: bool,
    ) -> VtResult<String> {
        format_terminal(
            self.terminal,
            VtFormatterFormat::PLAIN,
            vt_sized!(VtFormatterTerminalExtra),
            selection,
            unwrap,
            trim,
        )
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn format_screen_range(
        &mut self,
        start: (u16, u32),
        end: (u16, u32),
        rectangle: bool,
        unwrap: bool,
        trim: bool,
    ) -> VtResult<String> {
        let start_ref = self.grid_ref_at(VtPointTag::SCREEN, start.0, start.1)?;
        let end_ref = self.grid_ref_at(VtPointTag::SCREEN, end.0, end.1)?;

        let mut sel = vt_sized!(VtSelection);

        sel.start = start_ref;
        sel.end = end_ref;
        sel.rectangle = rectangle;

        self.format_text(Some(&sel), unwrap, trim)
    }

    pub fn format_vt_state(&mut self) -> VtResult<Vec<u8>> {
        format_terminal(
            self.terminal,
            VtFormatterFormat::VT,
            full_state_extra(),
            None,
            false,
            false,
        )
    }

    /// Captures the visible viewport incrementally (skipping clean rows),
    /// cursor state, resolved colors, scrollbar geometry, and Kitty placements.
    pub(crate) fn extract_frame(&mut self) -> VtResult<ExtractedFrame> {
        if self.override_stale {
            self.update_scrollbar_override();
        }

        let palette = self.color_palette();

        // Keep BlockReader's shared palette aligned with any OSC 4 changes.
        self.block_lifetime.update_palette(palette);

        let (rows, cursor, colors) = self.render.extract(
            self.terminal,
            self.cols,
            self.rows,
            &palette,
            self.palette_epoch,
        )?;

        let placements = self.kitty.placements(self.terminal);
        let scrollbar = self.scrollbar();

        Ok(ExtractedFrame {
            rows,
            cursor,
            colors,
            placements,
            scrollbar,
            palette,
        })
    }

    fn grid_ref_at(&self, tag: VtPointTag::Type, x: u16, y: u32) -> VtResult<VtGridRef> {
        let point = VtPoint {
            tag,
            value: VtPointValue {
                coordinate: VtPointCoordinate { x, y },
            },
        };

        let mut grid_ref = VtGridRef::default();

        VtError::from_code(unsafe {
            ghostty_terminal_grid_ref(self.terminal, point, &mut grid_ref)
        })?;

        Ok(grid_ref)
    }

    fn read_string(&self, data: VtTerminalData::Type) -> String {
        let mut value = VtString {
            ptr: ptr::null(),
            len: 0,
        };

        let ok = unsafe {
            ghostty_terminal_get(self.terminal, data, (&mut value as *mut VtString).cast())
        };

        if ok != VtResultCode::SUCCESS || value.ptr.is_null() || value.len == 0 {
            return String::new();
        }

        let bytes = unsafe { slice::from_raw_parts(value.ptr, value.len) };

        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Decodes OSC 7 `file://host/path` URIs into a filesystem path.
pub fn pwd_to_path(pwd: &str) -> PathBuf {
    if let Some(rest) = pwd.strip_prefix("file://")
        && let Some(slash) = rest.find('/')
    {
        let path = &rest[slash..];

        let trimmed = if path.as_bytes().get(2) == Some(&b':') {
            &path[1..]
        } else {
            path
        };

        return PathBuf::from(trimmed);
    }

    PathBuf::from(pwd)
}
