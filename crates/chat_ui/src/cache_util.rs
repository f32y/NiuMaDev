//! Shared cache primitives and content-fingerprinting helpers for `nmd_chat_ui`.

use std::collections::VecDeque;
use std::hash::Hash;
use std::mem;
use std::sync::Arc;

use gpui::RenderImage;
use rustc_hash::FxHashMap;

pub(crate) const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

pub(crate) fn fnv_mix(state: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *state ^= u64::from(byte);
        *state = state.wrapping_mul(FNV_PRIME);
    }
}

pub(crate) fn fnv_hash(bytes: &[u8]) -> u64 {
    let mut state = FNV_OFFSET_BASIS;

    fnv_mix(&mut state, bytes);

    state
}

/// Entry stored inside a `BoundedGpuCache` that reports its estimated GPU byte cost and
/// yields its retired `Arc<RenderImage>` when evicted or overwritten.
pub(crate) trait GpuCacheEntry {
    fn estimated_gpu_bytes(&self) -> usize;

    fn into_render_image(self) -> Option<Arc<RenderImage>>;
}

/// Entry- and byte-bounded FIFO cache that queues evicted `Arc<RenderImage>` handles for
/// foreground `cx.drop_image(...)` cleanup.
pub(crate) struct BoundedGpuCache<K, V> {
    entries: FxHashMap<K, V>,
    order: VecDeque<K>,
    total_gpu_bytes: usize,
    pending_gpu_drops: Vec<Arc<RenderImage>>,
    max_entries: usize,
    max_bytes: usize,
}

impl<K, V> BoundedGpuCache<K, V>
where
    K: Copy + Eq + Hash,
    V: Clone + GpuCacheEntry,
{
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: FxHashMap::default(),
            order: VecDeque::new(),
            total_gpu_bytes: 0,
            pending_gpu_drops: Vec::new(),
            max_entries,
            max_bytes,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn total_gpu_bytes(&self) -> usize {
        self.total_gpu_bytes
    }

    #[cfg(test)]
    pub(crate) fn pending_gpu_drops_len(&self) -> usize {
        self.pending_gpu_drops.len()
    }

    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    pub(crate) fn peek(&self, key: &K) -> Option<V> {
        self.entries.get(key).cloned()
    }

    pub(crate) fn queue_gpu_drop(&mut self, image: Arc<RenderImage>) {
        self.pending_gpu_drops.push(image);
    }

    pub(crate) fn insert(&mut self, key: K, entry: V) {
        let entry_bytes = entry.estimated_gpu_bytes();

        if let Some(previous) = self.entries.insert(key, entry) {
            self.total_gpu_bytes = self
                .total_gpu_bytes
                .saturating_sub(previous.estimated_gpu_bytes());

            if let Some(image) = previous.into_render_image() {
                self.pending_gpu_drops.push(image);
            }

            if let Some(pos) = self.order.iter().position(|existing| existing == &key) {
                self.order.remove(pos);
            }
        }

        self.order.push_back(key);

        self.total_gpu_bytes = self.total_gpu_bytes.saturating_add(entry_bytes);

        while (self.entries.len() > self.max_entries || self.total_gpu_bytes > self.max_bytes)
            && self.order.len() > 1
        {
            if let Some(oldest) = self.order.pop_front()
                && let Some(removed) = self.entries.remove(&oldest)
            {
                self.total_gpu_bytes = self
                    .total_gpu_bytes
                    .saturating_sub(removed.estimated_gpu_bytes());

                if let Some(image) = removed.into_render_image() {
                    self.pending_gpu_drops.push(image);
                }
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        for (_, entry) in self.entries.drain() {
            if let Some(image) = entry.into_render_image() {
                self.pending_gpu_drops.push(image);
            }
        }

        self.order.clear();
        self.total_gpu_bytes = 0;
    }

    pub(crate) fn take_pending_gpu_drops(&mut self) -> Vec<Arc<RenderImage>> {
        mem::take(&mut self.pending_gpu_drops)
    }
}
