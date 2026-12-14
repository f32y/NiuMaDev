use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use nmd_terminal::{BlockHandle, BlockReader, BlockRef, GraphicData, ImageDelta, PixelFormat};
use nmd_ui::TwoGenCache;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

const FROZEN_IMAGE_CACHE_LIMIT: usize = 64;

/// Shared foreground-only atlas-release queue for one pane/window. When an uploaded
/// `ImageGeneration` drops its last `Rc`, it pushes its `RenderImage` here so the
/// window task calls `Window::drop_image` even if the pane is hidden or gone.
pub type ReleaseQueue = Rc<RefCell<ImageReleases>>;

#[derive(Debug, Default)]
pub struct ImageReleases {
    pending: Vec<Arc<RenderImage>>,
    sender: Option<UnboundedSender<Arc<RenderImage>>>,
}

impl ImageReleases {
    fn push(&mut self, image: Arc<RenderImage>) {
        if let Some(sender) = &self.sender {
            let _ = sender.unbounded_send(image);
        } else {
            self.pending.push(image);
        }
    }

    /// Attaches a window-owned drain task once, flushing any images queued before first paint.
    pub fn attach(&mut self) -> Option<UnboundedReceiver<Arc<RenderImage>>> {
        if self.sender.is_some() {
            return None;
        }

        let (sender, receiver) = unbounded();

        for image in self.pending.drain(..) {
            let _ = sender.unbounded_send(image);
        }

        self.sender = Some(sender);

        Some(receiver)
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

/// Immutable decoded Kitty image generation with RAII GPU-atlas cleanup.
#[derive(Debug)]
pub struct ImageGeneration {
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
    uploaded: Cell<bool>,
    release: ReleaseQueue,
}

impl ImageGeneration {
    fn new(image: Arc<RenderImage>, width: u32, height: u32, release: ReleaseQueue) -> Self {
        Self {
            image,
            width,
            height,
            uploaded: Cell::new(false),
            release,
        }
    }

    pub fn image(&self) -> &Arc<RenderImage> {
        &self.image
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn rgba_bytes(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4)
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Marks that this generation has been passed to `Window::paint_image` so
    /// its final drop triggers `Window::drop_image`.
    pub fn mark_uploaded(&self) {
        self.uploaded.set(true);
    }
}

impl Drop for ImageGeneration {
    fn drop(&mut self) {
        if self.uploaded.get() {
            self.release.borrow_mut().push(Arc::clone(&self.image));
        }
    }
}

/// Converts decoded Kitty RGB/RGBA pixels into a CPU-only BGRA8 `RenderImage`
/// suitable for GPUI `Window::paint_image`.
pub fn decode_graphic_to_render_image(data: &GraphicData) -> Option<Arc<RenderImage>> {
    let width = u32::try_from(data.width).ok()?;
    let height = u32::try_from(data.height).ok()?;

    if width == 0 || height == 0 {
        return None;
    }

    let pixel_count = data.width.checked_mul(data.height)?;

    let mut bgra = Vec::with_capacity(pixel_count.checked_mul(4)?);

    match data.format {
        PixelFormat::Rgba => {
            if data.pixels.len() < pixel_count * 4 {
                return None;
            }

            for &[r, g, b, a] in data.pixels[..pixel_count * 4].as_chunks::<4>().0 {
                bgra.extend_from_slice(&[b, g, r, a]);
            }
        }
        PixelFormat::Rgb => {
            if data.pixels.len() < pixel_count * 3 {
                return None;
            }

            for &[r, g, b] in data.pixels[..pixel_count * 3].as_chunks::<3>().0 {
                bgra.extend_from_slice(&[b, g, r, 255]);
            }
        }
    }

    let rgba_image = RgbaImage::from_raw(width, height, bgra)?;
    let frame = Frame::new(rgba_image);

    Some(Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1))))
}

/// Live per-session Kitty image store with zero-overhead empty fast path.
pub struct GenerationStore {
    generations: FxHashMap<u32, Rc<ImageGeneration>>,
    release: ReleaseQueue,
}

impl GenerationStore {
    pub fn new(release: ReleaseQueue) -> Self {
        Self {
            generations: FxHashMap::default(),
            release,
        }
    }

    pub fn estimated_bytes(&self) -> usize {
        self.generations
            .values()
            .map(|entry| entry.rgba_bytes())
            .sum()
    }

    pub fn has_live_images(&self) -> bool {
        !self.generations.is_empty()
    }

    pub fn apply_delta(&mut self, delta: &ImageDelta) {
        for &(id, ref data) in &delta.added {
            if let Some(image) = decode_graphic_to_render_image(data) {
                let generation = Rc::new(ImageGeneration::new(
                    image,
                    data.width as u32,
                    data.height as u32,
                    Rc::clone(&self.release),
                ));

                self.generations.insert(id, generation);
            }
        }

        for &id in &delta.removed {
            self.generations.remove(&id);
        }
    }

    pub fn get(&self, image_id: u32) -> Option<Rc<ImageGeneration>> {
        if !self.has_live_images() {
            return None;
        }

        self.generations.get(&image_id).cloned()
    }
}

const FROZEN_IMAGE_CACHE_GENERATION_LIMIT: usize = FROZEN_IMAGE_CACHE_LIMIT / 2;

/// Bounded two-generation lazy cache for Kitty images frozen inside command blocks,
/// sharing the same `ReleaseQueue` so evicted frozen textures also drop cleanly.
pub struct FrozenImageCache {
    cache: TwoGenCache<(u64, u32), Rc<ImageGeneration>>,
    release: ReleaseQueue,
}

impl FrozenImageCache {
    pub fn new(release: ReleaseQueue) -> Self {
        Self {
            cache: TwoGenCache::new(FROZEN_IMAGE_CACHE_GENERATION_LIMIT),
            release,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    pub fn estimated_bytes(&self) -> usize {
        self.cache.values().map(|entry| entry.rgba_bytes()).sum()
    }

    fn decode_and_insert(
        &mut self,
        key: (u64, u32),
        image_id: u32,
        block_ref: &BlockRef,
    ) -> Option<Rc<ImageGeneration>> {
        let data = block_ref.image_pixels(image_id)?;
        let image = decode_graphic_to_render_image(&data)?;

        let generation = Rc::new(ImageGeneration::new(
            image,
            data.width as u32,
            data.height as u32,
            Rc::clone(&self.release),
        ));

        self.cache.insert(key, Rc::clone(&generation));

        Some(generation)
    }

    pub fn retain_blocks(&mut self, live_block_ids: &FxHashSet<u64>) {
        self.cache
            .retain(|(block_id, _), _| live_block_ids.contains(block_id));
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    /// Resolves a frozen block image directly via `BlockReader` if not cached.
    pub fn load_via_reader(
        &mut self,
        block_id: u64,
        handle: BlockHandle,
        image_id: u32,
        reader: &BlockReader,
    ) -> Option<Rc<ImageGeneration>> {
        let key = (block_id, image_id);

        if let Some(existing) = self.cache.get_promoted(key) {
            return Some(Rc::clone(existing));
        }

        let block_ref = reader.acquire(handle)?;

        self.decode_and_insert(key, image_id, &block_ref)
    }
}

/// Computes the expanded full-image destination rectangle `[x, y, w, h]` so
/// painting the full texture clipped to `dest` displays normalized `source`
/// `[u0, v0, u1, v1]` without CPU sub-image copying.
pub fn expanded_full_bounds(dest: [f32; 4], source: [f32; 4]) -> Option<[f32; 4]> {
    let [dx, dy, dw, dh] = dest;
    let [u0, v0, u1, v1] = source;
    let su = u1 - u0;
    let sv = v1 - v0;

    if dw <= 0.0 || dh <= 0.0 || su <= f32::EPSILON || sv <= f32::EPSILON {
        return None;
    }

    let full_w = dw / su;
    let full_h = dh / sv;
    let full_x = dx - u0 * full_w;
    let full_y = dy - v0 * full_h;

    Some([full_x, full_y, full_w, full_h])
}

#[cfg(test)]
mod tests {
    use nmd_terminal::GraphicId;

    use super::*;

    #[test]
    fn uploaded_generation_enqueues_atlas_release_on_last_drop() {
        let queue: ReleaseQueue = Rc::new(RefCell::new(ImageReleases::default()));

        let mut store = GenerationStore::new(Rc::clone(&queue));

        let delta = ImageDelta {
            added: vec![(
                7,
                GraphicData {
                    id: GraphicId::new(7),
                    width: 2,
                    height: 2,
                    format: PixelFormat::Rgba,
                    pixels: vec![255; 16],
                },
            )],
            removed: Vec::new(),
        };

        store.apply_delta(&delta);

        assert!(store.has_live_images());

        let generation = store.get(7).expect("image 7 should be stored");

        generation.mark_uploaded();

        drop(generation);

        assert_eq!(queue.borrow().pending_count(), 0);

        store.apply_delta(&ImageDelta {
            added: Vec::new(),
            removed: vec![7],
        });

        assert!(!store.has_live_images());
        assert_eq!(queue.borrow().pending_count(), 1);
    }

    #[test]
    fn expanded_bounds_maps_normalized_crop_cleanly() {
        let full = expanded_full_bounds([10.0, 20.0, 50.0, 25.0], [0.5, 0.0, 1.0, 0.5]).unwrap();

        assert!((full[0] - (-40.0)).abs() < 1e-3);
        assert!((full[1] - 20.0).abs() < 1e-3);
        assert!((full[2] - 100.0).abs() < 1e-3);
        assert!((full[3] - 50.0).abs() < 1e-3);
    }
}
