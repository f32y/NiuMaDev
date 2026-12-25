use std::{ptr, slice};

use libghostty_vt_sys::{
    KittyGraphics as VtKittyGraphics, KittyGraphicsData as VtKittyGraphicsData,
    KittyGraphicsImage as VtKittyGraphicsImage, KittyGraphicsImageData as VtKittyGraphicsImageData,
    KittyGraphicsPlacementData as VtKittyGraphicsPlacementData,
    KittyGraphicsPlacementIterator as VtKittyGraphicsPlacementIterator,
    KittyImageFormat as VtKittyImageFormat, Result as VtResultCode, String as VtString,
    Terminal as VtTerminal, TerminalData as VtTerminalData, TerminalOption as VtTerminalOption,
    ghostty_block_ref_placement_pos, ghostty_kitty_graphics_get, ghostty_kitty_graphics_image,
    ghostty_kitty_graphics_image_get, ghostty_kitty_graphics_placement_get,
    ghostty_kitty_graphics_placement_grid_size, ghostty_kitty_graphics_placement_iterator_free,
    ghostty_kitty_graphics_placement_iterator_new, ghostty_kitty_graphics_placement_next,
    ghostty_kitty_graphics_placement_pixel_size, ghostty_kitty_graphics_placement_source_rect,
    ghostty_kitty_graphics_placement_viewport_pos, ghostty_terminal_get, ghostty_terminal_set,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::ghostty::block::BlockRef;
use crate::ghostty::error::{VtError, VtResult};
use crate::ghostty::types::Rgb;

/// Unique identifier for a Kitty image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GraphicId(pub u64);

impl GraphicId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Raw pixel channel layout of decoded Kitty image data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Rgb,
    Rgba,
}

/// Decoded inline image payload shipped from the VT engine to the renderer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphicData {
    pub id: GraphicId,
    pub width: usize,
    pub height: usize,
    pub format: PixelFormat,
    pub pixels: Vec<u8>,
}

/// Atomic image delta for one captured frame: new/updated images and evicted IDs.
#[derive(Clone, Debug, Default)]
pub struct ImageDelta {
    pub added: Vec<(u32, GraphicData)>,
    pub removed: Vec<u32>,
}

impl ImageDelta {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// Viewport-relative Kitty graphics placement for the live screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotPlacement {
    pub image_id: u32,
    pub placement_id: u32,
    pub is_virtual: bool,
    pub viewport_col: i32,
    pub viewport_row: i32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub cell_x_offset: u32,
    pub cell_y_offset: u32,
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub z: i32,
}

/// Block-relative Kitty graphics placement captured for a frozen command block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockPlacement {
    pub image_id: u32,
    pub placement_id: u32,
    pub screen_col: u32,
    pub screen_row: u32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub z: i32,
}

/// Reusable Kitty placement iterator and generation-based image delta cache.
pub(crate) struct KittyState {
    placement_iter: VtKittyGraphicsPlacementIterator,
    shipped_images: FxHashMap<u32, u64>,
}

impl Drop for KittyState {
    fn drop(&mut self) {
        unsafe { ghostty_kitty_graphics_placement_iterator_free(self.placement_iter) };
    }
}

impl KittyState {
    pub(crate) fn new() -> VtResult<Self> {
        let mut placement_iter = ptr::null_mut();
        VtError::from_code(unsafe {
            ghostty_kitty_graphics_placement_iterator_new(ptr::null(), &mut placement_iter)
        })?;

        Ok(Self {
            placement_iter,
            shipped_images: FxHashMap::default(),
        })
    }

    pub(crate) fn placements(&mut self, terminal: VtTerminal) -> Vec<SnapshotPlacement> {
        let mut out = Vec::new();
        let mut graphics: VtKittyGraphics = ptr::null_mut();

        if unsafe {
            ghostty_terminal_get(
                terminal,
                VtTerminalData::KITTY_GRAPHICS,
                (&mut graphics as *mut VtKittyGraphics).cast(),
            )
        } != VtResultCode::SUCCESS
            || graphics.is_null()
        {
            return out;
        }
        if unsafe {
            ghostty_kitty_graphics_get(
                graphics,
                VtKittyGraphicsData::PLACEMENT_ITERATOR,
                (&mut self.placement_iter as *mut VtKittyGraphicsPlacementIterator).cast(),
            )
        } != VtResultCode::SUCCESS
        {
            return out;
        }

        while unsafe { ghostty_kitty_graphics_placement_next(self.placement_iter) } {
            let iter = self.placement_iter;
            let image_id = placement_scalar::<u32>(iter, VtKittyGraphicsPlacementData::IMAGE_ID);
            let placement_id =
                placement_scalar::<u32>(iter, VtKittyGraphicsPlacementData::PLACEMENT_ID);
            let mut is_virtual = false;

            unsafe {
                ghostty_kitty_graphics_placement_get(
                    iter,
                    VtKittyGraphicsPlacementData::IS_VIRTUAL,
                    (&mut is_virtual as *mut bool).cast(),
                );
            }

            if is_virtual {
                out.push(SnapshotPlacement {
                    image_id,
                    placement_id,
                    is_virtual: true,
                    viewport_col: 0,
                    viewport_row: 0,
                    pixel_width: 0,
                    pixel_height: 0,
                    grid_cols: placement_scalar::<u32>(iter, VtKittyGraphicsPlacementData::COLUMNS),
                    grid_rows: placement_scalar::<u32>(iter, VtKittyGraphicsPlacementData::ROWS),
                    cell_x_offset: 0,
                    cell_y_offset: 0,
                    source_x: 0,
                    source_y: 0,
                    source_width: 0,
                    source_height: 0,
                    z: placement_scalar::<i32>(iter, VtKittyGraphicsPlacementData::Z),
                });

                continue;
            }

            let image = unsafe { ghostty_kitty_graphics_image(graphics, image_id) };

            if image.is_null() {
                continue;
            }

            let (mut vp_col, mut vp_row) = (0i32, 0i32);

            if unsafe {
                ghostty_kitty_graphics_placement_viewport_pos(
                    iter,
                    image,
                    terminal,
                    &mut vp_col,
                    &mut vp_row,
                )
            } != VtResultCode::SUCCESS
            {
                continue;
            }

            let (mut px_w, mut px_h) = (0u32, 0u32);

            unsafe {
                ghostty_kitty_graphics_placement_pixel_size(
                    iter, image, terminal, &mut px_w, &mut px_h,
                );
            }

            let (g_cols, g_rows, [sx, sy, sw, sh]) = placement_geometry(iter, image, terminal);

            out.push(SnapshotPlacement {
                image_id,
                placement_id,
                is_virtual: false,
                viewport_col: vp_col,
                viewport_row: vp_row,
                pixel_width: px_w,
                pixel_height: px_h,
                grid_cols: g_cols,
                grid_rows: g_rows,
                cell_x_offset: placement_scalar::<u32>(
                    iter,
                    VtKittyGraphicsPlacementData::X_OFFSET,
                ),
                cell_y_offset: placement_scalar::<u32>(
                    iter,
                    VtKittyGraphicsPlacementData::Y_OFFSET,
                ),
                source_x: sx,
                source_y: sy,
                source_width: sw,
                source_height: sh,
                z: placement_scalar::<i32>(iter, VtKittyGraphicsPlacementData::Z),
            });
        }

        out
    }

    pub(crate) fn block_placements(
        &mut self,
        terminal: VtTerminal,
        block: &BlockRef,
    ) -> Vec<BlockPlacement> {
        let mut out = Vec::new();

        let Some(graphics) = block.kitty_graphics_raw() else {
            return out;
        };
        if unsafe {
            ghostty_kitty_graphics_get(
                graphics,
                VtKittyGraphicsData::PLACEMENT_ITERATOR,
                (&mut self.placement_iter as *mut VtKittyGraphicsPlacementIterator).cast(),
            )
        } != VtResultCode::SUCCESS
        {
            return out;
        }

        while unsafe { ghostty_kitty_graphics_placement_next(self.placement_iter) } {
            let iter = self.placement_iter;
            let (mut col, mut row) = (0u32, 0u32);

            if unsafe { ghostty_block_ref_placement_pos(block.raw, iter, &mut col, &mut row) }
                != VtResultCode::SUCCESS
            {
                continue;
            }

            let image_id = placement_scalar::<u32>(iter, VtKittyGraphicsPlacementData::IMAGE_ID);
            let image = unsafe { ghostty_kitty_graphics_image(graphics, image_id) };

            if image.is_null() {
                continue;
            }

            let (g_cols, g_rows, [sx, sy, sw, sh]) = placement_geometry(iter, image, terminal);

            out.push(BlockPlacement {
                image_id,
                placement_id: placement_scalar::<u32>(
                    iter,
                    VtKittyGraphicsPlacementData::PLACEMENT_ID,
                ),
                screen_col: col,
                screen_row: row,
                grid_cols: g_cols,
                grid_rows: g_rows,
                source_x: sx,
                source_y: sy,
                source_width: sw,
                source_height: sh,
                z: placement_scalar::<i32>(iter, VtKittyGraphicsPlacementData::Z),
            });
        }

        out
    }

    /// Computes added/updated images (by generation stamp) and evicted IDs.
    pub(crate) fn take_image_deltas(
        &mut self,
        terminal: VtTerminal,
        placements: &[SnapshotPlacement],
    ) -> ImageDelta {
        let mut added = Vec::new();
        let mut seen = FxHashSet::default();
        let mut graphics: VtKittyGraphics = ptr::null_mut();

        let have_graphics = unsafe {
            ghostty_terminal_get(
                terminal,
                VtTerminalData::KITTY_GRAPHICS,
                (&mut graphics as *mut VtKittyGraphics).cast(),
            )
        } == VtResultCode::SUCCESS
            && !graphics.is_null();

        if have_graphics {
            for placement in placements {
                if !seen.insert(placement.image_id) {
                    continue;
                }

                let image = unsafe { ghostty_kitty_graphics_image(graphics, placement.image_id) };

                if image.is_null() {
                    continue;
                }

                let generation =
                    unsafe { image_scalar::<u64>(image, VtKittyGraphicsImageData::GENERATION) };

                if self.shipped_images.get(&placement.image_id) == Some(&generation) {
                    continue;
                }
                let Some(data) = (unsafe { kitty_image_graphic_data(image, placement.image_id) })
                else {
                    continue;
                };

                added.push((placement.image_id, data));
                self.shipped_images.insert(placement.image_id, generation);
            }
        }

        let removed: Vec<u32> = self
            .shipped_images
            .keys()
            .copied()
            .filter(|id| {
                !have_graphics || unsafe { ghostty_kitty_graphics_image(graphics, *id) }.is_null()
            })
            .collect();

        for id in &removed {
            self.shipped_images.remove(id);
        }

        ImageDelta { added, removed }
    }
}

pub(crate) fn set_kitty_storage_limit(terminal: VtTerminal, bytes: u64) {
    unsafe {
        ghostty_terminal_set(
            terminal,
            VtTerminalOption::KITTY_IMAGE_STORAGE_LIMIT,
            (&bytes as *const u64).cast(),
        );
    }
}

pub(crate) unsafe fn kitty_image_graphic_data(
    image: VtKittyGraphicsImage,
    image_id: u32,
) -> Option<GraphicData> {
    let (width, height) = unsafe {
        (
            image_scalar::<u32>(image, VtKittyGraphicsImageData::WIDTH),
            image_scalar::<u32>(image, VtKittyGraphicsImageData::HEIGHT),
        )
    };

    let mut format: VtKittyImageFormat::Type = VtKittyImageFormat::RGBA;

    unsafe {
        ghostty_kitty_graphics_image_get(
            image,
            VtKittyGraphicsImageData::FORMAT,
            (&mut format as *mut VtKittyImageFormat::Type).cast(),
        );
    }

    let mut pixels_str = VtString {
        ptr: ptr::null(),
        len: 0,
    };

    let pixels_rc = unsafe {
        ghostty_kitty_graphics_image_get(
            image,
            VtKittyGraphicsImageData::PIXELS,
            (&mut pixels_str as *mut VtString).cast(),
        )
    };

    if pixels_rc != VtResultCode::SUCCESS || pixels_str.ptr.is_null() || pixels_str.len == 0 {
        return None;
    }

    let raw = unsafe { slice::from_raw_parts(pixels_str.ptr, pixels_str.len) };

    let (pixels, pixel_format) = match format {
        VtKittyImageFormat::RGB => (raw.to_vec(), PixelFormat::Rgb),
        VtKittyImageFormat::RGBA => (raw.to_vec(), PixelFormat::Rgba),
        VtKittyImageFormat::GRAY => {
            let mut px = Vec::with_capacity(raw.len() * 4);
            for &v in raw {
                px.extend_from_slice(&[v, v, v, 255]);
            }
            (px, PixelFormat::Rgba)
        }
        VtKittyImageFormat::GRAY_ALPHA => {
            let mut px = Vec::with_capacity(raw.len() * 2);
            for &[gray, alpha] in raw.as_chunks::<2>().0 {
                px.extend_from_slice(&[gray, gray, gray, alpha]);
            }
            (px, PixelFormat::Rgba)
        }
        _ => return None,
    };

    Some(GraphicData {
        id: GraphicId::new(u64::from(image_id)),
        width: width as usize,
        height: height as usize,
        format: pixel_format,
        pixels,
    })
}

fn placement_scalar<T: Default>(
    iter: VtKittyGraphicsPlacementIterator,
    data: VtKittyGraphicsPlacementData::Type,
) -> T {
    let mut value = T::default();
    unsafe {
        ghostty_kitty_graphics_placement_get(iter, data, (&mut value as *mut T).cast());
    }
    value
}

fn placement_geometry(
    iter: VtKittyGraphicsPlacementIterator,
    image: VtKittyGraphicsImage,
    terminal: VtTerminal,
) -> (u32, u32, [u32; 4]) {
    let (mut g_cols, mut g_rows) = (0u32, 0u32);
    let (mut sx, mut sy, mut sw, mut sh) = (0u32, 0u32, 0u32, 0u32);

    unsafe {
        ghostty_kitty_graphics_placement_grid_size(iter, image, terminal, &mut g_cols, &mut g_rows);
        ghostty_kitty_graphics_placement_source_rect(
            iter, image, &mut sx, &mut sy, &mut sw, &mut sh,
        );
    }

    (g_cols, g_rows, [sx, sy, sw, sh])
}

unsafe fn image_scalar<T: Default>(
    image: VtKittyGraphicsImage,
    data: VtKittyGraphicsImageData::Type,
) -> T {
    let mut value = T::default();
    unsafe {
        ghostty_kitty_graphics_image_get(image, data, (&mut value as *mut T).cast());
    }
    value
}

// Kitty graphics Unicode placeholder decoding (U+10EEEE).

pub const PLACEHOLDER: char = '\u{10EEEE}';

/// Sorted inclusive Unicode ranges for Kitty placeholder row/column diacritics (297 entries).
#[rustfmt::skip]
const DIACRITIC_RANGES: &[(char, char)] = &[
    ('\u{0305}', '\u{0305}'), ('\u{030D}', '\u{030E}'), ('\u{0310}', '\u{0310}'), ('\u{0312}', '\u{0312}'),
    ('\u{033D}', '\u{033F}'), ('\u{0346}', '\u{0346}'), ('\u{034A}', '\u{034C}'), ('\u{0350}', '\u{0352}'),
    ('\u{0357}', '\u{0357}'), ('\u{035B}', '\u{035B}'), ('\u{0363}', '\u{036F}'), ('\u{0483}', '\u{0487}'),
    ('\u{0592}', '\u{0595}'), ('\u{0597}', '\u{0599}'), ('\u{059C}', '\u{05A1}'), ('\u{05A8}', '\u{05A9}'),
    ('\u{05AB}', '\u{05AC}'), ('\u{05AF}', '\u{05AF}'), ('\u{05C4}', '\u{05C4}'), ('\u{0610}', '\u{0617}'),
    ('\u{0657}', '\u{065B}'), ('\u{065D}', '\u{065E}'), ('\u{06D6}', '\u{06DC}'), ('\u{06DF}', '\u{06E2}'),
    ('\u{06E4}', '\u{06E4}'), ('\u{06E7}', '\u{06E8}'), ('\u{06EB}', '\u{06EC}'), ('\u{0730}', '\u{0730}'),
    ('\u{0732}', '\u{0733}'), ('\u{0735}', '\u{0736}'), ('\u{073A}', '\u{073A}'), ('\u{073D}', '\u{073D}'),
    ('\u{073F}', '\u{0741}'), ('\u{0743}', '\u{0743}'), ('\u{0745}', '\u{0745}'), ('\u{0747}', '\u{0747}'),
    ('\u{0749}', '\u{074A}'), ('\u{07EB}', '\u{07F1}'), ('\u{07F3}', '\u{07F3}'), ('\u{0816}', '\u{0819}'),
    ('\u{081B}', '\u{0823}'), ('\u{0825}', '\u{0827}'), ('\u{0829}', '\u{082D}'), ('\u{0951}', '\u{0951}'),
    ('\u{0953}', '\u{0954}'), ('\u{0F82}', '\u{0F83}'), ('\u{0F86}', '\u{0F87}'), ('\u{135D}', '\u{135F}'),
    ('\u{17DD}', '\u{17DD}'), ('\u{193A}', '\u{193A}'), ('\u{1A17}', '\u{1A17}'), ('\u{1A75}', '\u{1A7C}'),
    ('\u{1B6B}', '\u{1B6B}'), ('\u{1B6D}', '\u{1B73}'), ('\u{1CD0}', '\u{1CD2}'), ('\u{1CDA}', '\u{1CDB}'),
    ('\u{1CE0}', '\u{1CE0}'), ('\u{1DC0}', '\u{1DC1}'), ('\u{1DC3}', '\u{1DC9}'), ('\u{1DCB}', '\u{1DCC}'),
    ('\u{1DD1}', '\u{1DE6}'), ('\u{1DFE}', '\u{1DFE}'), ('\u{20D0}', '\u{20D1}'), ('\u{20D4}', '\u{20D7}'),
    ('\u{20DB}', '\u{20DC}'), ('\u{20E1}', '\u{20E1}'), ('\u{20E7}', '\u{20E7}'), ('\u{20E9}', '\u{20E9}'),
    ('\u{20F0}', '\u{20F0}'), ('\u{2CEF}', '\u{2CF1}'), ('\u{2DE0}', '\u{2DFF}'), ('\u{A66F}', '\u{A66F}'),
    ('\u{A67C}', '\u{A67D}'), ('\u{A6F0}', '\u{A6F1}'), ('\u{A8E0}', '\u{A8F1}'), ('\u{AAB0}', '\u{AAB0}'),
    ('\u{AAB2}', '\u{AAB3}'), ('\u{AAB7}', '\u{AAB8}'), ('\u{AABE}', '\u{AABF}'), ('\u{AAC1}', '\u{AAC1}'),
    ('\u{FE20}', '\u{FE26}'), ('\u{10A0F}', '\u{10A0F}'), ('\u{10A38}', '\u{10A38}'), ('\u{1D185}', '\u{1D189}'),
    ('\u{1D1AA}', '\u{1D1AD}'), ('\u{1D242}', '\u{1D244}'),
];

fn diacritic_to_index(ch: char) -> Option<u32> {
    let mut offset = 0u32;

    for &(start, end) in DIACRITIC_RANGES {
        if ch < start {
            return None;
        }
        if ch <= end {
            return Some(offset + (ch as u32 - start as u32));
        }

        offset += (end as u32 - start as u32) + 1;
    }

    None
}

fn rgb_to_id(color: Option<Rgb>) -> u32 {
    color.map_or(0, |rgb| {
        (u32::from(rgb.r) << 16) | (u32::from(rgb.g) << 8) | u32::from(rgb.b)
    })
}

/// Per-cell decode of a `U+10EEEE` Kitty virtual placeholder prior to run merging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IncompletePlacement {
    pub image_id_low: u32,
    pub image_id_high: Option<u8>,
    pub placement_id: u32,
    pub row: Option<u32>,
    pub col: Option<u32>,
    pub width: u32,
}

impl IncompletePlacement {
    pub fn from_cell(fg: Option<Rgb>, underline: Option<Rgb>, text: &str) -> Option<Self> {
        let mut chars = text.chars();

        if chars.next()? != PLACEHOLDER {
            return None;
        }

        let combining: Vec<char> = chars.collect();
        let row = combining.first().copied().and_then(diacritic_to_index);
        let col = combining.get(1).copied().and_then(diacritic_to_index);

        let image_id_high = combining
            .get(2)
            .copied()
            .and_then(diacritic_to_index)
            .and_then(|idx| u8::try_from(idx).ok());

        Some(Self {
            image_id_low: rgb_to_id(fg),
            image_id_high,
            placement_id: rgb_to_id(underline),
            row,
            col,
            width: 1,
        })
    }

    pub fn can_append(&self, other: &Self) -> bool {
        self.image_id_low == other.image_id_low
            && self.placement_id == other.placement_id
            && (other.row.is_none() || other.row == self.row)
            && match other.col {
                None => true,
                Some(col) => self.col.is_some_and(|sc| col == sc + self.width),
            }
            && (other.image_id_high.is_none() || other.image_id_high == self.image_id_high)
    }

    pub fn append(&mut self) {
        self.width += 1;
    }

    pub fn complete(&self) -> PlaceholderRun {
        PlaceholderRun {
            image_id: (u32::from(self.image_id_high.unwrap_or(0)) << 24)
                | (self.image_id_low & 0x00FF_FFFF),
            placement_id: self.placement_id,
            row: self.row.unwrap_or(0),
            col: self.col.unwrap_or(0),
            width: self.width,
        }
    }
}

/// Merged consecutive cells of one virtual placement row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaceholderRun {
    pub image_id: u32,
    pub placement_id: u32,
    pub row: u32,
    pub col: u32,
    pub width: u32,
}

/// Rendered screen rectangle and normalized image UV coordinates for one run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RunGeometry {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub source_rect: [f32; 4],
}

#[allow(clippy::too_many_arguments)]
pub fn compute_run_geometry(
    run: &PlaceholderRun,
    placement_cols: u32,
    placement_rows: u32,
    image_width_px: u32,
    image_height_px: u32,
    cell_width: f32,
    cell_height: f32,
    origin_x: f32,
    origin_y: f32,
    screen_line: usize,
    start_screen_col: usize,
) -> Option<RunGeometry> {
    let img_w = image_width_px as f32;
    let img_h = image_height_px as f32;

    if img_w <= 0.0 || img_h <= 0.0 {
        return None;
    }

    let p_cols_px = placement_cols.max(1) as f32 * cell_width;
    let p_rows_px = placement_rows.max(1) as f32 * cell_height;

    let scale = (p_cols_px / img_w).min(p_rows_px / img_h);
    let fit_w = img_w * scale;
    let fit_h = img_h * scale;
    let pad_x = (p_cols_px - fit_w) * 0.5;
    let pad_y = (p_rows_px - fit_h) * 0.5;

    let run_box_x = run.col as f32 * cell_width;
    let run_box_y = run.row as f32 * cell_height;
    let run_box_w = run.width as f32 * cell_width;
    let run_box_h = cell_height;

    let vis_x0 = run_box_x.max(pad_x);
    let vis_y0 = run_box_y.max(pad_y);
    let vis_x1 = (run_box_x + run_box_w).min(pad_x + fit_w);
    let vis_y1 = (run_box_y + run_box_h).min(pad_y + fit_h);

    if vis_x1 <= vis_x0 || vis_y1 <= vis_y0 {
        return None;
    }

    let src_u0 = (vis_x0 - pad_x) / fit_w;
    let src_v0 = (vis_y0 - pad_y) / fit_h;
    let src_u1 = (vis_x1 - pad_x) / fit_w;
    let src_v1 = (vis_y1 - pad_y) / fit_h;

    Some(RunGeometry {
        x: origin_x + start_screen_col as f32 * cell_width + (vis_x0 - run_box_x),
        y: origin_y + screen_line as f32 * cell_height + (vis_y0 - run_box_y),
        width: vis_x1 - vis_x0,
        height: vis_y1 - vis_y0,
        source_rect: [src_u0, src_v0, src_u1, src_v1],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diacritic_ranges_map_all_297_entries_monotonically() {
        let mut count = 0u32;
        let mut prev_end: Option<char> = None;

        for &(start, end) in DIACRITIC_RANGES {
            assert!(start <= end);

            if let Some(prev) = prev_end {
                assert!(prev < start);
            }

            for cp in (start as u32)..=(end as u32) {
                let ch = char::from_u32(cp).expect("valid scalar");
                assert_eq!(diacritic_to_index(ch), Some(count));
                count += 1;
            }

            prev_end = Some(end);
        }

        assert_eq!(count, 297);
        assert_eq!(diacritic_to_index('\u{0305}'), Some(0));
        assert_eq!(diacritic_to_index('\u{030D}'), Some(1));
        assert_eq!(diacritic_to_index('\u{1D244}'), Some(296));
        assert_eq!(diacritic_to_index('\u{0306}'), None);
        assert_eq!(diacritic_to_index('a'), None);
    }
}
