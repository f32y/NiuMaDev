use std::sync::Arc;
use std::{ptr, str};

use libghostty_vt_sys::{
    Buffer as VtBuffer, Cell as VtCell, CellContentTag as VtCellContentTag, CellData as VtCellData,
    CellWide as VtCellWide, ColorRgb as VtColorRgb, CursorStyle as VtCursorStyle,
    PointTag as VtPointTag, RenderState as VtRenderState, RenderStateData as VtRenderStateData,
    RenderStateDirty as VtRenderStateDirty, RenderStateOption as VtRenderStateOption,
    RenderStateRowCells as VtRenderStateRowCells, RenderStateRowCellsData as VtRowCellsData,
    RenderStateRowData as VtRenderStateRowData, RenderStateRowIterator as VtRenderStateRowIterator,
    RenderStateRowOption as VtRenderStateRowOption, Row as VtRow, Style as VtStyle,
    Terminal as VtTerminal, TerminalData as VtTerminalData, ghostty_cell_get_multi,
    ghostty_render_state_free, ghostty_render_state_get, ghostty_render_state_get_multi,
    ghostty_render_state_new, ghostty_render_state_row_cells_free,
    ghostty_render_state_row_cells_get, ghostty_render_state_row_cells_get_multi,
    ghostty_render_state_row_cells_new, ghostty_render_state_row_cells_next,
    ghostty_render_state_row_get, ghostty_render_state_row_iterator_free,
    ghostty_render_state_row_iterator_new, ghostty_render_state_row_iterator_next,
    ghostty_render_state_row_set, ghostty_render_state_set, ghostty_render_state_update,
    ghostty_terminal_get,
};

use crate::ghostty::error::{VtError, VtResult};
use crate::ghostty::grid_read::{
    decode_cell_into_row, read_row_hyperlinks, read_row_meta_flags, terminal_grid_ref,
};
use crate::ghostty::types::{
    CellText, ColorsSnapshot, CursorShape, CursorSnapshot, RawPalette, Rgb, RowMeta, SnapshotRow,
    TerminalCell,
};

/// Incremental reader over Ghostty's `RenderState`.
/// Clean rows (`ROW_DIRTY == false`) skip cell extraction completely and reuse
/// their previous `Arc<SnapshotRow>` across frames.
pub(crate) struct RenderStateReader {
    render_state: VtRenderState,
    row_iter: VtRenderStateRowIterator,
    row_cells: VtRenderStateRowCells,
    cached_rows: Vec<Arc<SnapshotRow>>,
    last_cols: u16,
    content_revision: u64,
    last_palette_epoch: u64,
}

impl Drop for RenderStateReader {
    fn drop(&mut self) {
        unsafe {
            ghostty_render_state_row_cells_free(self.row_cells);
            ghostty_render_state_row_iterator_free(self.row_iter);
            ghostty_render_state_free(self.render_state);
        }
    }
}

impl RenderStateReader {
    pub(crate) fn new(cols: u16, rows: u16) -> VtResult<Self> {
        let mut render_state = ptr::null_mut();
        VtError::from_code(unsafe { ghostty_render_state_new(ptr::null(), &mut render_state) })?;
        let mut row_iter = ptr::null_mut();

        if let Err(err) = VtError::from_code(unsafe {
            ghostty_render_state_row_iterator_new(ptr::null(), &mut row_iter)
        }) {
            unsafe { ghostty_render_state_free(render_state) };
            return Err(err);
        }

        let mut row_cells = ptr::null_mut();

        if let Err(err) = VtError::from_code(unsafe {
            ghostty_render_state_row_cells_new(ptr::null(), &mut row_cells)
        }) {
            unsafe {
                ghostty_render_state_row_iterator_free(row_iter);
                ghostty_render_state_free(render_state);
            }
            return Err(err);
        }

        Ok(Self {
            render_state,
            row_iter,
            row_cells,
            cached_rows: Vec::with_capacity(rows as usize),
            last_cols: cols,
            content_revision: 0,
            last_palette_epoch: u64::MAX,
        })
    }

    /// Updates the render state from `terminal`, skips clean rows, and returns
    /// immutable row snapshots, cursor state, and resolved terminal colors.
    pub(crate) fn extract(
        &mut self,
        terminal: VtTerminal,
        cols: u16,
        rows: u16,
        palette: &RawPalette,
        palette_epoch: u64,
    ) -> VtResult<(Vec<Arc<SnapshotRow>>, CursorSnapshot, ColorsSnapshot)> {
        VtError::from_code(unsafe { ghostty_render_state_update(self.render_state, terminal) })?;

        let dirty = vt_get!(
            ghostty_render_state_get,
            self.render_state,
            VtRenderStateData::DIRTY => VtRenderStateDirty::Type
        )?;

        let rows_usize = rows as usize;
        let force_full = self.cached_rows.len() != rows_usize
            || self.last_cols != cols
            || self.last_palette_epoch != palette_epoch
            || dirty == VtRenderStateDirty::FULL;

        if force_full || dirty != VtRenderStateDirty::FALSE {
            self.content_revision = self.content_revision.wrapping_add(1);
            let revision = self.content_revision;

            if self.cached_rows.len() != rows_usize {
                self.cached_rows
                    .resize_with(rows_usize, || Arc::new(SnapshotRow::default()));
            }

            self.last_cols = cols;
            self.last_palette_epoch = palette_epoch;

            vt_get!(
                ghostty_render_state_get,
                self.render_state,
                VtRenderStateData::ROW_ITERATOR,
                &mut self.row_iter
            )?;

            let mut y = 0usize;

            while unsafe { ghostty_render_state_row_iterator_next(self.row_iter) } {
                let row_dirty = vt_get!(
                    ghostty_render_state_row_get,
                    self.row_iter,
                    VtRenderStateRowData::DIRTY => bool
                )?;

                if (force_full || row_dirty) && y < rows_usize {
                    let row_snapshot =
                        self.extract_dirty_row(terminal, y as u16, cols, palette, revision)?;
                    self.cached_rows[y] = Arc::new(row_snapshot);
                }

                if row_dirty {
                    vt_set!(
                        ghostty_render_state_row_set,
                        self.row_iter,
                        VtRenderStateRowOption::DIRTY,
                        &false
                    )?;
                }

                y += 1;
            }

            vt_set!(
                ghostty_render_state_set,
                self.render_state,
                VtRenderStateOption::DIRTY,
                &VtRenderStateDirty::FALSE
            )?;
        }

        let cursor = self.read_cursor()?;
        let colors = self.read_colors(terminal)?;
        Ok((self.cached_rows.clone(), cursor, colors))
    }

    fn extract_dirty_row(
        &mut self,
        terminal: VtTerminal,
        viewport_y: u16,
        cols: u16,
        palette: &RawPalette,
        version: u64,
    ) -> VtResult<SnapshotRow> {
        let raw_row = vt_get!(
            ghostty_render_state_row_get,
            self.row_iter,
            VtRenderStateRowData::RAW => VtRow
        )?;

        let (wrapped, prompt_start, has_link, virtual_placeholder) = read_row_meta_flags(raw_row)?;

        vt_get!(
            ghostty_render_state_row_get,
            self.row_iter,
            VtRenderStateRowData::CELLS,
            &mut self.row_cells
        )?;

        let mut cells: Vec<TerminalCell> = Vec::with_capacity(cols as usize);
        let mut x = 0u16;

        while unsafe { ghostty_render_state_row_cells_next(self.row_cells) } {
            let (raw_cell, has_styling) = vt_get_multi!(
                ghostty_render_state_row_cells_get_multi,
                self.row_cells,
                raw_cell: VtCell = VtRowCellsData::RAW,
                has_styling: bool = VtRowCellsData::HAS_STYLING,
            )?;

            let (tag, wide_raw, cp) = vt_get_multi!(
                ghostty_cell_get_multi,
                raw_cell,
                tag: VtCellContentTag::Type = VtCellData::CONTENT_TAG,
                wide_raw: VtCellWide::Type = VtCellData::WIDE,
                cp: u32 = VtCellData::CODEPOINT,
            )?;

            let row_cells = self.row_cells;

            decode_cell_into_row(
                x,
                tag,
                cp,
                wide_raw,
                has_styling,
                virtual_placeholder,
                palette,
                || read_cell_grapheme_utf8(row_cells),
                || {
                    vt_get!(
                        ghostty_render_state_row_cells_get,
                        row_cells,
                        VtRowCellsData::STYLE => VtStyle
                    )
                    .ok()
                },
                |_bg_tag| {
                    vt_get!(
                        ghostty_render_state_row_cells_get,
                        row_cells,
                        VtRowCellsData::BG_COLOR => VtColorRgb
                    )
                    .ok()
                    .map(Rgb::from_vt)
                },
                &mut cells,
            );

            x += 1;
        }

        let hyperlinks = if has_link {
            terminal_grid_ref(terminal, VtPointTag::VIEWPORT, 0, u32::from(viewport_y)).map_or_else(
                |_| Vec::new(),
                |grid_ref| read_row_hyperlinks(grid_ref, cols),
            )
        } else {
            Vec::new()
        };

        Ok(SnapshotRow {
            cells,
            meta: RowMeta {
                wrapped,
                prompt_start,
                virtual_placeholder,
                hyperlinks,
            },
            version,
        })
    }

    fn read_cursor(&self) -> VtResult<CursorSnapshot> {
        let (visible, style, has_viewport) = vt_get_multi!(
            ghostty_render_state_get_multi,
            self.render_state,
            visible: bool = VtRenderStateData::CURSOR_VISIBLE,
            style: VtCursorStyle::Type = VtRenderStateData::CURSOR_VISUAL_STYLE,
            has_viewport: bool = VtRenderStateData::CURSOR_VIEWPORT_HAS_VALUE,
        )?;

        let shape = match style {
            VtCursorStyle::BAR => CursorShape::Bar,
            VtCursorStyle::UNDERLINE => CursorShape::Underline,
            _ => CursorShape::Block,
        };

        if !has_viewport {
            return Ok(CursorSnapshot {
                col: 0,
                row: 0,
                visible: false,
                in_viewport: false,
                shape,
            });
        }

        let (col, row) = vt_get_multi!(
            ghostty_render_state_get_multi,
            self.render_state,
            col: u16 = VtRenderStateData::CURSOR_VIEWPORT_X,
            row: u16 = VtRenderStateData::CURSOR_VIEWPORT_Y,
        )?;

        Ok(CursorSnapshot {
            col,
            row,
            visible,
            in_viewport: true,
            shape,
        })
    }

    fn read_colors(&self, terminal: VtTerminal) -> VtResult<ColorsSnapshot> {
        let (fg_vt, bg_vt, has_cursor) = vt_get_multi!(
            ghostty_render_state_get_multi,
            self.render_state,
            fg: VtColorRgb = VtRenderStateData::COLOR_FOREGROUND,
            bg: VtColorRgb = VtRenderStateData::COLOR_BACKGROUND,
            has_cursor: bool = VtRenderStateData::COLOR_CURSOR_HAS_VALUE,
        )?;

        let cursor = if has_cursor {
            Some(Rgb::from_vt(vt_get!(
                ghostty_render_state_get,
                self.render_state,
                VtRenderStateData::COLOR_CURSOR => VtColorRgb
            )?))
        } else {
            None
        };

        let read_term = |data: VtTerminalData::Type| -> VtResult<Option<Rgb>> {
            match vt_get!(ghostty_terminal_get, terminal, data => VtColorRgb) {
                Ok(color) => Ok(Some(Rgb::from_vt(color))),
                Err(VtError::NoValue) => Ok(None),
                Err(error) => Err(error),
            }
        };
        let bg_effective = read_term(VtTerminalData::COLOR_BACKGROUND)?;
        let bg_default = read_term(VtTerminalData::COLOR_BACKGROUND_DEFAULT)?;
        let bg_override = bg_effective.filter(|color| Some(*color) != bg_default);

        Ok(ColorsSnapshot {
            fg: Rgb::from_vt(fg_vt),
            bg: Rgb::from_vt(bg_vt),
            cursor,
            bg_override,
        })
    }
}

fn read_cell_grapheme_utf8(row_cells: VtRenderStateRowCells) -> CellText {
    let read_into = |dst: &mut [u8]| -> (VtResult<()>, usize) {
        let mut buf = VtBuffer {
            ptr: dst.as_mut_ptr(),
            cap: dst.len(),
            len: 0,
        };

        let res = vt_get!(
            ghostty_render_state_row_cells_get,
            row_cells,
            VtRowCellsData::GRAPHEMES_UTF8,
            &mut buf
        );

        (res, buf.len)
    };

    let mut stack = [0u8; 22];

    match read_into(&mut stack) {
        (Ok(()), len) if len > 0 => str::from_utf8(&stack[..len])
            .map(CellText::from)
            .unwrap_or_default(),
        (Err(VtError::OutOfSpace), needed) => {
            let mut heap = vec![0u8; needed];

            match read_into(&mut heap) {
                (Ok(()), len) => {
                    heap.truncate(len);
                    String::from_utf8(heap)
                        .map(CellText::from)
                        .unwrap_or_default()
                }
                _ => CellText::default(),
            }
        }
        _ => CellText::default(),
    }
}
