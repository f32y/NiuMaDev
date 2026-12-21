use std::sync::Arc;

use gpui::{
    App, Bounds, ContentMask, Corners, Edges, Font, Hsla, PaintQuad, PathBuilder, Pixels,
    TextAlign, TextRun, Window, fill, point, px, quad, size, transparent_black,
};
use nmd_terminal::{
    BlockPlacement, CursorShape, CursorSnapshot, IncompletePlacement, SelectionRange,
    SnapshotPlacement, SnapshotRow, UnderlineStyle, compute_run_geometry,
};

use crate::block_list::BlockChrome;
use crate::config::{TerminalTheme, rgb_to_hsla};
use crate::display_line::{DecorationSpan, DisplayLine, ShapedLineCache, VectorGlyph};
use crate::graphics::{FrozenImageCache, GenerationStore, ImageGeneration, expanded_full_bounds};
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
    pub search_matches: &'a [(u16, u16, usize)],
    pub active_match_index: Option<usize>,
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

    for &(start_col, end_col, match_idx) in params.search_matches {
        if end_col <= start_col {
            continue;
        }

        let x = origin_x + f32::from(start_col) * cell_w;
        let w = f32::from(end_col - start_col) * cell_w;

        let color = if params.active_match_index == Some(match_idx) {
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
    if line.has_visible_text() {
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
    if placements.is_empty()
        || !generations.has_live_images()
        || !placements
            .iter()
            .any(|placement| !placement.is_virtual && layer.matches(placement.z))
    {
        return;
    }

    let mask = ContentMask::new(viewport_bounds);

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

            paint_source_cropped_generation(
                &generation,
                [dest_x, dest_y, dest_w, dest_h],
                placement.source_x,
                placement.source_y,
                placement.source_width,
                placement.source_height,
                window,
            );
        }
    });
}

fn paint_source_cropped_generation(
    generation: &ImageGeneration,
    dest_rect: [f32; 4],
    source_x: u32,
    source_y: u32,
    source_width: u32,
    source_height: u32,
    window: &mut Window,
) {
    let img_w = generation.width().max(1) as f32;
    let img_h = generation.height().max(1) as f32;

    let src_w = if source_width > 0 {
        source_width as f32
    } else {
        img_w
    };

    let src_h = if source_height > 0 {
        source_height as f32
    } else {
        img_h
    };

    let u0 = (source_x as f32 / img_w).clamp(0.0, 1.0);
    let v0 = (source_y as f32 / img_h).clamp(0.0, 1.0);
    let u1 = ((source_x as f32 + src_w) / img_w).clamp(u0, 1.0);
    let v1 = ((source_y as f32 + src_h) / img_h).clamp(v0, 1.0);

    paint_cropped_generation(generation, dest_rect, [u0, v0, u1, v1], window);
}

fn paint_cropped_generation(
    generation: &ImageGeneration,
    dest_rect: [f32; 4],
    uv_rect: [f32; 4],
    window: &mut Window,
) {
    let Some([fx, fy, fw, fh]) = expanded_full_bounds(dest_rect, uv_rect) else {
        return;
    };

    let [dest_x, dest_y, dest_w, dest_h] = dest_rect;

    let clip_bounds = Bounds::new(point(px(dest_x), px(dest_y)), size(px(dest_w), px(dest_h)));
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
    if !row.meta.virtual_placeholder || placements.is_empty() || !generations.has_live_images() {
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

    let mask = ContentMask::new(viewport_bounds);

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

            paint_cropped_generation(
                &generation,
                [geom.x, geom.y, geom.width, geom.height],
                geom.source_rect,
                window,
            );
        }
    });
}

/// Paints cached Kitty graphics stored inside a frozen command block for the visible row slice,
/// recording any visible cache misses in `missing_image_ids` without blocking the paint pass.
#[allow(clippy::too_many_arguments)]
pub fn paint_frozen_block_images(
    block_id: u64,
    placements: &[BlockPlacement],
    frozen_cache: &mut FrozenImageCache,
    missing_image_ids: &mut Vec<u32>,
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

    let vp_top = f32::from(viewport_bounds.top());
    let vp_bottom = f32::from(viewport_bounds.bottom());

    let mask = ContentMask::new(viewport_bounds);

    window.with_content_mask(Some(mask), |window| {
        for placement in placements {
            let dest_y = block_content_top + placement.screen_row as f32 * cell_h;
            let dest_h = placement.grid_rows.max(1) as f32 * cell_h;

            // Cull offscreen frozen images before touching the texture cache or scheduling decode.
            if dest_y + dest_h <= vp_top || dest_y >= vp_bottom {
                continue;
            }

            let Some(generation) = frozen_cache.get(block_id, placement.image_id) else {
                if !missing_image_ids.contains(&placement.image_id) {
                    missing_image_ids.push(placement.image_id);
                }

                continue;
            };

            let dest_x = origin_x + placement.screen_col as f32 * cell_w;
            let dest_w = placement.grid_cols.max(1) as f32 * cell_w;

            paint_source_cropped_generation(
                &generation,
                [dest_x, dest_y, dest_w, dest_h],
                placement.source_x,
                placement.source_y,
                placement.source_width,
                placement.source_height,
                window,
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
    shaped_cache: &mut ShapedLineCache,
    window: &mut Window,
    cx: &mut App,
) {
    let mask = ContentMask::new(pane_bounds);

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

            let Some(header) = chrome.header.as_ref() else {
                continue;
            };

            let header_font_size = px(11.0);
            let header_line_h = px(16.0);

            let shaped =
                shaped_cache.shape_header(header, theme.header_fg, font, header_font_size, window);

            let pill_w = f32::from(shaped.width) + 12.0;
            let pill_h = 18.0;
            let pill_x = (pane_right - pill_w - 14.0).max(pane_left + 16.0);

            let pill_y = (chrome.top + 4.0).clamp(pane_top + 4.0, pane_bottom - pill_h - 4.0);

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
    let (filled, points_right) = match ch {
        '\u{E0B0}' => (true, true),
        '\u{E0B1}' => (false, true),
        '\u{E0B2}' => (true, false),
        '\u{E0B3}' => (false, false),
        _ => return,
    };

    let (base_x, tip_x) = if points_right { (x, x + w) } else { (x + w, x) };

    let mut builder = if filled {
        PathBuilder::fill()
    } else {
        PathBuilder::stroke(px(1.2))
    };

    builder.move_to(point(px(base_x), px(y)));
    builder.line_to(point(px(tip_x), px(y + h * 0.5)));
    builder.line_to(point(px(base_x), px(y + h)));

    if filled {
        builder.close();
    }

    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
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
    if let Some((start_x, end_y)) = match ch {
        '\u{256D}' => Some((x + w, y + h)),
        '\u{256E}' => Some((x, y + h)),
        '\u{256F}' => Some((x, y)),
        '\u{2570}' => Some((x + w, y)),
        _ => None,
    } {
        let mut builder = PathBuilder::stroke(px(light));

        builder.move_to(point(px(start_x), px(cy)));
        builder.curve_to(point(px(cx), px(end_y)), point(px(cx), px(cy)));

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

    // Dashed horizontal/vertical lines: (horizontal, count, is_heavy).
    if let Some((horizontal, count, is_heavy)) = match ch {
        '\u{254C}' | '\u{254D}' => Some((true, 2, ch == '\u{254D}')),
        '\u{2504}' | '\u{2505}' => Some((true, 3, ch == '\u{2505}')),
        '\u{2508}' | '\u{2509}' => Some((true, 4, ch == '\u{2509}')),
        '\u{254E}' | '\u{254F}' => Some((false, 2, ch == '\u{254F}')),
        '\u{2506}' | '\u{2507}' => Some((false, 3, ch == '\u{2507}')),
        '\u{250A}' | '\u{250B}' => Some((false, 4, ch == '\u{250B}')),
        _ => None,
    } {
        let thick = if is_heavy { heavy } else { light };

        let step = (if horizontal { w } else { h }) / count as f32;

        for i in 0..count {
            let offset = i as f32 * step;

            let (rx, ry, rw, rh) = if horizontal {
                (x + offset, cy - thick * 0.5, step * 0.6, thick)
            } else {
                (cx - thick * 0.5, y + offset, thick, step * 0.6)
            };

            fill_rect(rx, ry, rw, rh, color, window);
        }

        return;
    }

    let (up, right, down, left) = box_arms(ch);

    let draw_arm = |arm: Arm, horizontal: bool, start: f32, end: f32, window: &mut Window| {
        let len = end - start;

        let center = if horizontal { cy } else { cx };

        let paint_band = |offset: f32, thick: f32, window: &mut Window| {
            let (rx, ry, rw, rh) = if horizontal {
                (start, center + offset - thick * 0.5, len, thick)
            } else {
                (center + offset - thick * 0.5, start, thick, len)
            };

            fill_rect(rx, ry, rw, rh, color, window);
        };

        match arm {
            Arm::None => {}
            Arm::Light => paint_band(0.0, light, window),
            Arm::Heavy => paint_band(0.0, heavy, window),
            Arm::Double => {
                paint_band(-gap * 0.5, light, window);
                paint_band(gap * 0.5, light, window);
            }
        }
    };

    let center_pad = if [up, down, left, right].contains(&Arm::Heavy) {
        heavy * 0.5
    } else {
        light * 0.5
    };

    draw_arm(left, true, x, cx + center_pad, window);
    draw_arm(right, true, cx - center_pad, x + w, window);
    draw_arm(up, false, y, cy + center_pad, window);
    draw_arm(down, false, cy - center_pad, y + h, window);
}

/// Compact 4-byte-per-glyph table `(up, right, down, left)` for `U+2500..=U+257F` (`.`=None, `L`=Light, `H`=Heavy, `D`=Double).
const BOX_ARMS_TABLE: &[u8; 512] = concat!(
    ".L.L.H.HL.L.H.H.................", // 0x00..0x07
    ".................LL..HL..LH..HH.", // 0x08..0x0F
    "..LL..LH..HL..HHLL..LH..HL..HH..", // 0x10..0x17
    "L..LL..HH..LH..HLLL.LHL.HLL.LLH.", // 0x18..0x1F
    "HLH.HHL.LHH.HHH.L.LLL.LHH.LLL.HL", // 0x20..0x27
    "H.HLH.LHL.HHH.HH.LLL.LLH.HLL.HLH", // 0x28..0x2F
    ".LHL.LHH.HHL.HHHLL.LLL.HLH.LLH.H", // 0x30..0x37
    "HL.LHL.HHH.LHH.HLLLLLLLHLHLLLHLH", // 0x38..0x3F
    "HLLLLLHLHLHLHLLHHHLLLLHHLHHLHHLH", // 0x40..0x47
    "LHHHHLHHHHHLHHHH................", // 0x48..0x4F
    ".D.DD.D..DL..LD..DD...LD..DL..DD", // 0x50..0x57
    "LD..DL..DD..L..DD..LD..DLDL.DLD.", // 0x58..0x5F
    "DDD.L.LDD.DLD.DD.DLD.LDL.DDDLD.D", // 0x60..0x67
    "DL.LDD.DLDLDDLDLDDDD............", // 0x68..0x6F
    "...................LL....L....L.", // 0x70..0x77
    "...HH....H....H..H.LL.H..L.HH.L.", // 0x78..0x7F
)
.as_bytes()
.first_chunk::<512>()
.unwrap();

fn box_arms(ch: char) -> (Arm, Arm, Arm, Arm) {
    let idx = (ch as u32).wrapping_sub(0x2500) as usize;

    if idx >= 128 {
        return (Arm::None, Arm::None, Arm::None, Arm::None);
    }

    let decode = |b: u8| match b {
        b'L' => Arm::Light,
        b'H' => Arm::Heavy,
        b'D' => Arm::Double,
        _ => Arm::None,
    };

    let o = idx * 4;

    (
        decode(BOX_ARMS_TABLE[o]),
        decode(BOX_ARMS_TABLE[o + 1]),
        decode(BOX_ARMS_TABLE[o + 2]),
        decode(BOX_ARMS_TABLE[o + 3]),
    )
}
