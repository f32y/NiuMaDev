//! Shared cache, async asset batch dispatch, and content-fingerprinting helpers for `nmd_chat_ui`.

pub(crate) use nmd_base::format::{FNV_OFFSET_BASIS, fnv_hash, fnv_mix};
pub(crate) use nmd_ui::{BoundedGpuCache, BoundedLru, GpuCacheEntry, TwoGenCache};

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::thread::LocalKey;
use std::time::Duration;

use gpui::{
    App, AsyncApp, BackgroundExecutor, Hsla, RenderImage, Rgba, SvgFontCacheTrim, SvgRenderer,
    Task, WeakEntity,
};
use image::{Frame, RgbaImage};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::highlight::{HighlightRequest, dispatch_highlight_requests};
use crate::image_cache::{ImageByteLoader, ImageDecodeRequest, dispatch_image_requests};
use crate::markdown::MarkdownPendingRequests;
use crate::math::{MathRenderRequest, dispatch_math_requests};
use crate::mermaid::{MermaidRenderRequest, dispatch_mermaid_requests};

/// Idle window after the last SVG text font lookup before GPUI unmaps retained font files.
pub const SVG_FONT_CACHE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

const SVG_FONT_TRIM_RETRY_FLOOR: Duration = Duration::from_millis(50);

thread_local! {
    static SVG_FONT_TRIM_TASK: RefCell<Option<Task<()>>> = const { RefCell::new(None) };
}

async fn run_idle_svg_font_trim_loop(svg_renderer: SvgRenderer, timer_bg: BackgroundExecutor) {
    let mut wait = SVG_FONT_CACHE_IDLE_TIMEOUT;

    loop {
        timer_bg.timer(wait).await;

        match svg_renderer.trim_font_cache_if_idle(SVG_FONT_CACHE_IDLE_TIMEOUT) {
            SvgFontCacheTrim::Empty | SvgFontCacheTrim::Trimmed => break,
            SvgFontCacheTrim::Active(remaining) => {
                wait = remaining.max(SVG_FONT_TRIM_RETRY_FLOOR);
            }
        }
    }
}

/// Schedules a debounced background trim of GPUI's memory-mapped SVG font files once no SVG text
/// lookup has occurred for [`SVG_FONT_CACHE_IDLE_TIMEOUT`].
pub(crate) fn schedule_svg_font_cache_trim(cx: &App) {
    let svg_renderer = cx.svg_renderer();
    let bg = cx.background_executor().clone();
    let timer_bg = bg.clone();

    let task = bg.spawn(run_idle_svg_font_trim_loop(svg_renderer, timer_bg));

    SVG_FONT_TRIM_TASK.with(|slot| {
        *slot.borrow_mut() = Some(task);
    });
}

/// Releases retained SVG font mappings off the UI thread and arms an idle follow-up trim in case
/// an in-flight background SVG parse maps a font before cancelling.
pub(crate) fn trim_svg_font_cache_background(cx: &App) {
    let svg_renderer = cx.svg_renderer();
    let bg = cx.background_executor().clone();
    let timer_bg = bg.clone();

    let task = bg.spawn(async move {
        let _ = svg_renderer.trim_font_cache();
        run_idle_svg_font_trim_loop(svg_renderer, timer_bg).await;
    });

    SVG_FONT_TRIM_TASK.with(|slot| {
        *slot.borrow_mut() = Some(task);
    });
}

/// Precomputed dual 64-bit content fingerprint (SipHash + FNV-1a) stored on immutable blocks so
/// per-frame cache lookups in `render()` avoid re-hashing up to 128 KiB of code or Mermaid text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ContentDigest {
    pub sip_hash: u64,
    pub fnv_hash: u64,
}

impl ContentDigest {
    pub const ZERO: Self = Self {
        sip_hash: 0,
        fnv_hash: 0,
    };

    pub fn of_str(text: &str) -> Self {
        let mut sip = DefaultHasher::new();
        text.hash(&mut sip);
        Self {
            sip_hash: sip.finish(),
            fnv_hash: fnv_hash(text.as_bytes()),
        }
    }
}

/// Result of peeking a thread-local async asset cache during GPUI `render()`.
pub(crate) enum AssetPeek<V> {
    Hit(V),
    InFlight,
    Miss,
}

/// Shared diagnostic snapshot for bounded GPU texture caches (`image_cache`, `mermaid`, `math`).
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuCacheStats {
    pub entries: usize,
    pub total_gpu_bytes: usize,
    pub in_flight: usize,
    pub pending_gpu_drops: usize,
}

/// Shared thread-local cache + in-flight tracking + generation guard for bounded GPU textures.
///
/// The optional `Guard` type stores per-key cancellation handles (e.g. Mermaid `OperationControl`)
/// dropped automatically when entries are cleared or rolled back; defaults to `()`.
pub(crate) struct GpuAssetCacheState<K, V, Guard = ()> {
    pub(crate) cache: BoundedGpuCache<K, V>,
    pub(crate) in_flight: FxHashMap<K, Guard>,
    pub(crate) generation: u64,
}

impl<K, V, Guard> GpuAssetCacheState<K, V, Guard>
where
    K: Eq + Hash + Copy,
    V: Clone + GpuCacheEntry,
{
    pub(crate) fn new(max_entries: usize, max_gpu_bytes: usize) -> Self {
        Self {
            cache: BoundedGpuCache::new(max_entries, max_gpu_bytes),
            in_flight: FxHashMap::default(),
            generation: 0,
        }
    }

    fn resolve_peek(&self, key: &K, hit: Option<V>) -> AssetPeek<V> {
        if let Some(entry) = hit {
            AssetPeek::Hit(entry)
        } else if self.in_flight.contains_key(key) {
            AssetPeek::InFlight
        } else {
            AssetPeek::Miss
        }
    }

    pub(crate) fn peek_status(&self, key: &K) -> AssetPeek<V> {
        self.resolve_peek(key, self.cache.peek(key))
    }

    pub(crate) fn peek_status_lru(&mut self, key: &K) -> AssetPeek<V> {
        let hit = self.cache.get_lru(key);
        self.resolve_peek(key, hit)
    }

    pub(crate) fn claim_requests<R, C>(
        &mut self,
        requests: Vec<R>,
        max_in_flight: usize,
        key_of: impl Fn(&R) -> K,
        mut make_ctx: impl FnMut() -> (Guard, C),
    ) -> (u64, Vec<(R, C)>) {
        let mut to_run = Vec::new();

        for req in requests {
            let key = key_of(&req);

            if self.cache.contains_key(&key) || self.in_flight.contains_key(&key) {
                continue;
            }
            if self.in_flight.len() >= max_in_flight {
                break;
            }

            let (guard, ctx) = make_ctx();
            self.in_flight.insert(key, guard);
            to_run.push((req, ctx));
        }

        (self.generation, to_run)
    }

    pub(crate) fn commit_batch<F: FnOnce(u64, &[K])>(
        &mut self,
        generation: u64,
        finished: Vec<(K, V)>,
        guard: &mut InFlightBatchGuard<K, F>,
    ) -> (bool, Vec<Arc<RenderImage>>) {
        let mut inserted = false;

        for (key, entry) in finished {
            guard.mark_completed(&key);
            let still_tracked =
                self.generation == generation && self.in_flight.remove(&key).is_some();

            if still_tracked {
                self.cache.insert(key, entry);
                inserted = true;
            } else if let Some(image) = entry.into_render_image() {
                self.cache.queue_gpu_drop(image);
            }
        }

        (inserted, self.cache.take_pending_gpu_drops())
    }

    pub(crate) fn rollback_in_flight(&mut self, generation: u64, keys: &[K]) {
        if self.generation != generation {
            return;
        }
        for key in keys {
            self.in_flight.remove(key);
        }
    }

    pub(crate) fn clear(&mut self) -> Vec<Arc<RenderImage>> {
        self.in_flight.clear();
        self.cache.clear();
        self.generation = self.generation.wrapping_add(1);
        self.cache.take_pending_gpu_drops()
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> GpuCacheStats {
        GpuCacheStats {
            entries: self.cache.len(),
            total_gpu_bytes: self.cache.total_gpu_bytes(),
            in_flight: self.in_flight.len(),
            pending_gpu_drops: self.cache.pending_gpu_drops_len(),
        }
    }
}

/// Shared thread-local LRU cache + in-flight tracking + generation guard for CPU-side assets.
pub(crate) struct LruAssetCacheState<K, V> {
    pub(crate) lru: BoundedLru<K, V>,
    pub(crate) in_flight: FxHashSet<K>,
    pub(crate) generation: u64,
    max_bytes: usize,
}

impl<K, V> LruAssetCacheState<K, V>
where
    K: Eq + Hash + Copy,
    V: Clone,
{
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            lru: BoundedLru::with_byte_limit(max_entries, max_bytes),
            in_flight: FxHashSet::default(),
            generation: 0,
            max_bytes,
        }
    }

    pub(crate) fn peek_status(&mut self, key: &K) -> AssetPeek<V> {
        if let Some(value) = self.lru.get_lru(key) {
            AssetPeek::Hit(value.clone())
        } else if self.in_flight.contains(key) {
            AssetPeek::InFlight
        } else {
            AssetPeek::Miss
        }
    }

    pub(crate) fn mark_in_flight(&mut self, key: K) -> bool {
        !self.lru.contains_key(&key) && self.in_flight.insert(key)
    }

    pub(crate) fn claim_requests<R>(
        &mut self,
        requests: Vec<R>,
        key_of: impl Fn(&R) -> K,
    ) -> (u64, Vec<R>, Vec<K>) {
        let mut queued = Vec::new();
        let mut keys = Vec::new();

        for req in requests {
            let key = key_of(&req);
            if self.mark_in_flight(key) {
                keys.push(key);
                queued.push(req);
            }
        }

        (self.generation, queued, keys)
    }

    pub(crate) fn insert(&mut self, key: K, value: V, entry_bytes: usize) {
        self.in_flight.remove(&key);
        if entry_bytes <= self.max_bytes {
            let _ = self.lru.insert(key, value, entry_bytes);
        }
    }

    pub(crate) fn commit_batch(
        &mut self,
        generation: u64,
        entries: impl IntoIterator<Item = (K, V, usize)>,
    ) {
        if self.generation != generation {
            return;
        }
        for (key, value, bytes) in entries {
            self.insert(key, value, bytes);
        }
    }

    pub(crate) fn rollback_in_flight(&mut self, generation: u64, keys: &[K]) {
        if self.generation != generation {
            return;
        }
        for key in keys {
            self.in_flight.remove(key);
        }
    }

    pub(crate) fn clear(&mut self) {
        let _ = self.lru.clear();
        self.in_flight.clear();
        self.generation = self.generation.wrapping_add(1);
    }
}

/// Releases retired `Arc<RenderImage>` handles through GPUI so sprite atlas memory stays bounded.
pub(crate) fn drop_retired_gpu_images(retired: Vec<Arc<RenderImage>>, cx: &mut App) {
    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

/// Flushes pending GPU texture drops from a thread-local [`GpuAssetCacheState`].
pub(crate) fn flush_gpu_drops<K, V, G>(
    cache: &'static LocalKey<RefCell<GpuAssetCacheState<K, V, G>>>,
    cx: &mut App,
) where
    K: Eq + Hash + Copy,
    V: Clone + GpuCacheEntry,
{
    let retired = cache.with(|c| c.borrow_mut().cache.take_pending_gpu_drops());
    drop_retired_gpu_images(retired, cx);
}

/// Clears a thread-local [`GpuAssetCacheState`] and drops all retired GPU textures.
pub(crate) fn clear_gpu_cache<K, V, G>(
    cache: &'static LocalKey<RefCell<GpuAssetCacheState<K, V, G>>>,
    cx: &mut App,
) where
    K: Eq + Hash + Copy,
    V: Clone + GpuCacheEntry,
{
    let retired = cache.with(|c| c.borrow_mut().clear());
    drop_retired_gpu_images(retired, cx);
}

/// Appends a request to `pending` if it is under the optional queue cap and not already queued.
pub(crate) fn push_unique_pending<R, K: Eq>(
    pending: &mut Vec<R>,
    max_queued: Option<usize>,
    key: K,
    key_of: impl Fn(&R) -> K,
    make: impl FnOnce() -> R,
) {
    if max_queued.is_none_or(|cap| pending.len() < cap)
        && !pending.iter().any(|req| key_of(req) == key)
    {
        pending.push(make());
    }
}

/// Drop guard that rolls back in-flight keys when an async foreground batch task is cancelled
/// before completion (for example when a window closes or task drops).
pub(crate) struct InFlightBatchGuard<K: Eq, F: FnOnce(u64, &[K])> {
    generation: u64,
    keys: Vec<K>,
    on_rollback: Option<F>,
}

impl<K: Eq, F: FnOnce(u64, &[K])> InFlightBatchGuard<K, F> {
    pub(crate) fn new(generation: u64, keys: Vec<K>, on_rollback: F) -> Self {
        Self {
            generation,
            keys,
            on_rollback: Some(on_rollback),
        }
    }

    pub(crate) fn mark_completed(&mut self, key: &K) {
        if let Some(pos) = self.keys.iter().position(|existing| existing == key) {
            self.keys.swap_remove(pos);
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.keys.clear();
    }
}

impl<K: Eq, F: FnOnce(u64, &[K])> Drop for InFlightBatchGuard<K, F> {
    fn drop(&mut self) {
        if !self.keys.is_empty()
            && let Some(on_rollback) = self.on_rollback.take()
        {
            on_rollback(self.generation, &self.keys);
        }
    }
}

/// Runs `requests` in bounded parallel batches on GPUI's background executor and passes each
/// completed batch back to `on_batch` on the foreground executor.
pub(crate) fn spawn_bounded_batches<Req, Res, F, C>(
    requests: Vec<Req>,
    max_concurrent: usize,
    cx: &mut App,
    run_one: F,
    mut on_batch: C,
) where
    Req: Send + 'static,
    Res: Send + 'static,
    F: Fn(Req) -> Res + Send + Sync + 'static,
    C: FnMut(Vec<Res>, &mut AsyncApp) + 'static,
{
    let bg_executor = cx.background_executor().clone();
    let run_one = Arc::new(run_one);

    cx.spawn(async move |cx| {
        let mut remaining = requests.into_iter();

        loop {
            let mut batch_tasks = Vec::with_capacity(max_concurrent);

            for req in remaining.by_ref().take(max_concurrent) {
                let run_one = Arc::clone(&run_one);
                batch_tasks.push(bg_executor.spawn(async move { run_one(req) }));
            }

            if batch_tasks.is_empty() {
                break;
            }

            let mut finished = Vec::with_capacity(batch_tasks.len());

            for task in batch_tasks {
                finished.push(task.await);
            }

            on_batch(finished, cx);
        }
    })
    .detach();
}

/// Claims deduplicated GPU asset jobs from a thread-local [`GpuAssetCacheState`], runs them in
/// bounded parallel batches on the background executor, drops retired GPU textures, and notifies
/// `entity` at most once per batch when new entries are committed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_gpu_asset_batch<K, V, G, C, R, T, F>(
    cache: &'static LocalKey<RefCell<GpuAssetCacheState<K, V, G>>>,
    requests: Vec<R>,
    max_in_flight: usize,
    max_concurrent: usize,
    entity: WeakEntity<T>,
    cx: &mut App,
    key_of: fn(&R) -> K,
    make_ctx: impl FnMut() -> (G, C),
    render_one: F,
) -> bool
where
    K: Eq + Hash + Copy + Send + 'static,
    V: Clone + GpuCacheEntry + Send + 'static,
    G: 'static,
    C: Send + 'static,
    R: Send + 'static,
    T: 'static,
    F: Fn(R, C) -> (K, V) + Send + Sync + 'static,
{
    flush_gpu_drops(cache, cx);

    if requests.is_empty() {
        return false;
    }

    let (generation, to_run) = cache.with(|c| {
        c.borrow_mut()
            .claim_requests(requests, max_in_flight, key_of, make_ctx)
    });

    if to_run.is_empty() {
        return false;
    }

    let mut guard = InFlightBatchGuard::new(
        generation,
        to_run.iter().map(|(req, _)| key_of(req)).collect(),
        move |batch_gen, keys| {
            cache.with(|c| c.borrow_mut().rollback_in_flight(batch_gen, keys));
        },
    );

    spawn_bounded_batches(
        to_run,
        max_concurrent,
        cx,
        move |(req, ctx)| render_one(req, ctx),
        move |finished, cx| {
            let (inserted_any, retired) = cache.with(|c| {
                c.borrow_mut()
                    .commit_batch(generation, finished, &mut guard)
            });

            if inserted_any || !retired.is_empty() {
                cx.update(|cx| {
                    drop_retired_gpu_images(retired, cx);

                    if inserted_any {
                        let _ = entity.update(cx, |_view, cx| cx.notify());
                    }
                });
            }
        },
    );

    true
}

/// Owned queues of background asset jobs collected during a single GPUI render pass.
#[derive(Default)]
pub(crate) struct PendingAssetQueues {
    pub(crate) highlights: Vec<HighlightRequest>,
    pub(crate) images: Vec<ImageDecodeRequest>,
    pub(crate) mermaid: Vec<MermaidRenderRequest>,
    pub(crate) math: Vec<MathRenderRequest>,
}

impl PendingAssetQueues {
    pub(crate) fn is_empty(&self) -> bool {
        self.highlights.is_empty()
            && self.images.is_empty()
            && self.mermaid.is_empty()
            && self.math.is_empty()
    }

    pub(crate) fn as_markdown_pending(&mut self) -> MarkdownPendingRequests<'_> {
        MarkdownPendingRequests {
            highlights: &mut self.highlights,
            images: &mut self.images,
            mermaid: &mut self.mermaid,
            math: &mut self.math,
        }
    }

    pub(crate) fn dispatch_now<T: 'static>(
        self,
        loader: Option<ImageByteLoader>,
        entity: WeakEntity<T>,
        cx: &mut App,
    ) {
        if !self.highlights.is_empty() {
            dispatch_highlight_requests(self.highlights, entity.clone(), cx);
        }
        if !self.images.is_empty() {
            dispatch_image_requests(self.images, loader, entity.clone(), cx);
        }
        if !self.mermaid.is_empty() {
            dispatch_mermaid_requests(self.mermaid, entity.clone(), cx);
        }
        if !self.math.is_empty() {
            dispatch_math_requests(self.math, entity, cx);
        }
    }
}

/// Returns positive `(width, height)` pixel dimensions for frame 0 of a GPUI `RenderImage`.
pub(crate) fn render_image_pixel_size(render_image: &RenderImage) -> (u32, u32) {
    let size = render_image.size(0);
    let w = u32::try_from(i32::from(size.width)).unwrap_or(1).max(1);
    let h = u32::try_from(i32::from(size.height)).unwrap_or(1).max(1);
    (w, h)
}

/// Wraps a BGRA-ordered `RgbaImage` frame into an `Arc<RenderImage>`.
pub(crate) fn bgra_frame_to_render_image(image: RgbaImage) -> Arc<RenderImage> {
    Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(image), 1)))
}

pub(crate) fn opaque_base(color: Hsla, dark_mode: bool) -> Rgba {
    let (r, g, b) = if dark_mode {
        (0.08, 0.08, 0.10)
    } else {
        (1.0, 1.0, 1.0)
    };

    composite_rgba(Rgba::from(color), Rgba { r, g, b, a: 1.0 })
}

pub(crate) fn composite_rgba(fg: Rgba, bg: Rgba) -> Rgba {
    blend_rgba(bg, fg, fg.a)
}

pub(crate) fn blend_rgba(base: Rgba, overlay: Rgba, ratio: f32) -> Rgba {
    let t = ratio.clamp(0.0, 1.0);
    let inv = 1.0 - t;

    Rgba {
        r: (base.r * inv + overlay.r * t).clamp(0.0, 1.0),
        g: (base.g * inv + overlay.g * t).clamp(0.0, 1.0),
        b: (base.b * inv + overlay.b * t).clamp(0.0, 1.0),
        a: 1.0,
    }
}

pub(crate) fn rgba_bytes(rgba: Rgba) -> [u8; 4] {
    let r = (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    [r, g, b, 255]
}

pub(crate) fn rgba_hex(rgba: Rgba) -> String {
    let [r, g, b, _] = rgba_bytes(rgba);
    format!("#{r:02x}{g:02x}{b:02x}")
}

pub(crate) fn mix_hsla(hash: &mut u64, color: Hsla) {
    for channel in [color.h, color.s, color.l, color.a] {
        fnv_mix(hash, &channel.to_bits().to_le_bytes());
    }
}

pub(crate) fn hash_hsla(color: Hsla, state: &mut DefaultHasher) {
    for channel in [color.h, color.s, color.l, color.a] {
        channel.to_bits().hash(state);
    }
}
