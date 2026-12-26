//! Shared cache, async asset batch dispatch, and content-fingerprinting helpers for `nmd_chat_ui`.

pub(crate) use nmd_base::format::{FNV_OFFSET_BASIS, fnv_hash, fnv_mix};
pub(crate) use nmd_ui::{BoundedGpuCache, BoundedLru, GpuCacheEntry, TwoGenCache};

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui::{App, Hsla, RenderImage, Rgba, WeakEntity};
use rustc_hash::FxHashSet;

use crate::highlight::{HighlightRequest, dispatch_highlight_requests};
use crate::image_cache::{ImageByteLoader, ImageDecodeRequest, dispatch_image_requests};
use crate::markdown::MarkdownPendingRequests;
use crate::math::{MathRenderRequest, dispatch_math_requests};
use crate::mermaid::{MermaidRenderRequest, dispatch_mermaid_requests};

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
pub(crate) struct GpuAssetCacheState<K, V> {
    pub(crate) cache: BoundedGpuCache<K, V>,
    pub(crate) in_flight: FxHashSet<K>,
    pub(crate) generation: u64,
}

impl<K, V> GpuAssetCacheState<K, V>
where
    K: Eq + Hash + Copy,
    V: Clone + GpuCacheEntry,
{
    pub(crate) fn new(max_entries: usize, max_gpu_bytes: usize) -> Self {
        Self {
            cache: BoundedGpuCache::new(max_entries, max_gpu_bytes),
            in_flight: FxHashSet::default(),
            generation: 0,
        }
    }

    pub(crate) fn peek_status(&self, key: &K) -> AssetPeek<V> {
        if let Some(entry) = self.cache.peek(key) {
            AssetPeek::Hit(entry)
        } else if self.in_flight.contains(key) {
            AssetPeek::InFlight
        } else {
            AssetPeek::Miss
        }
    }

    pub(crate) fn claim_requests<R>(
        &mut self,
        requests: Vec<R>,
        max_in_flight: usize,
        key_of: impl Fn(&R) -> K,
    ) -> (u64, Vec<R>) {
        let mut to_run = Vec::new();

        for req in requests {
            let key = key_of(&req);

            if self.cache.contains_key(&key) || self.in_flight.contains(&key) {
                continue;
            }
            if self.in_flight.len() >= max_in_flight {
                break;
            }

            self.in_flight.insert(key);
            to_run.push(req);
        }

        (self.generation, to_run)
    }

    pub(crate) fn commit_batch(
        &mut self,
        generation: u64,
        finished: Vec<(K, V)>,
        guard: &mut InFlightBatchGuard<K>,
    ) -> (bool, Vec<Arc<RenderImage>>) {
        let mut inserted = false;

        for (key, entry) in finished {
            guard.mark_completed(&key);
            let still_tracked = self.generation == generation && self.in_flight.remove(&key);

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

/// Releases retired `Arc<RenderImage>` handles through GPUI so sprite atlas memory stays bounded.
pub(crate) fn drop_retired_gpu_images(retired: Vec<Arc<RenderImage>>, cx: &mut App) {
    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

/// Drop guard that rolls back in-flight keys when an async foreground batch task is cancelled
/// before completion (for example when a window closes or task drops).
pub(crate) struct InFlightBatchGuard<K: Eq> {
    generation: u64,
    keys: Vec<K>,
    on_rollback: fn(u64, &[K]),
}

impl<K: Eq> InFlightBatchGuard<K> {
    pub(crate) fn new(generation: u64, keys: Vec<K>, on_rollback: fn(u64, &[K])) -> Self {
        Self {
            generation,
            keys,
            on_rollback,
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

impl<K: Eq> Drop for InFlightBatchGuard<K> {
    fn drop(&mut self) {
        if !self.keys.is_empty() {
            (self.on_rollback)(self.generation, &self.keys);
        }
    }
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

pub(crate) fn opaque_base(color: Hsla, dark_mode: bool) -> Rgba {
    let fallback = if dark_mode {
        Rgba {
            r: 0.08,
            g: 0.08,
            b: 0.10,
            a: 1.0,
        }
    } else {
        Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        }
    };

    composite_rgba(Rgba::from(color), fallback)
}

pub(crate) fn composite_rgba(fg: Rgba, bg: Rgba) -> Rgba {
    let alpha = fg.a.clamp(0.0, 1.0);
    let inv = 1.0 - alpha;

    Rgba {
        r: (fg.r * alpha + bg.r * inv).clamp(0.0, 1.0),
        g: (fg.g * alpha + bg.g * inv).clamp(0.0, 1.0),
        b: (fg.b * alpha + bg.b * inv).clamp(0.0, 1.0),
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
