use std::sync::Arc;

use gpui::{
    App, Bounds, ContentMask, Corners, Edges, Font, Hsla, PaintQuad, PathBuilder, Pixels,
    SharedString, TextAlign, TextRun, Window, fill, point, px, quad, size, transparent_black,
};
use nmt_terminal::{
    BlockHandle, BlockPlacement, BlockReader, CursorShape, CursorSnapshot, IncompletePlacement,
    SelectionRange, SnapshotPlacement, SnapshotRow, UnderlineStyle, compute_run_geometry,
};

use crate::block_list::BlockChrome;
use crate::config::{TerminalTheme, rgb_to_hsla};
use crate::display_line::{DecorationSpan, DisplayLine, ShapedLineCache, VectorGlyph};
use crate::graphics::{FrozenImageCache, GenerationStore, expanded_full_bounds};
use crate::viewport::{BLOCK_ACCENT_WIDTH_PX, HoveredLink};

/// Kitty graphics z-index painting pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KittyZLayer {
    BelowBackground,
    BelowText,
    AboveText,
}

impl KittyZLayer {
    pub fn matches(self, z: i32) -> bool {
        const BG_THRESHOLD: i32 = -1_073_741_824;

        match self {
            Self::BelowBackground => z < BG_THRESHOLD,
            Self::BelowText => (BG_THRESHOLD..0).contains(&z),
            Self::AboveText => z >= 0,
        }
    }
}

/// Parameters required to paint one terminal row.
pub struct RowPaintParams<'a> {
    pub origin_x: f32,
    pub origin_y: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub font_size: Pixels,
    pub cols: u16,
    pub unified_line: usize,
    pub base_run: &'a TextRun,
    pub theme: &'a TerminalTheme,
    pub selection: Option<SelectionRange>,
    pub hovered_link: Option<&'a HoveredLink>,
    pub search_matches: &'a [(u16, u16, bool)],
}

/// Paints batched cell backgrounds, selection tint, and search match highlights for one row.
pub fn paint_row_backgrounds(line: &DisplayLine, params: &RowPaintParams<'_>, window: &mut Window) {
    let origin_x = params.origin_x;
    let origin_y = params.origin_y;
    let cell_w = params.cell_w;
    let cell_h = params.cell_h;

    for bg in line.backgrounds() {
        let x = origin_x + f32::from(bg.col) * cell_w;
        let w = f32::from(bg.width) * cell_w;

        window.paint_quad(fill(
            Bounds::new(point(px(x), px(origin_y)), size(px(w), px(cell_h))),
            rgb_to_hsla(bg.color, 1.0),
        ));
    }

    for &(start_col, end_col, is_active) in params.search_matches {
        if end_col <= start_col {
            continue;
        }

        let x = origin_x + f32::from(start_col) * cell_w;
        let w = f32::from(end_col - start_col) * cell_w;

        let color = if is_active {
            params.theme.search_active_bg
        } else {
            params.theme.search_match_bg
        };

        window.paint_quad(fill(
            Bounds::new(point(px(x), px(origin_y)), size(px(w), px(cell_h))),
            color,
        ));
    }

    if let Some(selection) = params.selection
        && let Some((start_col, end_col)) =
            selection.line_col_bounds(params.unified_line, params.cols)
    {
        let x = origin_x + f32::from(start_col) * cell_w;
        let w = f32::from(end_col.saturating_sub(start_col) + 1) * cell_w;

        window.paint_quad(fill(
            Bounds::new(point(px(x), px(origin_y)), size(px(w), px(cell_h))),
            params.theme.selection_bg,
        ));
    }
}

/// Paints shaped text, procedural vector box/block/powerline glyphs, SGR 58 underlines,
/// overlines, and hovered link underlines for one row.
pub fn paint_row_foreground(
    line: &DisplayLine,
    shaped_cache: &mut ShapedLineCache,
    params: &RowPaintParams<'_>,
    window: &mut Window,
    cx: &mut App,
) {
    if !line.text().is_empty() {
        let shaped = shaped_cache.shape_line(
            line,
            params.cell_w,
            params.font_size,
            params.base_run,
            window,
        );

        let _ = shaped.paint(
            point(px(params.origin_x), px(params.origin_y)),
            px(params.cell_h),
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }

    let scale = window.scale_factor().max(1.0);

    for glyph in line.vector_glyphs() {
        paint_vector_glyph(
            *glyph,
            params.origin_x + f32::from(glyph.col) * params.cell_w,
            params.origin_y,
            params.cell_w,
            params.cell_h,
            scale,
            window,
        );
    }

    for span in line.decorations() {
        paint_decoration_span(*span, params, window);
    }

    if let Some(hovered) = params.hovered_link {
        let underline_y = params.origin_y + (params.cell_h - 1.5).max(1.0);

        for &(seg_line, start_col, col_count) in &hovered.segments {
            if seg_line != params.unified_line || col_count == 0 {
                continue;
            }

            let x = params.origin_x + f32::from(start_col) * params.cell_w;
            let w = f32::from(col_count) * params.cell_w;

            window.paint_quad(fill(
                Bounds::new(point(px(x), px(underline_y)), size(px(w), px(1.0))),
                params.theme.link_color,
            ));
        }
    }
}

fn paint_decoration_span(span: DecorationSpan, params: &RowPaintParams<'_>, window: &mut Window) {
    let x = params.origin_x + f32::from(span.start_col) * params.cell_w;
    let w = f32::from(span.end_col.saturating_sub(span.start_col)) * params.cell_w;

    if w <= 0.0 {
        return;
    }

    let u_color = rgb_to_hsla(span.underline_color, 1.0);
    let base_y = params.origin_y + (params.cell_h - 2.0).max(1.0);

    match span.underline {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => {
            // Standard single underlines with default fg are handled by GPUI text runs,
            // while custom SGR 58 colored single underlines paint directly here.
            window.paint_quad(fill(
                Bounds::new(point(px(x), px(base_y)), size(px(w), px(1.0))),
                u_color,
            ));
        }
        UnderlineStyle::Double => {
            window.paint_quad(fill(
                Bounds::new(
                    point(px(x), px((base_y - 1.5).max(params.origin_y))),
                    size(px(w), px(1.0)),
                ),
                u_color,
            ));

            window.paint_quad(fill(
                Bounds::new(point(px(x), px(base_y + 0.5)), size(px(w), px(1.0))),
                u_color,
            ));
        }
        UnderlineStyle::Curly => {
            paint_curly_underline(x, base_y, w, u_color, window);
        }
        UnderlineStyle::Dotted => {
            let mut cursor = x;

            while cursor < x + w {
                let seg_w = (x + w - cursor).min(1.5);

                window.paint_quad(fill(
                    Bounds::new(point(px(cursor), px(base_y)), size(px(seg_w), px(1.0))),
                    u_color,
                ));

                cursor += 3.0;
            }
        }
        UnderlineStyle::Dashed => {
            let mut cursor = x;

            while cursor < x + w {
                let seg_w = (x + w - cursor).min(4.0);

                window.paint_quad(fill(
                    Bounds::new(point(px(cursor), px(base_y)), size(px(seg_w), px(1.0))),
                    u_color,
                ));

                cursor += 6.5;
            }
        }
    }

    if span.overline {
        window.paint_quad(fill(
            Bounds::new(point(px(x), px(params.origin_y)), size(px(w), px(1.0))),
            rgb_to_hsla(span.overline_color, 1.0),
        ));
    }
}

fn paint_curly_underline(x: f32, y: f32, width: f32, color: Hsla, window: &mut Window) {
    let mut builder = PathBuilder::stroke(px(1.1));

    let half_wave = 3.0f32;
    let amp = 1.25f32;

    let mut cur_x = x;
    let mut up = true;

    builder.move_to(point(px(cur_x), px(y)));

    while cur_x < x + width {
        let next_x = (cur_x + half_wave).min(x + width);
        let mid_x = (cur_x + next_x) * 0.5;

        let ctrl_y = if up { y - amp } else { y + amp };

        builder.curve_to(point(px(next_x), px(y)), point(px(mid_x), px(ctrl_y)));

        cur_x = next_x;
        up = !up;
    }

    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

/// Paints the static non-blinking cursor (block fill/bar/underline when focused,
/// crisp 1px hollow outline when unfocused).
#[allow(clippy::too_many_arguments)]
pub fn paint_cursor(
    cursor: &CursorSnapshot,
    origin_x: f32,
    origin_y: f32,
    cell_w: f32,
    cell_h: f32,
    cursor_color: Hsla,
    focused: bool,
    cell_occupied_in_row: bool,
    window: &mut Window,
) {
    if !cursor.visible || !cursor.in_viewport {
        return;
    }

    let x = origin_x + f32::from(cursor.col) * cell_w;
    let y = origin_y + f32::from(cursor.row) * cell_h;

    if !focused {
        window.paint_quad(PaintQuad {
            bounds: Bounds::new(point(px(x), px(y)), size(px(cell_w), px(cell_h))),
            corner_radii: Corners::default(),
            background: transparent_black().into(),
            border_widths: Edges::all(px(1.0)),
            border_color: cursor_color,
            border_style: Default::default(),
        });

        return;
    }

    match cursor.shape {
        CursorShape::Block => {
            // Occupied cells already painted the inverted cursor background in `build_display_line`.
            if !cell_occupied_in_row {
                window.paint_quad(fill(
                    Bounds::new(point(px(x), px(y)), size(px(cell_w), px(cell_h))),
                    cursor_color,
                ));
            }
        }
        CursorShape::Bar => {
            window.paint_quad(fill(
                Bounds::new(point(px(x), px(y)), size(px(2.0), px(cell_h))),
                cursor_color,
            ));
        }
        CursorShape::Underline => {
            window.paint_quad(fill(
                Bounds::new(
                    point(px(x), px(y + (cell_h - 2.0).max(0.0))),
                    size(px(cell_w), px(2.0)),
                ),
                cursor_color,
            ));
        }
        CursorShape::Hidden => {}
    }
}

/// Paints non-virtual Kitty graphics placements for one z-layer, clipped to `viewport_bounds`.
#[allow(clippy::too_many_arguments)]
pub fn paint_live_kitty_layer(
    placements: &[SnapshotPlacement],
    layer: KittyZLayer,
    generations: &GenerationStore,
    origin_x: f32,
    origin_y: f32,
    cell_w: f32,
    cell_h: f32,
    viewport_bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    if placements.is_empty() || !generations.has_live_images() {
        return;
    }

    let mask = ContentMask {
        bounds: viewport_bounds,
    };

    window.with_content_mask(Some(mask), |window| {
        for placement in placements {
            if placement.is_virtual || !layer.matches(placement.z) {
                continue;
            }

            let Some(generation) = generations.get(placement.image_id) else {
                continue;
            };

            let dest_w = if placement.pixel_width > 0 {
                placement.pixel_width as f32
            } else {
                placement.grid_cols.max(1) as f32 * cell_w
            };

            let dest_h = if placement.pixel_height > 0 {
                placement.pixel_height as f32
            } else {
                placement.grid_rows.max(1) as f32 * cell_h
            };

            let dest_x =
                origin_x + placement.viewport_col as f32 * cell_w + placement.cell_x_offset as f32;

            let dest_y =
                origin_y + placement.viewport_row as f32 * cell_h + placement.cell_y_offset as f32;

            let img_w = generation.width().max(1) as f32;
            let img_h = generation.height().max(1) as f32;

            let src_w = if placement.source_width > 0 {
                placement.source_width as f32
            } else {
                img_w
            };

            let src_h = if placement.source_height > 0 {
                placement.source_height as f32
            } else {
                img_h
            };

            let u0 = (placement.source_x as f32 / img_w).clamp(0.0, 1.0);
            let v0 = (placement.source_y as f32 / img_h).clamp(0.0, 1.0);
            let u1 = ((placement.source_x as f32 + src_w) / img_w).clamp(u0, 1.0);
            let v1 = ((placement.source_y as f32 + src_h) / img_h).clamp(v0, 1.0);

            let Some([fx, fy, fw, fh]) =
                expanded_full_bounds([dest_x, dest_y, dest_w, dest_h], [u0, v0, u1, v1])
            else {
                continue;
            };

            let clip_bounds =
                Bounds::new(point(px(dest_x), px(dest_y)), size(px(dest_w), px(dest_h)));

            let full_bounds = Bounds::new(point(px(fx), px(fy)), size(px(fw), px(fh)));

            generation.mark_uploaded();

            let _ = window.paint_image(
                clip_bounds,
                full_bounds,
                Corners::default(),
                Arc::clone(generation.image()),
                0,
                false,
            );
        }
    });
}

/// Decodes and paints `U+10EEEE` Kitty Unicode virtual placement runs on `row`.
#[allow(clippy::too_many_arguments)]
pub fn paint_virtual_placeholders_for_row(
    row: &SnapshotRow,
    placements: &[SnapshotPlacement],
    generations: &GenerationStore,
    origin_x: f32,
    origin_y: f32,
    cell_w: f32,
    cell_h: f32,
    screen_line: usize,
    viewport_bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    if placements.is_empty() || !generations.has_live_images() {
        return;
    }

    let mut runs: Vec<(usize, IncompletePlacement)> = Vec::new();

    for cell in &row.cells {
        let Some(piece) = IncompletePlacement::from_cell(
            cell.style.fg,
            cell.style.underline_color,
            cell.text.as_str(),
        ) else {
            continue;
        };

        if let Some((start_col, prev)) = runs.last_mut()
            && *start_col + prev.width as usize == cell.col as usize
            && prev.can_append(&piece)
        {
            prev.append();
        } else {
            runs.push((cell.col as usize, piece));
        }
    }

    if runs.is_empty() {
        return;
    }

    let mask = ContentMask {
        bounds: viewport_bounds,
    };

    window.with_content_mask(Some(mask), |window| {
        for (start_col, incomplete) in runs {
            let run = incomplete.complete();

            let Some(placement) = placements.iter().find(|item| {
                item.is_virtual
                    && item.image_id == run.image_id
                    && (run.placement_id == 0 || item.placement_id == run.placement_id)
            }) else {
                continue;
            };

            let Some(generation) = generations.get(run.image_id) else {
                continue;
            };

            let Some(geom) = compute_run_geometry(
                &run,
                placement.grid_cols.max(1),
                placement.grid_rows.max(1),
                generation.width(),
                generation.height(),
                cell_w,
                cell_h,
                origin_x,
                origin_y,
                screen_line,
                start_col,
            ) else {
                continue;
            };

            let Some([fx, fy, fw, fh]) =
                expanded_full_bounds([geom.x, geom.y, geom.width, geom.height], geom.source_rect)
            else {
                continue;
            };

            let clip_bounds = Bounds::new(
                point(px(geom.x), px(geom.y)),
                size(px(geom.width), px(geom.height)),
            );

            let full_bounds = Bounds::new(point(px(fx), px(fy)), size(px(fw), px(fh)));

            generation.mark_uploaded();

            let _ = window.paint_image(
                clip_bounds,
                full_bounds,
                Corners::default(),
                Arc::clone(generation.image()),
                0,
                false,
            );
        }
    });
}

/// Paints Kitty graphics stored inside a frozen command block for the visible row slice.
#[allow(clippy::too_many_arguments)]
pub fn paint_frozen_block_images(
    block_id: u64,
    handle: BlockHandle,
    placements: &[BlockPlacement],
    reader: &BlockReader,
    frozen_cache: &mut FrozenImageCache,
    origin_x: f32,
    block_content_top: f32,
    cell_w: f32,
    cell_h: f32,
    viewport_bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    if placements.is_empty() {
        return;
    }

    let mask = ContentMask {
        bounds: viewport_bounds,
    };

    window.with_content_mask(Some(mask), |window| {
        for placement in placements {
            let Some(generation) =
                frozen_cache.load_via_reader(block_id, handle, placement.image_id, reader)
            else {
                continue;
            };

            let dest_x = origin_x + placement.screen_col as f32 * cell_w;
            let dest_y = block_content_top + placement.screen_row as f32 * cell_h;
            let dest_w = placement.grid_cols.max(1) as f32 * cell_w;
            let dest_h = placement.grid_rows.max(1) as f32 * cell_h;

            let img_w = generation.width().max(1) as f32;
            let img_h = generation.height().max(1) as f32;

            let src_w = if placement.source_width > 0 {
                placement.source_width as f32
            } else {
                img_w
            };

            let src_h = if placement.source_height > 0 {
                placement.source_height as f32
            } else {
                img_h
            };

            let u0 = (placement.source_x as f32 / img_w).clamp(0.0, 1.0);
            let v0 = (placement.source_y as f32 / img_h).clamp(0.0, 1.0);
            let u1 = ((placement.source_x as f32 + src_w) / img_w).clamp(u0, 1.0);
            let v1 = ((placement.source_y as f32 + src_h) / img_h).clamp(v0, 1.0);

            let Some([fx, fy, fw, fh]) =
                expanded_full_bounds([dest_x, dest_y, dest_w, dest_h], [u0, v0, u1, v1])
            else {
                continue;
            };

            let clip_bounds =
                Bounds::new(point(px(dest_x), px(dest_y)), size(px(dest_w), px(dest_h)));

            let full_bounds = Bounds::new(point(px(fx), px(fy)), size(px(fw), px(fh)));

            generation.mark_uploaded();

            let _ = window.paint_image(
                clip_bounds,
                full_bounds,
                Corners::default(),
                Arc::clone(generation.image()),
                0,
                false,
            );
        }
    });
}

/// Paints full-width 1px horizontal separators between command blocks before list items paint.
pub fn paint_block_separators(
    chrome_list: &[BlockChrome],
    pane_bounds: Bounds<Pixels>,
    theme: &TerminalTheme,
    window: &mut Window,
) {
    let left = pane_bounds.left();
    let width = pane_bounds.size.width;

    let top_bound = f32::from(pane_bounds.top());
    let bottom_bound = f32::from(pane_bounds.bottom());

    for chrome in chrome_list {
        if chrome.item_ix == 0 {
            continue;
        }

        if chrome.top >= top_bound && chrome.top <= bottom_bound {
            window.paint_quad(fill(
                Bounds::new(point(left, px(chrome.top)), size(width, px(1.0))),
                theme.block_separator,
            ));
        }
    }
}

/// Paints full-width left 4px status accent bars and top-right command summary headers
/// outside the list item mask so chrome stays anchored to the pane edges.
pub fn paint_block_chrome_foreground(
    chrome_list: &[BlockChrome],
    pane_bounds: Bounds<Pixels>,
    theme: &TerminalTheme,
    font: &Font,
    window: &mut Window,
    cx: &mut App,
) {
    let mask = ContentMask {
        bounds: pane_bounds,
    };

    let pane_left = f32::from(pane_bounds.left());
    let pane_right = f32::from(pane_bounds.right());
    let pane_top = f32::from(pane_bounds.top());
    let pane_bottom = f32::from(pane_bounds.bottom());

    window.with_content_mask(Some(mask), |window| {
        for chrome in chrome_list {
            let clamped_top = chrome.top.max(pane_top);
            let clamped_bottom = chrome.bottom.min(pane_bottom);

            if clamped_bottom <= clamped_top {
                continue;
            }

            // 4px left status accent bar.
            window.paint_quad(fill(
                Bounds::new(
                    point(pane_bounds.left(), px(clamped_top + 2.0)),
                    size(
                        px(BLOCK_ACCENT_WIDTH_PX),
                        px((clamped_bottom - clamped_top - 4.0).max(2.0)),
                    ),
                ),
                chrome.accent,
            ));

            let Some(header) = chrome.header.as_deref() else {
                continue;
            };

            let header_font_size = px(11.0);
            let header_line_h = px(16.0);

            let run = TextRun {
                len: header.len(),
                font: font.clone(),
                color: theme.header_fg,
                background_color: None,
                underline: None,
                strikethrough: None,
            };

            let shaped = window.text_system().shape_line(
                SharedString::from(header.to_string()),
                header_font_size,
                &[run],
                None,
            );

            let pill_w = f32::from(shaped.width) + 12.0;
            let pill_h = 18.0;
            let pill_x = (pane_right - pill_w - 14.0).max(pane_left + 16.0);

            let pill_y = chrome
                .header_y
                .clamp(pane_top + 4.0, pane_bottom - pill_h - 4.0);

            window.paint_quad(quad(
                Bounds::new(point(px(pill_x), px(pill_y)), size(px(pill_w), px(pill_h))),
                Corners::all(px(4.0)),
                theme.header_bg,
                Edges::all(px(1.0)),
                theme.block_separator,
                Default::default(),
            ));

            let _ = shaped.paint(
                point(px(pill_x + 6.0), px(pill_y + 1.0)),
                header_line_h,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    });
}

// Procedural pixel-snapped vector drawing for Box-Drawing, Block Elements, and Powerline glyphs.

fn snap(coord: f32, scale: f32) -> f32 {
    (coord * scale).round() / scale
}

fn paint_vector_glyph(
    glyph: VectorGlyph,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    scale: f32,
    window: &mut Window,
) {
    let color = rgb_to_hsla(glyph.fg, 1.0);

    match glyph.ch {
        '\u{2580}'..='\u{259F}' => paint_block_element(glyph.ch, x, y, w, h, color, window),
        '\u{E0B0}'..='\u{E0B3}' => paint_powerline(glyph.ch, x, y, w, h, color, window),
        '\u{2500}'..='\u{257F}' => {
            paint_box_drawing(glyph.ch, [x, y, w, h], scale, color, window);
        }
        _ => {}
    }
}

fn fill_rect(x: f32, y: f32, w: f32, h: f32, color: Hsla, window: &mut Window) {
    if w > 0.0 && h > 0.0 {
        window.paint_quad(fill(
            Bounds::new(point(px(x), px(y)), size(px(w), px(h))),
            color,
        ));
    }
}

fn paint_block_element(ch: char, x: f32, y: f32, w: f32, h: f32, color: Hsla, window: &mut Window) {
    let hw = w * 0.5;
    let hh = h * 0.5;

    match ch {
        '\u{2580}' => fill_rect(x, y, w, hh, color, window),
        '\u{2581}'..='\u{2588}' => {
            let eighths = (ch as u32 - 0x2580) as f32 / 8.0;
            let bar_h = h * eighths;

            fill_rect(x, y + h - bar_h, w, bar_h, color, window);
        }
        '\u{2589}'..='\u{258F}' => {
            let eighths = (8 - (ch as u32 - 0x2588)) as f32 / 8.0;

            fill_rect(x, y, w * eighths, h, color, window);
        }
        '\u{2590}' => fill_rect(x + hw, y, hw, h, color, window),
        '\u{2591}' => fill_rect(x, y, w, h, color.alpha(0.25), window),
        '\u{2592}' => fill_rect(x, y, w, h, color.alpha(0.50), window),
        '\u{2593}' => fill_rect(x, y, w, h, color.alpha(0.75), window),
        '\u{2594}' => fill_rect(x, y, w, h / 8.0, color, window),
        '\u{2595}' => fill_rect(x + w * (7.0 / 8.0), y, w / 8.0, h, color, window),
        '\u{2596}' => fill_rect(x, y + hh, hw, hh, color, window),
        '\u{2597}' => fill_rect(x + hw, y + hh, hw, hh, color, window),
        '\u{2598}' => fill_rect(x, y, hw, hh, color, window),
        '\u{2599}' => {
            fill_rect(x, y, hw, h, color, window);
            fill_rect(x + hw, y + hh, hw, hh, color, window);
        }
        '\u{259A}' => {
            fill_rect(x, y, hw, hh, color, window);
            fill_rect(x + hw, y + hh, hw, hh, color, window);
        }
        '\u{259B}' => {
            fill_rect(x, y, w, hh, color, window);
            fill_rect(x, y + hh, hw, hh, color, window);
        }
        '\u{259C}' => {
            fill_rect(x, y, w, hh, color, window);
            fill_rect(x + hw, y + hh, hw, hh, color, window);
        }
        '\u{259D}' => fill_rect(x + hw, y, hw, hh, color, window),
        '\u{259E}' => {
            fill_rect(x + hw, y, hw, hh, color, window);
            fill_rect(x, y + hh, hw, hh, color, window);
        }
        '\u{259F}' => {
            fill_rect(x + hw, y, hw, h, color, window);
            fill_rect(x, y + hh, hw, hh, color, window);
        }
        _ => {}
    }
}

fn paint_powerline(ch: char, x: f32, y: f32, w: f32, h: f32, color: Hsla, window: &mut Window) {
    let mid_y = y + h * 0.5;

    match ch {
        '\u{E0B0}' => {
            let mut builder = PathBuilder::fill();

            builder.move_to(point(px(x), px(y)));
            builder.line_to(point(px(x + w), px(mid_y)));
            builder.line_to(point(px(x), px(y + h)));
            builder.close();

            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        }
        '\u{E0B1}' => {
            let mut builder = PathBuilder::stroke(px(1.2));

            builder.move_to(point(px(x), px(y)));
            builder.line_to(point(px(x + w), px(mid_y)));
            builder.line_to(point(px(x), px(y + h)));

            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        }
        '\u{E0B2}' => {
            let mut builder = PathBuilder::fill();

            builder.move_to(point(px(x + w), px(y)));
            builder.line_to(point(px(x), px(mid_y)));
            builder.line_to(point(px(x + w), px(y + h)));
            builder.close();

            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        }
        '\u{E0B3}' => {
            let mut builder = PathBuilder::stroke(px(1.2));

            builder.move_to(point(px(x + w), px(y)));
            builder.line_to(point(px(x), px(mid_y)));
            builder.line_to(point(px(x + w), px(y + h)));

            if let Ok(path) = builder.build() {
                window.paint_path(path, color);
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arm {
    None,
    Light,
    Heavy,
    Double,
}

fn paint_box_drawing(
    ch: char,
    [x, y, w, h]: [f32; 4],
    scale: f32,
    color: Hsla,
    window: &mut Window,
) {
    let light = (1.0f32).max(1.0 / scale);
    let heavy = (light * 2.0).min(w * 0.35);
    let gap = (light * 2.0).max(1.5);
    let cx = snap(x + w * 0.5, scale);
    let cy = snap(y + h * 0.5, scale);

    // Rounded corners U+256D..=U+2570.
    if matches!(ch, '\u{256D}'..='\u{2570}') {
        let mut builder = PathBuilder::stroke(px(light));

        match ch {
            '\u{256D}' => {
                builder.move_to(point(px(x + w), px(cy)));
                builder.curve_to(point(px(cx), px(y + h)), point(px(cx), px(cy)));
            }
            '\u{256E}' => {
                builder.move_to(point(px(x), px(cy)));
                builder.curve_to(point(px(cx), px(y + h)), point(px(cx), px(cy)));
            }
            '\u{256F}' => {
                builder.move_to(point(px(x), px(cy)));
                builder.curve_to(point(px(cx), px(y)), point(px(cx), px(cy)));
            }
            '\u{2570}' => {
                builder.move_to(point(px(x + w), px(cy)));
                builder.curve_to(point(px(cx), px(y)), point(px(cx), px(cy)));
            }
            _ => {}
        }

        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }

        return;
    }

    // Diagonals U+2571..=U+2573.
    if matches!(ch, '\u{2571}'..='\u{2573}') {
        let mut builder = PathBuilder::stroke(px(light));

        if matches!(ch, '\u{2571}' | '\u{2573}') {
            builder.move_to(point(px(x + w), px(y)));
            builder.line_to(point(px(x), px(y + h)));
        }

        if matches!(ch, '\u{2572}' | '\u{2573}') {
            builder.move_to(point(px(x), px(y)));
            builder.line_to(point(px(x + w), px(y + h)));
        }

        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }

        return;
    }

    // Dashed horizontal/vertical lines.
    match ch {
        '\u{2504}' | '\u{2505}' | '\u{2508}' | '\u{2509}' | '\u{254C}' | '\u{254D}' => {
            let thick = if matches!(ch, '\u{2505}' | '\u{2509}' | '\u{254D}') {
                heavy
            } else {
                light
            };

            let count = match ch {
                '\u{254C}' | '\u{254D}' => 2,
                '\u{2504}' | '\u{2505}' => 3,
                _ => 4,
            };

            let step = w / count as f32;

            for i in 0..count {
                fill_rect(
                    x + i as f32 * step,
                    cy - thick * 0.5,
                    step * 0.6,
                    thick,
                    color,
                    window,
                );
            }

            return;
        }
        '\u{2506}' | '\u{2507}' | '\u{250A}' | '\u{250B}' | '\u{254E}' | '\u{254F}' => {
            let thick = if matches!(ch, '\u{2507}' | '\u{250B}' | '\u{254F}') {
                heavy
            } else {
                light
            };

            let count = match ch {
                '\u{254E}' | '\u{254F}' => 2,
                '\u{2506}' | '\u{2507}' => 3,
                _ => 4,
            };

            let step = h / count as f32;

            for i in 0..count {
                fill_rect(
                    cx - thick * 0.5,
                    y + i as f32 * step,
                    thick,
                    step * 0.6,
                    color,
                    window,
                );
            }

            return;
        }
        _ => {}
    }

    let (up, right, down, left) = box_arms(ch);

    let draw_h = |arm: Arm, x0: f32, x1: f32, window: &mut Window| match arm {
        Arm::None => {}
        Arm::Light => fill_rect(x0, cy - light * 0.5, x1 - x0, light, color, window),
        Arm::Heavy => fill_rect(x0, cy - heavy * 0.5, x1 - x0, heavy, color, window),
        Arm::Double => {
            fill_rect(
                x0,
                cy - gap * 0.5 - light * 0.5,
                x1 - x0,
                light,
                color,
                window,
            );

            fill_rect(
                x0,
                cy + gap * 0.5 - light * 0.5,
                x1 - x0,
                light,
                color,
                window,
            );
        }
    };

    let draw_v = |arm: Arm, y0: f32, y1: f32, window: &mut Window| match arm {
        Arm::None => {}
        Arm::Light => fill_rect(cx - light * 0.5, y0, light, y1 - y0, color, window),
        Arm::Heavy => fill_rect(cx - heavy * 0.5, y0, heavy, y1 - y0, color, window),
        Arm::Double => {
            fill_rect(
                cx - gap * 0.5 - light * 0.5,
                y0,
                light,
                y1 - y0,
                color,
                window,
            );

            fill_rect(
                cx + gap * 0.5 - light * 0.5,
                y0,
                light,
                y1 - y0,
                color,
                window,
            );
        }
    };

    let center_pad = if matches!(up, Arm::Heavy)
        || matches!(down, Arm::Heavy)
        || matches!(left, Arm::Heavy)
        || matches!(right, Arm::Heavy)
    {
        heavy * 0.5
    } else {
        light * 0.5
    };

    draw_h(left, x, cx + center_pad, window);
    draw_h(right, cx - center_pad, x + w, window);
    draw_v(up, y, cy + center_pad, window);
    draw_v(down, cy - center_pad, y + h, window);
}

fn box_arms(ch: char) -> (Arm, Arm, Arm, Arm) {
    use Arm::{Double as D, Heavy as H, Light as L, None as N};

    match ch {
        '\u{2500}' => (N, L, N, L),
        '\u{2501}' => (N, H, N, H),
        '\u{2502}' => (L, N, L, N),
        '\u{2503}' => (H, N, H, N),
        '\u{250C}' => (N, L, L, N),
        '\u{250D}' => (N, H, L, N),
        '\u{250E}' => (N, L, H, N),
        '\u{250F}' => (N, H, H, N),
        '\u{2510}' => (N, N, L, L),
        '\u{2511}' => (N, N, L, H),
        '\u{2512}' => (N, N, H, L),
        '\u{2513}' => (N, N, H, H),
        '\u{2514}' => (L, L, N, N),
        '\u{2515}' => (L, H, N, N),
        '\u{2516}' => (H, L, N, N),
        '\u{2517}' => (H, H, N, N),
        '\u{2518}' => (L, N, N, L),
        '\u{2519}' => (L, N, N, H),
        '\u{251A}' => (H, N, N, L),
        '\u{251B}' => (H, N, N, H),
        '\u{251C}' => (L, L, L, N),
        '\u{251D}' => (L, H, L, N),
        '\u{251E}' => (H, L, L, N),
        '\u{251F}' => (L, L, H, N),
        '\u{2520}' => (H, L, H, N),
        '\u{2521}' => (H, H, L, N),
        '\u{2522}' => (L, H, H, N),
        '\u{2523}' => (H, H, H, N),
        '\u{2524}' => (L, N, L, L),
        '\u{2525}' => (L, N, L, H),
        '\u{2526}' => (H, N, L, L),
        '\u{2527}' => (L, N, H, L),
        '\u{2528}' => (H, N, H, L),
        '\u{2529}' => (H, N, L, H),
        '\u{252A}' => (L, N, H, H),
        '\u{252B}' => (H, N, H, H),
        '\u{252C}' => (N, L, L, L),
        '\u{252D}' => (N, L, L, H),
        '\u{252E}' => (N, H, L, L),
        '\u{252F}' => (N, H, L, H),
        '\u{2530}' => (N, L, H, L),
        '\u{2531}' => (N, L, H, H),
        '\u{2532}' => (N, H, H, L),
        '\u{2533}' => (N, H, H, H),
        '\u{2534}' => (L, L, N, L),
        '\u{2535}' => (L, L, N, H),
        '\u{2536}' => (L, H, N, L),
        '\u{2537}' => (L, H, N, H),
        '\u{2538}' => (H, L, N, L),
        '\u{2539}' => (H, L, N, H),
        '\u{253A}' => (H, H, N, L),
        '\u{253B}' => (H, H, N, H),
        '\u{253C}' => (L, L, L, L),
        '\u{253D}' => (L, L, L, H),
        '\u{253E}' => (L, H, L, L),
        '\u{253F}' => (L, H, L, H),
        '\u{2540}' => (H, L, L, L),
        '\u{2541}' => (L, L, H, L),
        '\u{2542}' => (H, L, H, L),
        '\u{2543}' => (H, L, L, H),
        '\u{2544}' => (H, H, L, L),
        '\u{2545}' => (L, L, H, H),
        '\u{2546}' => (L, H, H, L),
        '\u{2547}' => (H, H, L, H),
        '\u{2548}' => (L, H, H, H),
        '\u{2549}' => (H, L, H, H),
        '\u{254A}' => (H, H, H, L),
        '\u{254B}' => (H, H, H, H),
        '\u{2550}' => (N, D, N, D),
        '\u{2551}' => (D, N, D, N),
        '\u{2552}' => (N, D, L, N),
        '\u{2553}' => (N, L, D, N),
        '\u{2554}' => (N, D, D, N),
        '\u{2555}' => (N, N, L, D),
        '\u{2556}' => (N, N, D, L),
        '\u{2557}' => (N, N, D, D),
        '\u{2558}' => (L, D, N, N),
        '\u{2559}' => (D, L, N, N),
        '\u{255A}' => (D, D, N, N),
        '\u{255B}' => (L, N, N, D),
        '\u{255C}' => (D, N, N, L),
        '\u{255D}' => (D, N, N, D),
        '\u{255E}' => (L, D, L, N),
        '\u{255F}' => (D, L, D, N),
        '\u{2560}' => (D, D, D, N),
        '\u{2561}' => (L, N, L, D),
        '\u{2562}' => (D, N, D, L),
        '\u{2563}' => (D, N, D, D),
        '\u{2564}' => (N, D, L, D),
        '\u{2565}' => (N, L, D, L),
        '\u{2566}' => (N, D, D, D),
        '\u{2567}' => (L, D, N, D),
        '\u{2568}' => (D, L, N, L),
        '\u{2569}' => (D, D, N, D),
        '\u{256A}' => (L, D, L, D),
        '\u{256B}' => (D, L, D, L),
        '\u{256C}' => (D, D, D, D),
        '\u{2574}' => (N, N, N, L),
        '\u{2575}' => (L, N, N, N),
        '\u{2576}' => (N, L, N, N),
        '\u{2577}' => (N, N, L, N),
        '\u{2578}' => (N, N, N, H),
        '\u{2579}' => (H, N, N, N),
        '\u{257A}' => (N, H, N, N),
        '\u{257B}' => (N, N, H, N),
        '\u{257C}' => (N, H, N, L),
        '\u{257D}' => (L, N, H, N),
        '\u{257E}' => (N, L, N, H),
        '\u{257F}' => (H, N, L, N),
        _ => (N, N, N, N),
    }
}
