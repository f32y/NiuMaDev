use std::os::raw::c_void;
use std::ptr;

use libghostty_vt_sys::{
    Cell as VtCell, CellContentTag as VtCellContentTag, CellData as VtCellData,
    CellWide as VtCellWide, ColorPaletteIndex as VtColorPaletteIndex, ColorRgb as VtColorRgb,
    GridRef as VtGridRef, Result as VtResultCode, Row as VtRow, RowData as VtRowData,
    RowSemanticPrompt as VtRowSemanticPrompt, STYLE_FLAG_BLINK, STYLE_FLAG_BOLD, STYLE_FLAG_FAINT,
    STYLE_FLAG_INVERSE, STYLE_FLAG_INVISIBLE, STYLE_FLAG_ITALIC, STYLE_FLAG_OVERLINE,
    STYLE_FLAG_STRIKETHROUGH, STYLE_UNDERLINE_MASK, STYLE_UNDERLINE_SHIFT,
    SgrUnderline as VtSgrUnderline, Style as VtStyle, StyleColor as VtStyleColor,
    StyleColorTag as VtStyleColorTag, ghostty_cell_get, ghostty_cell_get_multi,
    ghostty_grid_ref_cell, ghostty_grid_ref_graphemes, ghostty_grid_ref_hyperlink_uri,
    ghostty_grid_ref_row, ghostty_grid_ref_style, ghostty_row_get_multi,
};

use crate::ghostty::error::{VtError, VtResult};
use crate::ghostty::kitty::PLACEHOLDER;
use crate::ghostty::types::{
    CellFlags, CellStyle, CellText, CellWide, HyperlinkSpan, RawPalette, Rgb, RowMeta, SnapshotRow,
    TerminalCell,
};

pub(crate) fn resolve_style_color(color: &VtStyleColor, palette: &RawPalette) -> Option<Rgb> {
    match VtStyleColorTag::Type::from(color.tag) {
        VtStyleColorTag::PALETTE => {
            let idx = unsafe { color.value.palette } as usize;
            palette.get(idx).copied()
        }
        VtStyleColorTag::RGB => Some(Rgb::from_vt(unsafe { color.value.rgb })),
        _ => None,
    }
}

fn resolve_placeholder_color(color: &VtStyleColor) -> Option<Rgb> {
    match VtStyleColorTag::Type::from(color.tag) {
        // Kitty placeholder cells encode palette indices 0..=255 directly as low-byte IDs.
        VtStyleColorTag::PALETTE => Some(Rgb::new(0, 0, unsafe { color.value.palette })),
        VtStyleColorTag::RGB => Some(Rgb::from_vt(unsafe { color.value.rgb })),
        _ => None,
    }
}

pub(crate) fn style_from_vt(
    raw: &VtStyle,
    palette: &RawPalette,
    is_placeholder: bool,
) -> CellStyle {
    let mut flags = CellFlags::empty();
    flags.set(CellFlags::BOLD, raw.flags & STYLE_FLAG_BOLD != 0);
    flags.set(CellFlags::ITALIC, raw.flags & STYLE_FLAG_ITALIC != 0);
    flags.set(CellFlags::FAINT, raw.flags & STYLE_FLAG_FAINT != 0);
    flags.set(CellFlags::BLINK, raw.flags & STYLE_FLAG_BLINK != 0);
    flags.set(CellFlags::INVERSE, raw.flags & STYLE_FLAG_INVERSE != 0);
    flags.set(CellFlags::INVISIBLE, raw.flags & STYLE_FLAG_INVISIBLE != 0);
    flags.set(
        CellFlags::STRIKETHROUGH,
        raw.flags & STYLE_FLAG_STRIKETHROUGH != 0,
    );
    flags.set(CellFlags::OVERLINE, raw.flags & STYLE_FLAG_OVERLINE != 0);

    let (fg, underline_color) = if is_placeholder {
        (
            resolve_placeholder_color(&raw.fg_color),
            resolve_placeholder_color(&raw.underline_color),
        )
    } else {
        (
            resolve_style_color(&raw.fg_color, palette),
            resolve_style_color(&raw.underline_color, palette),
        )
    };

    let underline_raw =
        VtSgrUnderline::Type::from((raw.flags & STYLE_UNDERLINE_MASK) >> STYLE_UNDERLINE_SHIFT);

    CellStyle {
        fg,
        bg: resolve_style_color(&raw.bg_color, palette),
        underline_color,
        underline: underline_raw.into(),
        flags,
    }
}

pub(crate) fn read_row_meta_flags(raw_row: VtRow) -> VtResult<(bool, bool, bool, bool)> {
    let mut wrapped = false;
    let mut prompt_tag: VtRowSemanticPrompt::Type = VtRowSemanticPrompt::NONE;
    let mut has_link = false;
    let mut virtual_placeholder = false;

    const ROW_KEYS: [VtRowData::Type; 4] = [
        VtRowData::WRAP,
        VtRowData::SEMANTIC_PROMPT,
        VtRowData::HYPERLINK,
        VtRowData::KITTY_VIRTUAL_PLACEHOLDER,
    ];

    let mut values: [*mut c_void; 4] = [
        (&mut wrapped as *mut bool).cast(),
        (&mut prompt_tag as *mut VtRowSemanticPrompt::Type).cast(),
        (&mut has_link as *mut bool).cast(),
        (&mut virtual_placeholder as *mut bool).cast(),
    ];

    VtError::from_code(unsafe {
        ghostty_row_get_multi(
            raw_row,
            ROW_KEYS.len(),
            ROW_KEYS.as_ptr(),
            values.as_mut_ptr(),
            ptr::null_mut(),
        )
    })?;

    Ok((
        wrapped,
        prompt_tag == VtRowSemanticPrompt::PROMPT,
        has_link,
        virtual_placeholder,
    ))
}

fn push_hyperlink_span(hyperlinks: &mut Vec<HyperlinkSpan>, col: u16, uri: String) {
    match hyperlinks.last_mut() {
        Some(last) if last.end_col + 1 == col && last.uri == uri => {
            last.end_col = col;
        }
        _ => hyperlinks.push(HyperlinkSpan {
            start_col: col,
            end_col: col,
            uri,
        }),
    }
}

/// Decodes one cell's text, style, and background fallback, appending it to `cells` when visible.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_cell_into_row(
    col: u16,
    tag: VtCellContentTag::Type,
    cp: u32,
    wide_raw: VtCellWide::Type,
    has_styling: bool,
    virtual_placeholder: bool,
    palette: &RawPalette,
    read_grapheme: impl FnOnce() -> CellText,
    read_style: impl FnOnce() -> Option<VtStyle>,
    read_bg: impl FnOnce(VtCellContentTag::Type) -> Option<Rgb>,
    cells: &mut Vec<TerminalCell>,
) {
    let wide = CellWide::from(wide_raw);

    // Fast path: blank default cell requires no further FFI calls.
    if tag == VtCellContentTag::CODEPOINT && cp == 0 && !has_styling && wide == CellWide::Narrow {
        return;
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
        VtCellContentTag::CODEPOINT_GRAPHEME => read_grapheme(),
        _ => CellText::default(),
    };

    let mut style = CellStyle::default();

    if has_styling && let Some(raw_style) = read_style() {
        let is_placeholder = virtual_placeholder && text.as_str().starts_with(PLACEHOLDER);
        style = style_from_vt(&raw_style, palette, is_placeholder);
    }

    if style.bg.is_none()
        && matches!(
            tag,
            VtCellContentTag::BG_COLOR_PALETTE | VtCellContentTag::BG_COLOR_RGB
        )
    {
        style.bg = read_bg(tag);
    }

    if !text.is_empty() || style.bg.is_some() || wide != CellWide::Narrow {
        cells.push(TerminalCell {
            col,
            text,
            wide,
            style,
        });
    }
}

pub(crate) fn read_row_hyperlinks(mut grid_ref: VtGridRef, cols: u16) -> Vec<HyperlinkSpan> {
    let mut hyperlinks: Vec<HyperlinkSpan> = Vec::new();

    for x in 0..cols {
        grid_ref.x = x;

        if let Some(uri) = grid_ref_hyperlink_uri(&grid_ref) {
            push_hyperlink_span(&mut hyperlinks, x, uri);
        }
    }

    hyperlinks
}

/// Checks whether a row contains only empty default cells without allocating.
pub(crate) fn row_is_blank(mut grid_ref: VtGridRef, cols: u16) -> VtResult<bool> {
    for x in 0..cols {
        grid_ref.x = x;
        let mut raw: VtCell = 0;
        VtError::from_code(unsafe { ghostty_grid_ref_cell(&grid_ref, &mut raw) })?;
        let mut tag: VtCellContentTag::Type = VtCellContentTag::CODEPOINT;
        let mut cp: u32 = 0;

        const KEYS: [VtCellData::Type; 2] = [VtCellData::CONTENT_TAG, VtCellData::CODEPOINT];

        let mut values: [*mut c_void; 2] =
            [(&mut tag as *mut i32).cast(), (&mut cp as *mut u32).cast()];

        VtError::from_code(unsafe {
            ghostty_cell_get_multi(
                raw,
                KEYS.len(),
                KEYS.as_ptr(),
                values.as_mut_ptr(),
                ptr::null_mut(),
            )
        })?;

        match tag {
            VtCellContentTag::CODEPOINT if cp == 0 || cp == u32::from(b' ') => {}
            VtCellContentTag::CODEPOINT | VtCellContentTag::CODEPOINT_GRAPHEME => {
                return Ok(false);
            }
            _ => {}
        }
    }

    Ok(true)
}

/// Extracts one complete `SnapshotRow` from a resolved `GridRef` (used by
/// lock-free `BlockRef` reads and scrollback queries).
pub(crate) fn read_grid_ref_row(
    mut grid_ref: VtGridRef,
    cols: u16,
    palette: &RawPalette,
    version: u64,
) -> VtResult<SnapshotRow> {
    let mut raw_row: VtRow = 0;
    VtError::from_code(unsafe { ghostty_grid_ref_row(&grid_ref, &mut raw_row) })?;
    let (wrapped, prompt_start, has_link, virtual_placeholder) = read_row_meta_flags(raw_row)?;
    let mut hyperlinks: Vec<HyperlinkSpan> = Vec::new();
    let mut cells: Vec<TerminalCell> = Vec::with_capacity(cols as usize);

    for x in 0..cols {
        grid_ref.x = x;
        let mut raw: VtCell = 0;
        VtError::from_code(unsafe { ghostty_grid_ref_cell(&grid_ref, &mut raw) })?;
        let mut tag: VtCellContentTag::Type = VtCellContentTag::CODEPOINT;
        let mut wide_raw: VtCellWide::Type = VtCellWide::NARROW;
        let mut has_styling = false;
        let mut cp: u32 = 0;

        const CELL_KEYS: [VtCellData::Type; 4] = [
            VtCellData::CONTENT_TAG,
            VtCellData::WIDE,
            VtCellData::HAS_STYLING,
            VtCellData::CODEPOINT,
        ];

        let mut values: [*mut c_void; 4] = [
            (&mut tag as *mut i32).cast(),
            (&mut wide_raw as *mut i32).cast(),
            (&mut has_styling as *mut bool).cast(),
            (&mut cp as *mut u32).cast(),
        ];

        VtError::from_code(unsafe {
            ghostty_cell_get_multi(
                raw,
                CELL_KEYS.len(),
                CELL_KEYS.as_ptr(),
                values.as_mut_ptr(),
                ptr::null_mut(),
            )
        })?;

        if has_link && let Some(uri) = grid_ref_hyperlink_uri(&grid_ref) {
            push_hyperlink_span(&mut hyperlinks, x, uri);
        }

        decode_cell_into_row(
            x,
            tag,
            cp,
            wide_raw,
            has_styling,
            virtual_placeholder,
            palette,
            || grid_ref_graphemes(&grid_ref).into(),
            || {
                let mut raw_style = VtStyle::default();
                (unsafe { ghostty_grid_ref_style(&grid_ref, &mut raw_style) }
                    == VtResultCode::SUCCESS)
                    .then_some(raw_style)
            },
            |bg_tag| {
                if bg_tag == VtCellContentTag::BG_COLOR_PALETTE {
                    let mut idx: VtColorPaletteIndex = 0;

                    (unsafe {
                        ghostty_cell_get(
                            raw,
                            VtCellData::COLOR_PALETTE,
                            (&mut idx as *mut VtColorPaletteIndex).cast(),
                        )
                    } == VtResultCode::SUCCESS)
                        .then(|| palette[idx as usize])
                } else {
                    let mut rgb = VtColorRgb::default();

                    (unsafe {
                        ghostty_cell_get(
                            raw,
                            VtCellData::COLOR_RGB,
                            (&mut rgb as *mut VtColorRgb).cast(),
                        )
                    } == VtResultCode::SUCCESS)
                        .then(|| Rgb::from_vt(rgb))
                }
            },
            &mut cells,
        );
    }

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

fn grid_ref_graphemes(grid_ref: &VtGridRef) -> String {
    fn decode(codepoints: &[u32]) -> String {
        codepoints
            .iter()
            .map(|&cp| char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    }

    let mut buf = [0u32; 8];
    let mut len: usize = 0;

    match unsafe { ghostty_grid_ref_graphemes(grid_ref, buf.as_mut_ptr(), buf.len(), &mut len) } {
        VtResultCode::SUCCESS => decode(&buf[..len]),
        VtResultCode::OUT_OF_SPACE => {
            let mut big = vec![0u32; len];

            match unsafe {
                ghostty_grid_ref_graphemes(grid_ref, big.as_mut_ptr(), big.len(), &mut len)
            } {
                VtResultCode::SUCCESS => decode(&big[..len]),
                _ => String::new(),
            }
        }
        _ => String::new(),
    }
}

fn grid_ref_hyperlink_uri(grid_ref: &VtGridRef) -> Option<String> {
    let mut len: usize = 0;

    unsafe {
        ghostty_grid_ref_hyperlink_uri(grid_ref, ptr::null_mut(), 0, &mut len);
    }

    if len == 0 {
        return None;
    }

    let mut buf = vec![0u8; len];

    let rc =
        unsafe { ghostty_grid_ref_hyperlink_uri(grid_ref, buf.as_mut_ptr(), buf.len(), &mut len) };

    if rc != VtResultCode::SUCCESS {
        return None;
    }

    buf.truncate(len);

    String::from_utf8(buf).ok()
}
