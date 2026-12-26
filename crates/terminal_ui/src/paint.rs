use std::sync::Arc;

use gpui::{
    App, Bounds, ContentMask, Corners, Edges, Font, Hsla, PaintQuad, PathBuilder, Pixels,
    TextAlign, TextRun, Window, fill, point, px, quad, size, transparent_black,
};
use nmd_terminal::{
    BlockPlacement, CursorShape, CursorSnapshot, IncompletePlacement, SearchMatchIndex,
    SearchMatchLocation, SelectionRange, SnapshotPlacement, SnapshotRow, UnderlineStyle,
    compute_run_geometry,
};

use crate::config::{TerminalTheme, rgb_to_hsla};
use crate::display_line::{DecorationSpan, DisplayLine, ShapedLineCache, VectorGlyph};
use crate::graphics::{FrozenImageCache, GenerationStore, ImageGeneration, expanded_full_bounds};
use crate::viewport::{BLOCK_ACCENT_WIDTH_PX, BlockChrome, CellMetrics, HoveredLink};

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

/// Per-frame theme, text-run, selection, link, and search highlight state shared across surfaces.
pub struct RowPaintStyle {
    pub base_run: TextRun,
    pub theme: TerminalTheme,
    pub selection: Option<SelectionRange>,
    pub hovered_link: Option<HoveredLink>,
    pub search_index: Arc<SearchMatchIndex>,
    pub active_match_index: Option<usize>,
}

/// Shared row-painting geometry and highlight context for both live and frozen surfaces.
pub struct RowSurface<'a> {
    pub origin_x: f32,
    pub origin_y: f32,
    pub unified_start: usize,
    pub cell: CellMetrics,
    pub cols: u16,
    pub clip_bounds: Bounds<Pixels>,
    pub style: &'a RowPaintStyle,
}

impl<'a> RowSurface<'a> {
    fn fill_cells(&self, col: u16, count: u16, y: f32, h: f32, color: Hsla, window: &mut Window) {
        let cw = self.cell.width_px;

        fill_rect(
            self.origin_x + f32::from(col) * cw,
            y,
            f32::from(count) * cw,
            h,
            color,
            window,
        );
    }

    /// Paints batched cell backgrounds, search highlights, and selection tint for `rows`.
    pub fn paint_backgrounds<'r>(
        &self,
        rows: impl IntoIterator<Item = (usize, &'r DisplayLine)>,
        mut location_for_row: impl FnMut(usize) -> SearchMatchLocation,
        window: &mut Window,
    ) {
        let ch = self.cell.height_px;
        let s = self.style;

        for (local_row, line) in rows {
            let y = self.origin_y + local_row as f32 * ch;

            for bg in &line.backgrounds {
                self.fill_cells(bg.col, bg.width, y, ch, rgb_to_hsla(bg.color, 1.0), window);
            }

            for &(start, end, idx) in s.search_index.matches_for(&location_for_row(local_row)) {
                if end > start {
                    let color = if s.active_match_index == Some(idx) {
                        s.theme.search_active_bg
                    } else {
                        s.theme.search_match_bg
                    };

                    self.fill_cells(start, end - start, y, ch, color, window);
                }
            }

            if let Some(sel) = s.selection
                && let Some((start, end)) =
                    sel.line_col_bounds(self.unified_start + local_row, self.cols)
            {
                self.fill_cells(
                    start,
                    end.saturating_sub(start) + 1,
                    y,
                    ch,
                    s.theme.selection_bg,
                    window,
                );
            }
        }
    }

    /// Paints shaped text, procedural vector glyphs, SGR decorations, and hovered link underlines.
    pub fn paint_foregrounds<'r>(
        &self,
        rows: impl IntoIterator<Item = (usize, &'r DisplayLine)>,
        shaped_cache: &mut ShapedLineCache,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (cw, ch) = (self.cell.width_px, self.cell.height_px);
        let font_size = px(self.cell.font_size_px);
        let scale = window.scale_factor().max(1.0);
        let s = self.style;

        for (local_row, line) in rows {
            let y = self.origin_y + local_row as f32 * ch;

            if line.has_visible_text {
                let shaped = shaped_cache.shape_line(line, cw, font_size, &s.base_run, window);

                let _ = shaped.paint(
                    point(px(self.origin_x), px(y)),
                    px(ch),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }

            for glyph in &line.vector_glyphs {
                let gx = self.origin_x + f32::from(glyph.col) * cw;
                paint_vector_glyph(*glyph, [gx, y, cw, ch], scale, window);
            }

            for span in &line.decorations {
                paint_decoration_span(*span, [self.origin_x, y, cw, ch], window);
            }

            if let Some(hovered) = &s.hovered_link {
                let target_line = self.unified_start + local_row;
                let uy = y + (ch - 1.5).max(1.0);

                for &(seg_line, col, count) in &hovered.segments {
                    if seg_line == target_line && count > 0 {
                        self.fill_cells(col, count, uy, 1.0, s.theme.link_color, window);
                    }
                }
            }
        }
    }

    /// Paints the static cursor (block/bar/underline when focused, 1px outline when unfocused).
    pub fn paint_cursor(
        &self,
        cursor: &CursorSnapshot,
        origin_y: f32,
        color: Hsla,
        focused: bool,
        cell_occupied: bool,
        window: &mut Window,
    ) {
        if !cursor.visible || !cursor.in_viewport {
            return;
        }

        let (cw, ch) = (self.cell.width_px, self.cell.height_px);
        let x = self.origin_x + f32::from(cursor.col) * cw;
        let y = origin_y + f32::from(cursor.row) * ch;

        if !focused {
            window.paint_quad(PaintQuad {
                bounds: Bounds::new(point(px(x), px(y)), size(px(cw), px(ch))),
                corner_radii: Corners::default(),
                background: transparent_black().into(),
                border_widths: Edges::all(px(1.0)),
                border_color: color,
                border_style: Default::default(),
            });

            return;
        }

        match cursor.shape {
            CursorShape::Block if !cell_occupied => fill_rect(x, y, cw, ch, color, window),
            CursorShape::Bar => fill_rect(x, y, 2.0, ch, color, window),
            CursorShape::Underline => fill_rect(x, y + (ch - 2.0).max(0.0), cw, 2.0, color, window),
            CursorShape::Block | CursorShape::Hidden => {}
        }
    }

    /// Paints non-virtual Kitty graphics placements for one z-layer, clipped to `clip_bounds`.
    pub fn paint_live_kitty_layer(
        &self,
        placements: &[SnapshotPlacement],
        layer: KittyZLayer,
        generations: &GenerationStore,
        origin_y: f32,
        window: &mut Window,
    ) {
        if placements.is_empty()
            || !generations.has_live_images()
            || !placements
                .iter()
                .any(|p| !p.is_virtual && layer.matches(p.z))
        {
            return;
        }

        let (cw, ch) = (self.cell.width_px, self.cell.height_px);

        window.with_content_mask(Some(ContentMask::new(self.clip_bounds)), |window| {
            for p in placements {
                if p.is_virtual || !layer.matches(p.z) {
                    continue;
                }
                let Some(img) = generations.get(p.image_id) else {
                    continue;
                };

                let dest = [
                    self.origin_x + p.viewport_col as f32 * cw + p.cell_x_offset as f32,
                    origin_y + p.viewport_row as f32 * ch + p.cell_y_offset as f32,
                    nonzero_or(p.pixel_width, p.grid_cols.max(1) as f32 * cw),
                    nonzero_or(p.pixel_height, p.grid_rows.max(1) as f32 * ch),
                ];

                paint_source_cropped_generation(
                    &img,
                    dest,
                    [p.source_x, p.source_y, p.source_width, p.source_height],
                    window,
                );
            }
        });
    }

    /// Decodes and paints `U+10EEEE` Kitty Unicode virtual placement runs across `rows`.
    pub fn paint_virtual_placeholders<'r>(
        &self,
        rows: impl IntoIterator<Item = (usize, &'r SnapshotRow)>,
        placements: &[SnapshotPlacement],
        generations: &GenerationStore,
        window: &mut Window,
    ) {
        if placements.is_empty() || !generations.has_live_images() {
            return;
        }

        let mut runs: Vec<(usize, usize, IncompletePlacement)> = Vec::new();

        for (screen_line, row) in rows {
            if !row.meta.virtual_placeholder {
                continue;
            }

            let row_start = runs.len();

            for cell in &row.cells {
                let Some(piece) = IncompletePlacement::from_cell(
                    cell.style.fg,
                    cell.style.underline_color,
                    cell.text.as_str(),
                ) else {
                    continue;
                };

                if let Some((_, start_col, prev)) = runs[row_start..].last_mut()
                    && *start_col + prev.width as usize == cell.col as usize
                    && prev.can_append(&piece)
                {
                    prev.append();
                } else {
                    runs.push((screen_line, cell.col as usize, piece));
                }
            }
        }

        if runs.is_empty() {
            return;
        }

        window.with_content_mask(Some(ContentMask::new(self.clip_bounds)), |window| {
            for (line, start_col, incomplete) in runs {
                let run = incomplete.complete();

                let Some(p) = placements.iter().find(|i| {
                    i.is_virtual
                        && i.image_id == run.image_id
                        && (run.placement_id == 0 || i.placement_id == run.placement_id)
                }) else {
                    continue;
                };
                let Some(img) = generations.get(run.image_id) else {
                    continue;
                };
                let Some(g) = compute_run_geometry(
                    &run,
                    p.grid_cols.max(1),
                    p.grid_rows.max(1),
                    img.width(),
                    img.height(),
                    self.cell.width_px,
                    self.cell.height_px,
                    self.origin_x,
                    self.origin_y,
                    line,
                    start_col,
                ) else {
                    continue;
                };

                paint_cropped_generation(
                    &img,
                    [g.x, g.y, g.width, g.height],
                    g.source_rect,
                    window,
                );
            }
        });
    }

    /// Paints cached Kitty graphics inside a frozen command block for the visible slice.
    pub fn paint_frozen_images(
        &self,
        block_id: u64,
        placements: &[BlockPlacement],
        frozen_cache: &mut FrozenImageCache,
        missing_ids: &mut Vec<u32>,
        window: &mut Window,
    ) {
        if placements.is_empty() {
            return;
        }

        let (cw, ch) = (self.cell.width_px, self.cell.height_px);
        let (vp_top, vp_bottom) = (
            f32::from(self.clip_bounds.top()),
            f32::from(self.clip_bounds.bottom()),
        );

        window.with_content_mask(Some(ContentMask::new(self.clip_bounds)), |window| {
            for p in placements {
                let dest_y = self.origin_y + p.screen_row as f32 * ch;
                let dest_h = p.grid_rows.max(1) as f32 * ch;

                if dest_y + dest_h <= vp_top || dest_y >= vp_bottom {
                    continue;
                }
                let Some(img) = frozen_cache.get(block_id, p.image_id) else {
                    if !missing_ids.contains(&p.image_id) {
                        missing_ids.push(p.image_id);
                    }
                    continue;
                };

                let dest = [
                    self.origin_x + p.screen_col as f32 * cw,
                    dest_y,
                    p.grid_cols.max(1) as f32 * cw,
                    dest_h,
                ];

                paint_source_cropped_generation(
                    &img,
                    dest,
                    [p.source_x, p.source_y, p.source_width, p.source_height],
                    window,
                );
            }
        });
    }
}

fn nonzero_or(value: u32, fallback: f32) -> f32 {
    if value > 0 { value as f32 } else { fallback }
}

fn paint_decoration_span(span: DecorationSpan, [ox, oy, cw, ch]: [f32; 4], window: &mut Window) {
    let x = ox + f32::from(span.start_col) * cw;
    let w = f32::from(span.end_col.saturating_sub(span.start_col)) * cw;

    if w <= 0.0 {
        return;
    }

    let u_color = rgb_to_hsla(span.underline_color, 1.0);
    let base_y = oy + (ch - 2.0).max(1.0);

    match span.underline {
        UnderlineStyle::Double => {
            fill_rect(x, (base_y - 1.5).max(oy), w, 1.0, u_color, window);
            fill_rect(x, base_y + 0.5, w, 1.0, u_color, window);
        }
        UnderlineStyle::Dotted => {
            let mut cursor = x;

            while cursor < x + w {
                fill_rect(
                    cursor,
                    base_y,
                    (x + w - cursor).min(1.5),
                    1.0,
                    u_color,
                    window,
                );

                cursor += 3.0;
            }
        }
        _ => {}
    }

    if span.overline {
        fill_rect(x, oy, w, 1.0, rgb_to_hsla(span.overline_color, 1.0), window);
    }
}

fn paint_source_cropped_generation(
    img: &ImageGeneration,
    dest: [f32; 4],
    [sx, sy, sw, sh]: [u32; 4],
    window: &mut Window,
) {
    let (iw, ih) = (img.width().max(1) as f32, img.height().max(1) as f32);
    let u0 = (sx as f32 / iw).clamp(0.0, 1.0);
    let v0 = (sy as f32 / ih).clamp(0.0, 1.0);
    let u1 = ((sx as f32 + nonzero_or(sw, iw)) / iw).clamp(u0, 1.0);
    let v1 = ((sy as f32 + nonzero_or(sh, ih)) / ih).clamp(v0, 1.0);
    paint_cropped_generation(img, dest, [u0, v0, u1, v1], window);
}

fn paint_cropped_generation(
    img: &ImageGeneration,
    dest: [f32; 4],
    uv: [f32; 4],
    window: &mut Window,
) {
    let Some([fx, fy, fw, fh]) = expanded_full_bounds(dest, uv) else {
        return;
    };

    let [dx, dy, dw, dh] = dest;
    img.mark_uploaded();

    let _ = window.paint_image(
        Bounds::new(point(px(dx), px(dy)), size(px(dw), px(dh))),
        Bounds::new(point(px(fx), px(fy)), size(px(fw), px(fh))),
        Corners::default(),
        Arc::clone(img.image()),
        0,
        false,
    );
}

/// Paints full-width 1px horizontal separators between command blocks before list items paint.
pub fn paint_block_separators(
    chrome_list: &[BlockChrome],
    pane_bounds: Bounds<Pixels>,
    theme: &TerminalTheme,
    window: &mut Window,
) {
    let (left, width) = (
        f32::from(pane_bounds.left()),
        f32::from(pane_bounds.size.width),
    );
    let (top, bottom) = (
        f32::from(pane_bounds.top()),
        f32::from(pane_bounds.bottom()),
    );

    for chrome in chrome_list {
        if chrome.item_ix > 0 && chrome.top >= top && chrome.top <= bottom {
            fill_rect(left, chrome.top, width, 1.0, theme.block_separator, window);
        }
    }
}

/// Paints left 4px status accent bars and top-right command summary headers outside the list mask.
pub fn paint_block_chrome_foreground(
    chrome_list: &[BlockChrome],
    pane_bounds: Bounds<Pixels>,
    theme: &TerminalTheme,
    font: &Font,
    shaped_cache: &mut ShapedLineCache,
    window: &mut Window,
    cx: &mut App,
) {
    let (left, right) = (
        f32::from(pane_bounds.left()),
        f32::from(pane_bounds.right()),
    );
    let (top, bottom) = (
        f32::from(pane_bounds.top()),
        f32::from(pane_bounds.bottom()),
    );

    window.with_content_mask(Some(ContentMask::new(pane_bounds)), |window| {
        for chrome in chrome_list {
            let (c_top, c_bottom) = (chrome.top.max(top), chrome.bottom.min(bottom));

            if c_bottom <= c_top {
                continue;
            }

            fill_rect(
                left,
                c_top + 2.0,
                BLOCK_ACCENT_WIDTH_PX,
                (c_bottom - c_top - 4.0).max(2.0),
                chrome.accent,
                window,
            );

            let Some(header) = chrome.header.as_ref() else {
                continue;
            };

            let shaped = shaped_cache.shape_header(header, theme.header_fg, font, px(11.0), window);
            let pill_w = f32::from(shaped.width) + 12.0;
            let pill_x = (right - pill_w - 14.0).max(left + 16.0);
            let pill_y = (chrome.top + 4.0).clamp(top + 4.0, bottom - 22.0);

            window.paint_quad(quad(
                Bounds::new(point(px(pill_x), px(pill_y)), size(px(pill_w), px(18.0))),
                Corners::all(px(4.0)),
                theme.header_bg,
                Edges::all(px(1.0)),
                theme.block_separator,
                Default::default(),
            ));

            let _ = shaped.paint(
                point(px(pill_x + 6.0), px(pill_y + 1.0)),
                px(16.0),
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

fn fill_rect(x: f32, y: f32, w: f32, h: f32, color: Hsla, window: &mut Window) {
    if w > 0.0 && h > 0.0 {
        window.paint_quad(fill(
            Bounds::new(point(px(x), px(y)), size(px(w), px(h))),
            color,
        ));
    }
}

fn paint_path(
    mut builder: PathBuilder,
    color: Hsla,
    window: &mut Window,
    build: impl FnOnce(&mut PathBuilder),
) {
    build(&mut builder);
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn paint_vector_glyph(glyph: VectorGlyph, rect: [f32; 4], scale: f32, window: &mut Window) {
    let color = rgb_to_hsla(glyph.fg, 1.0);

    match glyph.ch {
        '\u{2580}'..='\u{259F}' => paint_block_element(glyph.ch, rect, color, window),
        '\u{E0B0}'..='\u{E0B3}' => paint_powerline(glyph.ch, rect, color, window),
        '\u{2500}'..='\u{257F}' => paint_box_drawing(glyph.ch, rect, scale, color, window),
        _ => {}
    }
}

/// Bitmasks `(TL=8, TR=4, BL=2, BR=1)` for Unicode quadrant block elements `U+2596..=U+259F`.
const QUADRANT_MASKS: [u8; 10] = [
    0b0010, 0b0001, 0b1000, 0b1011, 0b1001, 0b1110, 0b1101, 0b0100, 0b0110, 0b0111,
];

fn paint_block_element(ch: char, [x, y, w, h]: [f32; 4], color: Hsla, window: &mut Window) {
    let (hw, hh) = (w * 0.5, h * 0.5);

    match ch {
        '\u{2580}' => fill_rect(x, y, w, hh, color, window),
        '\u{2581}'..='\u{2588}' => {
            let bh = h * ((ch as u32 - 0x2580) as f32 / 8.0);
            fill_rect(x, y + h - bh, w, bh, color, window);
        }
        '\u{2589}'..='\u{258F}' => {
            fill_rect(
                x,
                y,
                w * ((8 - (ch as u32 - 0x2588)) as f32 / 8.0),
                h,
                color,
                window,
            );
        }
        '\u{2590}' => fill_rect(x + hw, y, hw, h, color, window),
        '\u{2591}'..='\u{2593}' => {
            fill_rect(
                x,
                y,
                w,
                h,
                color.alpha((ch as u32 - 0x2590) as f32 * 0.25),
                window,
            );
        }
        '\u{2594}' => fill_rect(x, y, w, h / 8.0, color, window),
        '\u{2595}' => fill_rect(x + w * (7.0 / 8.0), y, w / 8.0, h, color, window),
        '\u{2596}'..='\u{259F}' => {
            let mask = QUADRANT_MASKS[(ch as u32 - 0x2596) as usize];

            for (bit, qx, qy) in [
                (8, x, y),
                (4, x + hw, y),
                (2, x, y + hh),
                (1, x + hw, y + hh),
            ] {
                if mask & bit != 0 {
                    fill_rect(qx, qy, hw, hh, color, window);
                }
            }
        }
        _ => {}
    }
}

fn paint_powerline(ch: char, [x, y, w, h]: [f32; 4], color: Hsla, window: &mut Window) {
    let (filled, right) = match ch {
        '\u{E0B0}' => (true, true),
        '\u{E0B1}' => (false, true),
        '\u{E0B2}' => (true, false),
        '\u{E0B3}' => (false, false),
        _ => return,
    };

    let (base_x, tip_x) = if right { (x, x + w) } else { (x + w, x) };

    let builder = if filled {
        PathBuilder::fill()
    } else {
        PathBuilder::stroke(px(1.2))
    };

    paint_path(builder, color, window, |b| {
        b.move_to(point(px(base_x), px(y)));
        b.line_to(point(px(tip_x), px(y + h * 0.5)));
        b.line_to(point(px(base_x), px(y + h)));
        if filled {
            b.close();
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arm {
    None,
    Light,
    Heavy,
    Double,
}

fn paint_box_arm(
    arm: Arm,
    horizontal: bool,
    [start, end, center]: [f32; 3],
    [light, heavy, gap]: [f32; 3],
    color: Hsla,
    window: &mut Window,
) {
    let bands: &[(f32, f32)] = match arm {
        Arm::None => return,
        Arm::Light => &[(0.0, light)],
        Arm::Heavy => &[(0.0, heavy)],
        Arm::Double => &[(-gap * 0.5, light), (gap * 0.5, light)],
    };

    let len = end - start;

    for &(offset, thick) in bands {
        let pos = center + offset - thick * 0.5;

        let (rx, ry, rw, rh) = if horizontal {
            (start, pos, len, thick)
        } else {
            (pos, start, thick, len)
        };

        fill_rect(rx, ry, rw, rh, color, window);
    }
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
    let (cx, cy) = (snap(x + w * 0.5, scale), snap(y + h * 0.5, scale));

    if let Some((sx, ey)) = match ch {
        '\u{256D}' => Some((x + w, y + h)),
        '\u{256E}' => Some((x, y + h)),
        '\u{256F}' => Some((x, y)),
        '\u{2570}' => Some((x + w, y)),
        _ => None,
    } {
        paint_path(PathBuilder::stroke(px(light)), color, window, |b| {
            b.move_to(point(px(sx), px(cy)));
            b.curve_to(point(px(cx), px(ey)), point(px(cx), px(cy)));
        });
        return;
    }

    if matches!(ch, '\u{2571}'..='\u{2573}') {
        paint_path(PathBuilder::stroke(px(light)), color, window, |b| {
            if matches!(ch, '\u{2571}' | '\u{2573}') {
                b.move_to(point(px(x + w), px(y)));
                b.line_to(point(px(x), px(y + h)));
            }
            if matches!(ch, '\u{2572}' | '\u{2573}') {
                b.move_to(point(px(x), px(y)));
                b.line_to(point(px(x + w), px(y + h)));
            }
        });

        return;
    }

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
            let off = i as f32 * step;

            let (rx, ry, rw, rh) = if horizontal {
                (x + off, cy - thick * 0.5, step * 0.6, thick)
            } else {
                (cx - thick * 0.5, y + off, thick, step * 0.6)
            };

            fill_rect(rx, ry, rw, rh, color, window);
        }

        return;
    }

    let (up, right, down, left) = box_arms(ch);

    let pad = if [up, down, left, right].contains(&Arm::Heavy) {
        heavy * 0.5
    } else {
        light * 0.5
    };

    let metrics = [light, heavy, gap];

    paint_box_arm(left, true, [x, cx + pad, cy], metrics, color, window);
    paint_box_arm(right, true, [cx - pad, x + w, cy], metrics, color, window);
    paint_box_arm(up, false, [y, cy + pad, cx], metrics, color, window);
    paint_box_arm(down, false, [cy - pad, y + h, cx], metrics, color, window);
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

    let d = |b: u8| match b {
        b'L' => Arm::Light,
        b'H' => Arm::Heavy,
        b'D' => Arm::Double,
        _ => Arm::None,
    };

    let o = idx * 4;

    (
        d(BOX_ARMS_TABLE[o]),
        d(BOX_ARMS_TABLE[o + 1]),
        d(BOX_ARMS_TABLE[o + 2]),
        d(BOX_ARMS_TABLE[o + 3]),
    )
}
