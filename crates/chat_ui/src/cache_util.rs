//! Shared cache, async asset batch dispatch, and content-fingerprinting helpers for `nmd_chat_ui`.

pub(crate) use nmd_base::format::{FNV_OFFSET_BASIS, fnv_hash, fnv_mix};
pub(crate) use nmd_ui::{BoundedGpuCache, BoundedLru, GpuCacheEntry, TwoGenCache};

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::mem;
use std::ops::Range;
use std::sync::Arc;
use std::thread::LocalKey;
use std::time::{Duration, Instant};

use gpui::{
    App, AsyncApp, BackgroundExecutor, EntityId, Hsla, RenderImage, Rgba, SvgFontCacheTrim,
    SvgRenderer, Task, WeakEntity,
};
use image::{Frame, RgbaImage};
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::diff_stats::{DIFF_CACHE_IDLE_TTL, evict_stale_diffs, has_cached_diffs};
use crate::highlight::{HighlightRequest, dispatch_highlight_requests};
use crate::image_cache::{
    ImageByteLoader, ImageCacheKey, ImageDecodeRequest, dispatch_image_requests,
    evict_offscreen_images, has_cached_images, prune_image_pins_outside_range,
    release_image_owner_pins, update_image_row_pins,
};
use crate::markdown::MarkdownPendingRequests;
use crate::math::{
    MathCacheKey, MathRenderRequest, dispatch_math_requests, evict_offscreen_math, has_cached_math,
    prune_math_pins_outside_range, release_math_owner_pins, update_math_row_pins,
};
use crate::mermaid::{
    MermaidCacheKey, MermaidRenderRequest, dispatch_mermaid_requests, evict_offscreen_mermaid,
    has_cached_mermaid, prune_mermaid_pins_outside_range, release_mermaid_owner_pins,
    update_mermaid_row_pins,
};

/// Idle window after the last SVG text font lookup before GPUI unmaps retained font files.
pub const SVG_FONT_CACHE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Grace period after an image or Mermaid diagram leaves active viewports before its GPU bitmap
/// is evicted.
pub const OFF_SCREEN_MEDIA_EVICT_GRACE: Duration = Duration::from_secs(30);

const SVG_FONT_TRIM_RETRY_FLOOR: Duration = Duration::from_millis(50);
const OFF_SCREEN_MEDIA_RETRY_FLOOR: Duration = Duration::from_millis(250);

struct RowPinCollector {
    active: bool,
    images: SmallVec<[ImageCacheKey; 4]>,
    mermaid: SmallVec<[MermaidCacheKey; 2]>,
    math: SmallVec<[MathCacheKey; 4]>,
}

impl RowPinCollector {
    const fn new() -> Self {
        Self {
            active: false,
            images: SmallVec::new_const(),
            mermaid: SmallVec::new_const(),
            math: SmallVec::new_const(),
        }
    }
}

thread_local! {
    static SVG_FONT_TRIM_TASK: RefCell<Option<Task<()>>> = const { RefCell::new(None) };
    static OFFSCREEN_MEDIA_EVICT_TASK: RefCell<Option<Task<()>>> = const { RefCell::new(None) };
    static ROW_PIN_COLLECTOR: RefCell<RowPinCollector> = const { RefCell::new(RowPinCollector::new()) };
}

/// Tracks cache keys pinned by mounted `ChatView` rows keyed by `(owner_entity_id, row_index)` so
/// off-screen GPU eviction never drops a texture while it remains visible.
pub(crate) struct ViewportPinTable<K, O = EntityId> {
    by_owner: FxHashMap<O, FxHashMap<usize, SmallVec<[K; 2]>>>,
    ref_counts: FxHashMap<K, usize>,
}

impl<K: Copy + Eq + Hash, O: Copy + Eq + Hash> ViewportPinTable<K, O> {
    pub(crate) fn new() -> Self {
        Self {
            by_owner: FxHashMap::default(),
            ref_counts: FxHashMap::default(),
        }
    }

    pub(crate) fn is_pinned(&self, key: &K) -> bool {
        self.ref_counts.contains_key(key)
    }

    /// Replaces the keys pinned by `(owner, row_ix)` with deduplicated `next_keys`, invoking
    /// `on_unpinned` for each key whose total ref-count reaches zero.
    pub(crate) fn update_row(
        &mut self,
        owner: O,
        row_ix: usize,
        next_keys: &[K],
        mut on_unpinned: impl FnMut(&K),
    ) -> bool {
        if next_keys.is_empty() {
            let Some(rows) = self.by_owner.get_mut(&owner) else {
                return false;
            };
            let Some(prev) = rows.remove(&row_ix) else {
                return false;
            };

            if rows.is_empty() {
                self.by_owner.remove(&owner);
            }

            return self.release_keys(&prev, &mut on_unpinned);
        }

        let rows = self.by_owner.entry(owner).or_default();

        if let Some(existing) = rows.get(&row_ix)
            && existing.as_slice() == next_keys
        {
            return false;
        }

        let prev = rows.insert(row_ix, SmallVec::from_slice(next_keys));

        // Increment next keys before releasing previous ones so retained keys never dip to zero.
        for key in next_keys {
            *self.ref_counts.entry(*key).or_insert(0) += 1;
        }

        match prev {
            Some(prev_keys) => self.release_keys(&prev_keys, &mut on_unpinned),
            None => false,
        }
    }

    /// Removes row pins for `owner` outside `keep_range`, invoking `on_unpinned` for each key
    /// whose total ref-count drops to zero.
    pub(crate) fn prune_owner_outside_range(
        &mut self,
        owner: O,
        keep_range: Range<usize>,
        mut on_unpinned: impl FnMut(&K),
    ) -> bool {
        let Some(rows) = self.by_owner.get_mut(&owner) else {
            return false;
        };

        let mut removed_keys: SmallVec<[K; 8]> = SmallVec::new();

        rows.retain(|row_ix, keys| {
            if keep_range.contains(row_ix) {
                true
            } else {
                removed_keys.extend(keys.iter().copied());
                false
            }
        });

        if rows.is_empty() {
            self.by_owner.remove(&owner);
        }

        self.release_keys(&removed_keys, &mut on_unpinned)
    }

    /// Releases every pin owned by `owner`, invoking `on_unpinned` for keys reaching zero.
    pub(crate) fn release_owner(&mut self, owner: O, mut on_unpinned: impl FnMut(&K)) -> bool {
        let Some(rows) = self.by_owner.remove(&owner) else {
            return false;
        };

        let mut unpinned_any = false;

        for keys in rows.into_values() {
            unpinned_any |= self.release_keys(&keys, &mut on_unpinned);
        }

        unpinned_any
    }

    pub(crate) fn clear(&mut self) {
        self.by_owner.clear();
        self.ref_counts.clear();
    }

    fn release_keys(&mut self, keys: &[K], on_unpinned: &mut impl FnMut(&K)) -> bool {
        let mut unpinned_any = false;

        for key in keys {
            if let Some(count) = self.ref_counts.get_mut(key) {
                if *count <= 1 {
                    self.ref_counts.remove(key);
                    on_unpinned(key);
                    unpinned_any = true;
                } else {
                    *count -= 1;
                }
            }
        }

        unpinned_any
    }
}

pub(crate) fn record_rendered_image_pin(key: ImageCacheKey) {
    ROW_PIN_COLLECTOR.with(|cell| {
        let mut collector = cell.borrow_mut();

        if collector.active && !collector.images.contains(&key) {
            collector.images.push(key);
        }
    });
}

pub(crate) fn record_rendered_mermaid_pin(key: MermaidCacheKey) {
    ROW_PIN_COLLECTOR.with(|cell| {
        let mut collector = cell.borrow_mut();

        if collector.active && !collector.mermaid.contains(&key) {
            collector.mermaid.push(key);
        }
    });
}

pub(crate) fn record_rendered_math_pin(key: MathCacheKey) {
    ROW_PIN_COLLECTOR.with(|cell| {
        let mut collector = cell.borrow_mut();

        if collector.active && !collector.math.contains(&key) {
            collector.math.push(key);
        }
    });
}

struct RowPinScopeGuard {
    prev_active: bool,
    prev_images: SmallVec<[ImageCacheKey; 4]>,
    prev_mermaid: SmallVec<[MermaidCacheKey; 2]>,
    prev_math: SmallVec<[MathCacheKey; 4]>,
    committed: bool,
}

impl Drop for RowPinScopeGuard {
    fn drop(&mut self) {
        if !self.committed {
            ROW_PIN_COLLECTOR.with(|cell| {
                let mut collector = cell.borrow_mut();
                collector.active = self.prev_active;
                collector.images = mem::take(&mut self.prev_images);
                collector.mermaid = mem::take(&mut self.prev_mermaid);
                collector.math = mem::take(&mut self.prev_math);
            });
        }
    }
}

/// Runs `render_row` while collecting any image, Mermaid, and math keys touched by
/// `(owner, row_ix)`, updating viewport pins once the row finishes rendering.
pub(crate) fn with_media_pin_row<R>(
    owner: EntityId,
    row_ix: usize,
    cx: &mut App,
    render_row: impl FnOnce(&mut App) -> R,
) -> R {
    let mut guard = ROW_PIN_COLLECTOR.with(|cell| {
        let mut collector = cell.borrow_mut();
        let prev_active = collector.active;
        let prev_images = mem::take(&mut collector.images);
        let prev_mermaid = mem::take(&mut collector.mermaid);
        let prev_math = mem::take(&mut collector.math);
        collector.active = true;

        RowPinScopeGuard {
            prev_active,
            prev_images,
            prev_mermaid,
            prev_math,
            committed: false,
        }
    });

    let result = render_row(cx);

    let (images, mermaid, math) = ROW_PIN_COLLECTOR.with(|cell| {
        let mut collector = cell.borrow_mut();
        let images = mem::take(&mut collector.images);
        let mermaid = mem::take(&mut collector.mermaid);
        let math = mem::take(&mut collector.math);
        collector.active = guard.prev_active;
        collector.images = mem::take(&mut guard.prev_images);
        collector.mermaid = mem::take(&mut guard.prev_mermaid);
        collector.math = mem::take(&mut guard.prev_math);
        guard.committed = true;

        (images, mermaid, math)
    });

    let unpinned_img = update_image_row_pins(owner, row_ix, &images);
    let unpinned_mmd = update_mermaid_row_pins(owner, row_ix, &mermaid);
    let unpinned_math = update_math_row_pins(owner, row_ix, &math);

    if unpinned_img || unpinned_mmd || unpinned_math {
        schedule_offscreen_media_eviction(cx);
    }

    result
}

/// Releases image, Mermaid, and math row pins outside `keep_range` for `owner` and arms
/// off-screen eviction when any key becomes unpinned.
pub(crate) fn prune_owner_media_pins_outside_range(
    owner: EntityId,
    keep_range: Range<usize>,
    cx: &mut App,
) {
    let unpinned_img = prune_image_pins_outside_range(owner, keep_range.clone());
    let unpinned_mmd = prune_mermaid_pins_outside_range(owner, keep_range.clone());
    let unpinned_math = prune_math_pins_outside_range(owner, keep_range);

    if unpinned_img || unpinned_mmd || unpinned_math {
        schedule_offscreen_media_eviction(cx);
    }
}

/// Releases all viewport media pins owned by `owner` (for example when switching away from a chat,
/// hiding the window, or releasing a `ChatView`) and arms off-screen eviction.
pub fn release_owner_media_pins(owner: EntityId, cx: &mut App) {
    let unpinned_img = release_image_owner_pins(owner);
    let unpinned_mmd = release_mermaid_owner_pins(owner);
    let unpinned_math = release_math_owner_pins(owner);

    if unpinned_img || unpinned_mmd || unpinned_math || has_cached_diffs() {
        schedule_offscreen_media_eviction(cx);
    }
}

/// Returns `true` when the transcript image, Mermaid, or math bitmap cache currently
/// retains at least one GPU texture entry.
pub(crate) fn has_cached_media_bitmaps() -> bool {
    has_cached_images() || has_cached_mermaid() || has_cached_math()
}

/// Arms a single self-rearming off-screen GPU eviction timer when not already scheduled.
pub(crate) fn schedule_offscreen_media_eviction(cx: &mut App) {
    let already_scheduled = OFFSCREEN_MEDIA_EVICT_TASK.with(|slot| slot.borrow().is_some());

    if already_scheduled {
        return;
    }

    let bg = cx.background_executor().clone();

    let task = cx.spawn(async move |cx| {
        let mut wait = OFF_SCREEN_MEDIA_EVICT_GRACE;

        loop {
            bg.timer(wait).await;

            let next_retry = cx.update(|cx| {
                let now = Instant::now();
                let img_retry = evict_offscreen_images(now, OFF_SCREEN_MEDIA_EVICT_GRACE, cx);
                let mmd_retry = evict_offscreen_mermaid(now, OFF_SCREEN_MEDIA_EVICT_GRACE, cx);
                let math_retry = evict_offscreen_math(now, OFF_SCREEN_MEDIA_EVICT_GRACE, cx);
                let diff_retry = evict_stale_diffs(now, DIFF_CACHE_IDLE_TTL);

                let next = [img_retry, mmd_retry, math_retry, diff_retry]
                    .into_iter()
                    .flatten()
                    .min();

                if next.is_none() {
                    OFFSCREEN_MEDIA_EVICT_TASK.with(|slot| {
                        *slot.borrow_mut() = None;
                    });
                }

                next
            });

            match next_retry {
                Some(remaining) => wait = remaining.max(OFF_SCREEN_MEDIA_RETRY_FLOOR),
                None => break,
            }
        }
    });

    OFFSCREEN_MEDIA_EVICT_TASK.with(|slot| {
        *slot.borrow_mut() = Some(task);
    });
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

/// Outcome of a timeout-based idle engine eviction attempt.
pub(crate) enum IdleEngineUnload<T> {
    Empty,
    Unloaded(Arc<T>),
    Active(Duration),
}

struct IdleEngineSlot<T> {
    engine: Option<Arc<T>>,
    active_jobs: usize,
    idle_gen: u64,
    last_finished_at: Option<Instant>,
}

/// Shared lazy background engine store supporting concurrent refcounted leases and safe
/// off-thread eviction once idle.
pub(crate) struct IdleEngineStore<T> {
    slot: Mutex<IdleEngineSlot<T>>,
}

/// Active lease keeping an [`IdleEngineStore`] instance alive for the duration of a job.
pub(crate) struct IdleEngineLease<'a, T> {
    store: &'a IdleEngineStore<T>,
    engine: Option<Arc<T>>,
    released: bool,
}

impl<T> IdleEngineLease<'_, T> {
    pub(crate) fn engine(&self) -> &T {
        self.engine
            .as_deref()
            .expect("idle engine lease stays active until released")
    }

    pub(crate) fn release(mut self) -> u64 {
        // Drop the local Arc clone before updating active_jobs so the slot holds the sole
        // strong reference once this lease finishes.
        let _ = self.engine.take();
        self.finish()
    }

    fn finish(&mut self) -> u64 {
        if self.released {
            return 0;
        }

        self.released = true;
        let mut slot = self.store.slot.lock();
        slot.active_jobs = slot.active_jobs.saturating_sub(1);
        slot.idle_gen = slot.idle_gen.wrapping_add(1);
        slot.last_finished_at = Some(Instant::now());

        slot.idle_gen
    }
}

impl<T> Drop for IdleEngineLease<'_, T> {
    fn drop(&mut self) {
        let _ = self.engine.take();
        let _ = self.finish();
    }
}

impl<T> IdleEngineStore<T> {
    pub(crate) const fn new() -> Self {
        Self {
            slot: Mutex::new(IdleEngineSlot {
                engine: None,
                active_jobs: 0,
                idle_gen: 0,
                last_finished_at: None,
            }),
        }
    }

    pub(crate) fn is_loaded(&self) -> bool {
        self.slot.lock().engine.is_some()
    }

    #[cfg(test)]
    pub(crate) fn idle_gen(&self) -> u64 {
        self.slot.lock().idle_gen
    }

    #[cfg(test)]
    pub(crate) fn inspect_loaded<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        self.slot.lock().engine.as_deref().map(f)
    }

    pub(crate) fn acquire(&self, load: impl FnOnce() -> T) -> IdleEngineLease<'_, T> {
        {
            let mut slot = self.slot.lock();

            if let Some(engine) = slot.engine.as_ref().map(Arc::clone) {
                slot.active_jobs += 1;
                slot.idle_gen = slot.idle_gen.wrapping_add(1);

                return IdleEngineLease {
                    store: self,
                    engine: Some(engine),
                    released: false,
                };
            }
        }

        // Load outside the lock so concurrent callers do not block on engine initialization.
        let loaded = Arc::new(load());
        let mut slot = self.slot.lock();
        let engine = Arc::clone(slot.engine.get_or_insert(loaded));
        slot.active_jobs += 1;
        slot.idle_gen = slot.idle_gen.wrapping_add(1);

        IdleEngineLease {
            store: self,
            engine: Some(engine),
            released: false,
        }
    }

    /// Evicts the cached engine when no jobs are active and no newer work ran since `expected_gen`.
    /// Returns the `Arc` so the caller drops it outside the lock on a background pool thread.
    pub(crate) fn unload_if_gen_matches(&self, expected_gen: u64) -> Option<Arc<T>> {
        let mut slot = self.slot.lock();

        if slot.active_jobs == 0 && slot.idle_gen == expected_gen {
            slot.engine.take()
        } else {
            None
        }
    }

    /// Evicts the cached engine when no jobs are active and at least `timeout` elapsed since the
    /// last lease finished. Returns the `Arc` so the caller drops it outside the lock.
    pub(crate) fn unload_if_idle(&self, now: Instant, timeout: Duration) -> IdleEngineUnload<T> {
        let mut slot = self.slot.lock();

        if slot.engine.is_none() {
            return IdleEngineUnload::Empty;
        }
        if slot.active_jobs > 0 {
            return IdleEngineUnload::Active(timeout);
        }

        let elapsed = slot
            .last_finished_at
            .map_or(timeout, |finished| now.saturating_duration_since(finished));

        if elapsed < timeout {
            return IdleEngineUnload::Active(timeout.saturating_sub(elapsed));
        }

        match slot.engine.take() {
            Some(evicted) => IdleEngineUnload::Unloaded(evicted),
            None => IdleEngineUnload::Empty,
        }
    }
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

    pub(crate) fn peek_status_lru(&mut self, key: &K) -> AssetPeek<V> {
        if let Some(entry) = self.cache.get_lru(key) {
            AssetPeek::Hit(entry)
        } else if self.in_flight.contains_key(key) {
            AssetPeek::InFlight
        } else {
            AssetPeek::Miss
        }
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
        mut on_committed: impl FnMut(&K, &V),
    ) -> (bool, Vec<Arc<RenderImage>>) {
        let mut inserted = false;

        for (key, entry) in finished {
            guard.mark_completed(&key);
            let still_tracked =
                self.generation == generation && self.in_flight.remove(&key).is_some();

            if still_tracked {
                on_committed(&key, &entry);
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
/// bounded parallel batches on the background executor, drops retired GPU textures, invokes
/// `on_committed` per inserted entry, and notifies `entity` at most once per batch.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_gpu_asset_batch_with_hook<K, V, G, C, R, T, F, H>(
    cache: &'static LocalKey<RefCell<GpuAssetCacheState<K, V, G>>>,
    requests: Vec<R>,
    max_in_flight: usize,
    max_concurrent: usize,
    entity: WeakEntity<T>,
    cx: &mut App,
    key_of: fn(&R) -> K,
    make_ctx: impl FnMut() -> (G, C),
    render_one: F,
    mut on_committed: H,
) -> bool
where
    K: Eq + Hash + Copy + Send + 'static,
    V: Clone + GpuCacheEntry + Send + 'static,
    G: 'static,
    C: Send + 'static,
    R: Send + 'static,
    T: 'static,
    F: Fn(R, C) -> (K, V) + Send + Sync + 'static,
    H: FnMut(&K, &V) -> bool + 'static,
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
            let mut needs_evict = false;

            let (inserted_any, retired) = cache.with(|c| {
                c.borrow_mut()
                    .commit_batch(generation, finished, &mut guard, |key, entry| {
                        needs_evict |= on_committed(key, entry);
                    })
            });

            if inserted_any || !retired.is_empty() || needs_evict {
                cx.update(|cx| {
                    drop_retired_gpu_images(retired, cx);

                    if needs_evict {
                        schedule_offscreen_media_eviction(cx);
                    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_pin_table_tracks_shared_owners_and_range_pruning() {
        let mut pins: ViewportPinTable<u64, u64> = ViewportPinTable::new();
        let mut unpinned = Vec::new();

        // Owner 1 pins key 10 on row 2 and key 20 on row 8; owner 2 also pins key 10.
        assert!(!pins.update_row(1, 2, &[10], |&k| unpinned.push(k)));
        assert!(!pins.update_row(1, 8, &[20], |&k| unpinned.push(k)));
        assert!(!pins.update_row(2, 0, &[10], |&k| unpinned.push(k)));
        assert!(pins.is_pinned(&10));
        assert!(pins.is_pinned(&20));

        // Re-updating row 2 with identical key 10 is a no-op.
        assert!(!pins.update_row(1, 2, &[10], |&k| unpinned.push(k)));
        assert!(unpinned.is_empty());

        // Pruning owner 1 outside 5..12 drops row 2 (key 10 stays pinned by owner 2).
        assert!(!pins.prune_owner_outside_range(1, 5..12, |&k| unpinned.push(k)));
        assert!(pins.is_pinned(&10));
        assert!(pins.is_pinned(&20));
        assert!(unpinned.is_empty());

        // Releasing owner 1 unpins key 20; releasing owner 2 unpins key 10.
        assert!(pins.release_owner(1, |&k| unpinned.push(k)));
        assert_eq!(unpinned, vec![20]);
        assert!(!pins.is_pinned(&20));
        assert!(pins.is_pinned(&10));

        assert!(pins.release_owner(2, |&k| unpinned.push(k)));
        assert_eq!(unpinned, vec![20, 10]);
        assert!(!pins.is_pinned(&10));
    }
}
