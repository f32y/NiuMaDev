use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use nmd_terminal::{GraphicData, PixelFormat};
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

/// Pre-decoded Kitty image payload ready for O(1) insertion on the UI thread.
#[derive(Clone, Debug)]
pub struct DecodedGraphic {
    pub id: u32,
    pub image: Arc<RenderImage>,
    pub width: u32,
    pub height: u32,
}

impl DecodedGraphic {
    pub fn from_graphic_data(id: u32, data: &GraphicData) -> Option<Self> {
        Some(Self {
            id,
            image: decode_graphic_to_render_image(data)?,
            width: data.width as u32,
            height: data.height as u32,
        })
    }
}

/// Decodes all added Kitty images in a batch off the UI thread.
pub fn decode_delta_added(added: &[(u32, GraphicData)]) -> Vec<DecodedGraphic> {
    added
        .iter()
        .filter_map(|(id, data)| DecodedGraphic::from_graphic_data(*id, data))
        .collect()
}

/// Live per-session Kitty image store with zero-overhead empty fast path.
pub struct GenerationStore {
    generations: FxHashMap<u32, Rc<ImageGeneration>>,
    total_bytes: usize,
    release: ReleaseQueue,
}

impl GenerationStore {
    pub fn new(release: ReleaseQueue) -> Self {
        Self {
            generations: FxHashMap::default(),
            total_bytes: 0,
            release,
        }
    }

    pub fn estimated_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn has_live_images(&self) -> bool {
        !self.generations.is_empty()
    }

    pub fn insert_decoded(&mut self, decoded: DecodedGraphic) {
        let generation = Rc::new(ImageGeneration::new(
            decoded.image,
            decoded.width,
            decoded.height,
            Rc::clone(&self.release),
        ));
        let next_bytes = generation.rgba_bytes();

        if let Some(prev) = self.generations.insert(decoded.id, generation) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.rgba_bytes());
        }

        self.total_bytes = self.total_bytes.saturating_add(next_bytes);
    }

    pub fn remove_ids(&mut self, removed: &[u32]) {
        for &id in removed {
            if let Some(prev) = self.generations.remove(&id) {
                self.total_bytes = self.total_bytes.saturating_sub(prev.rgba_bytes());
            }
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
            cache: TwoGenCache::with_byte_estimator(FROZEN_IMAGE_CACHE_GENERATION_LIMIT, |entry| {
                entry.rgba_bytes()
            }),
            release,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    pub fn estimated_bytes(&self) -> usize {
        self.cache.estimated_bytes()
    }

    /// Non-blocking cache lookup for frozen block paint; returns `None` on cache miss so the
    /// caller can schedule an off-thread decode instead of blocking the paint pass.
    pub fn get(&mut self, block_id: u64, image_id: u32) -> Option<Rc<ImageGeneration>> {
        self.cache.get_promoted((block_id, image_id)).cloned()
    }

    /// Inserts an already-decoded frozen block image from a background fetch task.
    pub fn insert_decoded(&mut self, block_id: u64, decoded: DecodedGraphic) {
        let generation = Rc::new(ImageGeneration::new(
            decoded.image,
            decoded.width,
            decoded.height,
            Rc::clone(&self.release),
        ));
        self.cache.insert((block_id, decoded.id), generation);
    }

    pub fn retain_blocks(&mut self, live_block_ids: &FxHashSet<u64>) {
        self.cache
            .retain(|(block_id, _), _| live_block_ids.contains(block_id));
    }

    pub fn clear(&mut self) {
        self.cache.clear();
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

        let added = vec![(
            7,
            GraphicData {
                id: GraphicId::new(7),
                width: 2,
                height: 2,
                format: PixelFormat::Rgba,
                pixels: vec![255; 16],
            },
        )];

        for decoded in decode_delta_added(&added) {
            store.insert_decoded(decoded);
        }

        assert!(store.has_live_images());
        let generation = store.get(7).expect("image 7 should be stored");
        generation.mark_uploaded();
        drop(generation);
        assert_eq!(queue.borrow().pending_count(), 0);
        store.remove_ids(&[7]);
        assert!(!store.has_live_images());
        assert_eq!(queue.borrow().pending_count(), 1);
    }

    #[test]
    fn frozen_image_cache_is_non_blocking_on_miss_and_returns_inserted_decoded_image() {
        let queue: ReleaseQueue = Rc::new(RefCell::new(ImageReleases::default()));
        let mut cache = FrozenImageCache::new(Rc::clone(&queue));
        assert!(cache.get(42, 7).is_none());

        let decoded = decode_delta_added(&[(
            7,
            GraphicData {
                id: GraphicId::new(7),
                width: 2,
                height: 2,
                format: PixelFormat::Rgba,
                pixels: vec![128; 16],
            },
        )])
        .into_iter()
        .next()
        .expect("valid RGBA image should decode");
        cache.insert_decoded(42, decoded);

        let generation = cache.get(42, 7).expect("inserted image should hit cache");
        assert_eq!(generation.width(), 2);
        assert_eq!(generation.height(), 2);
        generation.mark_uploaded();
        drop(generation);
        cache.clear();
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
