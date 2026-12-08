use std::os::raw::c_void;
use std::sync::Arc;
use std::{ptr, str};

use libghostty_vt_sys::{
    Buffer as VtBuffer, Cell as VtCell, CellContentTag as VtCellContentTag, CellData as VtCellData,
    CellWide as VtCellWide, ColorRgb as VtColorRgb, GridRef as VtGridRef, Point as VtPoint,
    PointCoordinate as VtPointCoordinate, PointTag as VtPointTag, PointValue as VtPointValue,
    RenderState as VtRenderState, RenderStateCursorVisualStyle as VtCursorStyle,
    RenderStateData as VtRenderStateData, RenderStateDirty as VtRenderStateDirty,
    RenderStateOption as VtRenderStateOption, RenderStateRowCells as VtRenderStateRowCells,
    RenderStateRowCellsData as VtRowCellsData, RenderStateRowData as VtRenderStateRowData,
    RenderStateRowIterator as VtRenderStateRowIterator,
    RenderStateRowOption as VtRenderStateRowOption, Result as VtResultCode, Row as VtRow,
    Style as VtStyle, Terminal as VtTerminal, TerminalData as VtTerminalData,
    ghostty_cell_get_multi, ghostty_render_state_free, ghostty_render_state_get,
    ghostty_render_state_new, ghostty_render_state_row_cells_free,
    ghostty_render_state_row_cells_get, ghostty_render_state_row_cells_get_multi,
    ghostty_render_state_row_cells_new, ghostty_render_state_row_cells_next,
    ghostty_render_state_row_get, ghostty_render_state_row_iterator_free,
    ghostty_render_state_row_iterator_new, ghostty_render_state_row_iterator_next,
    ghostty_render_state_row_set, ghostty_render_state_set, ghostty_render_state_update,
    ghostty_terminal_get, ghostty_terminal_grid_ref, sized as vt_sized,
};

use crate::ghostty::error::{VtError, VtResult};
use crate::ghostty::grid_read::{read_row_hyperlinks, read_row_meta_flags, style_from_vt};
use crate::ghostty::kitty::PLACEHOLDER;
use crate::ghostty::types::{
    CellStyle, CellText, CellWide, ColorsSnapshot, CursorShape, CursorSnapshot, RawPalette, Rgb,
    RowMeta, SnapshotRow, TerminalCell,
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

        let mut dirty: VtRenderStateDirty::Type = VtRenderStateDirty::FALSE;

        VtError::from_code(unsafe {
            ghostty_render_state_get(
                self.render_state,
                VtRenderStateData::DIRTY,
                (&mut dirty as *mut VtRenderStateDirty::Type).cast(),
            )
        })?;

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

            VtError::from_code(unsafe {
                ghostty_render_state_get(
                    self.render_state,
                    VtRenderStateData::ROW_ITERATOR,
                    (&mut self.row_iter as *mut VtRenderStateRowIterator).cast(),
                )
            })?;

            let clean_flag = false;

            let mut y = 0usize;

            while unsafe { ghostty_render_state_row_iterator_next(self.row_iter) } {
                let mut row_dirty = false;

                VtError::from_code(unsafe {
                    ghostty_render_state_row_get(
                        self.row_iter,
                        VtRenderStateRowData::DIRTY,
                        (&mut row_dirty as *mut bool).cast(),
                    )
                })?;

                if (force_full || row_dirty) && y < rows_usize {
                    let row_snapshot =
                        self.extract_dirty_row(terminal, y as u16, cols, palette, revision)?;

                    self.cached_rows[y] = Arc::new(row_snapshot);
                }

                if row_dirty {
                    VtError::from_code(unsafe {
                        ghostty_render_state_row_set(
                            self.row_iter,
                            VtRenderStateRowOption::DIRTY,
                            (&clean_flag as *const bool).cast(),
                        )
                    })?;
                }

                y += 1;
            }

            let clean_global = VtRenderStateDirty::FALSE;

            VtError::from_code(unsafe {
                ghostty_render_state_set(
                    self.render_state,
                    VtRenderStateOption::DIRTY,
                    (&clean_global as *const VtRenderStateDirty::Type).cast(),
                )
            })?;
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
        let mut raw_row: VtRow = 0;

        VtError::from_code(unsafe {
            ghostty_render_state_row_get(
                self.row_iter,
                VtRenderStateRowData::RAW,
                (&mut raw_row as *mut VtRow).cast(),
            )
        })?;

        let (wrapped, prompt_start, has_link, virtual_placeholder) = read_row_meta_flags(raw_row)?;

        VtError::from_code(unsafe {
            ghostty_render_state_row_get(
                self.row_iter,
                VtRenderStateRowData::CELLS,
                (&mut self.row_cells as *mut VtRenderStateRowCells).cast(),
            )
        })?;

        let mut cells: Vec<TerminalCell> = Vec::with_capacity(cols as usize);
        let mut x = 0u16;

        while unsafe { ghostty_render_state_row_cells_next(self.row_cells) } {
            let mut raw_cell: VtCell = 0;
            let mut has_styling = false;

            const RC_KEYS: [VtRowCellsData::Type; 2] =
                [VtRowCellsData::RAW, VtRowCellsData::HAS_STYLING];

            let mut rc_vals: [*mut c_void; 2] = [
                (&mut raw_cell as *mut VtCell).cast(),
                (&mut has_styling as *mut bool).cast(),
            ];

            VtError::from_code(unsafe {
                ghostty_render_state_row_cells_get_multi(
                    self.row_cells,
                    RC_KEYS.len(),
                    RC_KEYS.as_ptr(),
                    rc_vals.as_mut_ptr(),
                    ptr::null_mut(),
                )
            })?;

            let mut tag: VtCellContentTag::Type = VtCellContentTag::CODEPOINT;
            let mut wide_raw: VtCellWide::Type = VtCellWide::NARROW;
            let mut cp: u32 = 0;

            const CELL_KEYS: [VtCellData::Type; 3] = [
                VtCellData::CONTENT_TAG,
                VtCellData::WIDE,
                VtCellData::CODEPOINT,
            ];

            let mut cell_vals: [*mut c_void; 3] = [
                (&mut tag as *mut i32).cast(),
                (&mut wide_raw as *mut i32).cast(),
                (&mut cp as *mut u32).cast(),
            ];

            VtError::from_code(unsafe {
                ghostty_cell_get_multi(
                    raw_cell,
                    CELL_KEYS.len(),
                    CELL_KEYS.as_ptr(),
                    cell_vals.as_mut_ptr(),
                    ptr::null_mut(),
                )
            })?;

            let wide = CellWide::from(wide_raw);

            // Fast path: blank default cell requires no further FFI calls.
            if tag == VtCellContentTag::CODEPOINT
                && cp == 0
                && !has_styling
                && wide == CellWide::Narrow
            {
                x += 1;

                continue;
            }

            let text = match tag {
                VtCellContentTag::CODEPOINT => {
                    if cp == 0 {
                        CellText::default()
                    } else {
                        char::from_u32(cp)
                            .unwrap_or(char::REPLACEMENT_CHARACTER)
                            .into()
                    }
                }
                VtCellContentTag::CODEPOINT_GRAPHEME => read_cell_grapheme_utf8(self.row_cells),
                _ => CellText::default(),
            };

            let mut style = CellStyle::default();

            if has_styling {
                let mut raw_style = vt_sized!(VtStyle);

                if unsafe {
                    ghostty_render_state_row_cells_get(
                        self.row_cells,
                        VtRowCellsData::STYLE,
                        (&mut raw_style as *mut VtStyle).cast(),
                    )
                } == VtResultCode::SUCCESS
                {
                    let is_placeholder =
                        virtual_placeholder && text.as_str().starts_with(PLACEHOLDER);

                    style = style_from_vt(&raw_style, palette, is_placeholder);
                }
            }

            if style.bg.is_none()
                && matches!(
                    tag,
                    VtCellContentTag::BG_COLOR_PALETTE | VtCellContentTag::BG_COLOR_RGB
                )
            {
                let mut bg = VtColorRgb::default();

                if unsafe {
                    ghostty_render_state_row_cells_get(
                        self.row_cells,
                        VtRowCellsData::BG_COLOR,
                        (&mut bg as *mut VtColorRgb).cast(),
                    )
                } == VtResultCode::SUCCESS
                {
                    style.bg = Some(Rgb::from_vt(bg));
                }
            }

            if !text.is_empty() || style.bg.is_some() || wide != CellWide::Narrow {
                cells.push(TerminalCell {
                    col: x,
                    text,
                    wide,
                    style,
                });
            }

            x += 1;
        }

        let hyperlinks = if has_link {
            let point = VtPoint {
                tag: VtPointTag::VIEWPORT,
                value: VtPointValue {
                    coordinate: VtPointCoordinate {
                        x: 0,
                        y: u32::from(viewport_y),
                    },
                },
            };

            let mut grid_ref = VtGridRef::default();

            if unsafe { ghostty_terminal_grid_ref(terminal, point, &mut grid_ref) }
                == VtResultCode::SUCCESS
            {
                read_row_hyperlinks(grid_ref, cols)
            } else {
                Vec::new()
            }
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
        let mut visible = false;

        VtError::from_code(unsafe {
            ghostty_render_state_get(
                self.render_state,
                VtRenderStateData::CURSOR_VISIBLE,
                (&mut visible as *mut bool).cast(),
            )
        })?;

        let mut style: VtCursorStyle::Type = VtCursorStyle::BLOCK;

        VtError::from_code(unsafe {
            ghostty_render_state_get(
                self.render_state,
                VtRenderStateData::CURSOR_VISUAL_STYLE,
                (&mut style as *mut VtCursorStyle::Type).cast(),
            )
        })?;

        let shape = match style {
            VtCursorStyle::BAR => CursorShape::Bar,
            VtCursorStyle::UNDERLINE => CursorShape::Underline,
            _ => CursorShape::Block,
        };

        let mut has_viewport = false;

        VtError::from_code(unsafe {
            ghostty_render_state_get(
                self.render_state,
                VtRenderStateData::CURSOR_VIEWPORT_HAS_VALUE,
                (&mut has_viewport as *mut bool).cast(),
            )
        })?;

        if !has_viewport {
            return Ok(CursorSnapshot {
                col: 0,
                row: 0,
                visible: false,
                in_viewport: false,
                shape,
            });
        }

        let mut col = 0u16;
        let mut row = 0u16;

        VtError::from_code(unsafe {
            ghostty_render_state_get(
                self.render_state,
                VtRenderStateData::CURSOR_VIEWPORT_X,
                (&mut col as *mut u16).cast(),
            )
        })?;

        VtError::from_code(unsafe {
            ghostty_render_state_get(
                self.render_state,
                VtRenderStateData::CURSOR_VIEWPORT_Y,
                (&mut row as *mut u16).cast(),
            )
        })?;

        Ok(CursorSnapshot {
            col,
            row,
            visible,
            in_viewport: true,
            shape,
        })
    }

    fn read_colors(&self, terminal: VtTerminal) -> VtResult<ColorsSnapshot> {
        let read = |data: VtRenderStateData::Type| -> VtResult<Rgb> {
            let mut color = VtColorRgb::default();

            VtError::from_code(unsafe {
                ghostty_render_state_get(
                    self.render_state,
                    data,
                    (&mut color as *mut VtColorRgb).cast(),
                )
            })?;

            Ok(Rgb::from_vt(color))
        };

        let fg = read(VtRenderStateData::COLOR_FOREGROUND)?;
        let bg = read(VtRenderStateData::COLOR_BACKGROUND)?;

        let mut has_cursor = false;

        VtError::from_code(unsafe {
            ghostty_render_state_get(
                self.render_state,
                VtRenderStateData::COLOR_CURSOR_HAS_VALUE,
                (&mut has_cursor as *mut bool).cast(),
            )
        })?;

        let cursor = if has_cursor {
            Some(read(VtRenderStateData::COLOR_CURSOR)?)
        } else {
            None
        };

        let read_term = |data: VtTerminalData::Type| -> VtResult<Option<Rgb>> {
            let mut color = VtColorRgb::default();

            match VtError::from_code(unsafe {
                ghostty_terminal_get(terminal, data, (&mut color as *mut VtColorRgb).cast())
            }) {
                Ok(()) => Ok(Some(Rgb::from_vt(color))),
                Err(VtError::NoValue) => Ok(None),
                Err(error) => Err(error),
            }
        };

        let bg_effective = read_term(VtTerminalData::COLOR_BACKGROUND)?;
        let bg_default = read_term(VtTerminalData::COLOR_BACKGROUND_DEFAULT)?;
        let bg_override = bg_effective.filter(|color| Some(*color) != bg_default);

        Ok(ColorsSnapshot {
            fg,
            bg,
            cursor,
            bg_override,
        })
    }
}

fn read_cell_grapheme_utf8(row_cells: VtRenderStateRowCells) -> CellText {
    let mut stack = [0u8; 22];

    let mut buf = VtBuffer {
        ptr: stack.as_mut_ptr(),
        cap: stack.len(),
        len: 0,
    };

    let rc = unsafe {
        ghostty_render_state_row_cells_get(
            row_cells,
            VtRowCellsData::GRAPHEMES_UTF8,
            (&mut buf as *mut VtBuffer).cast(),
        )
    };

    match rc {
        VtResultCode::SUCCESS => {
            if buf.len == 0 {
                CellText::default()
            } else {
                str::from_utf8(&stack[..buf.len])
                    .map(CellText::from)
                    .unwrap_or_default()
            }
        }
        VtResultCode::OUT_OF_SPACE => {
            let mut heap = vec![0u8; buf.len];

            let mut heap_buf = VtBuffer {
                ptr: heap.as_mut_ptr(),
                cap: heap.len(),
                len: 0,
            };

            let rc2 = unsafe {
                ghostty_render_state_row_cells_get(
                    row_cells,
                    VtRowCellsData::GRAPHEMES_UTF8,
                    (&mut heap_buf as *mut VtBuffer).cast(),
                )
            };

            if rc2 == VtResultCode::SUCCESS {
                heap.truncate(heap_buf.len);

                String::from_utf8(heap)
                    .map(CellText::from)
                    .unwrap_or_default()
            } else {
                CellText::default()
            }
        }
        _ => CellText::default(),
    }
}
