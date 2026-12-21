//! Reusable bounded caches for GPUI rendering hot paths (`TwoGenCache` and `BoundedGpuCache`).

use std::collections::VecDeque;
use std::collections::hash_map::Entry;
use std::hash::Hash;
use std::mem;
use std::sync::Arc;

use gpui::RenderImage;
use rustc_hash::FxHashMap;

/// Bounded two-generation promotion cache backed by `FxHashMap`.
///
/// Hot hits in `previous` are promoted to `current` in O(1); when `current` reaches `gen_limit`,
/// it rotates into `previous` and the older generation is dropped.
pub struct TwoGenCache<K, V> {
    current: FxHashMap<K, V>,
    previous: FxHashMap<K, V>,
    gen_limit: usize,
}

impl<K, V> TwoGenCache<K, V>
where
    K: Eq + Hash,
{
    pub fn new(gen_limit: usize) -> Self {
        Self {
            current: FxHashMap::default(),
            previous: FxHashMap::default(),
            gen_limit: gen_limit.max(1),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.current.is_empty() && self.previous.is_empty()
    }

    pub fn len(&self) -> usize {
        self.current.len() + self.previous.len()
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.current.contains_key(key) || self.previous.contains_key(key)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.current.values().chain(self.previous.values())
    }

    pub fn clear(&mut self) {
        self.current.clear();
        self.previous.clear();
    }

    pub fn retain(&mut self, mut predicate: impl FnMut(&K, &mut V) -> bool) {
        self.current.retain(&mut predicate);
        self.previous.retain(&mut predicate);
    }

    fn rotate_if_full(&mut self) {
        if self.current.len() >= self.gen_limit {
            self.previous.clear();

            mem::swap(&mut self.current, &mut self.previous);
        }
    }

    /// Inserts `value` into the active generation, rotating if full, and returns a reference.
    pub fn insert(&mut self, key: K, value: V) -> &V {
        self.rotate_if_full();

        self.current.entry(key).insert_entry(value).into_mut()
    }

    /// Looks up `key`, promoting from `previous` into `current` on a warm hit.
    pub fn get_promoted(&mut self, key: K) -> Option<&V> {
        if self.current.len() < self.gen_limit {
            return match self.current.entry(key) {
                Entry::Occupied(entry) => Some(entry.into_mut()),
                Entry::Vacant(entry) => {
                    let promoted = self.previous.remove(entry.key())?;

                    Some(entry.insert(promoted))
                }
            };
        }

        if self.current.contains_key(&key) {
            return self.current.get(&key);
        }

        if let Some(promoted) = self.previous.remove(&key) {
            return Some(self.insert(key, promoted));
        }

        None
    }

    /// Looks up `key`, promoting on warm hit, or computes and inserts a new value on miss.
    pub fn get_or_insert_with(&mut self, key: K, build: impl FnOnce() -> V) -> &V {
        if self.current.len() < self.gen_limit {
            let previous = &mut self.previous;

            return self
                .current
                .entry(key)
                .or_insert_with_key(|k| previous.remove(k).unwrap_or_else(build));
        }

        if self.current.contains_key(&key) {
            return self.current.get(&key).expect("verified cache hit");
        }

        if let Some(promoted) = self.previous.remove(&key) {
            return self.insert(key, promoted);
        }

        let value = build();

        self.insert(key, value)
    }

    /// Looks up `key` verifying `matches(cached)` (to guard against hash-key collisions),
    /// promoting on warm hit or building and inserting a fresh value on miss/mismatch.
    pub fn get_or_insert_matching(
        &mut self,
        key: K,
        matches: impl Fn(&V) -> bool,
        build: impl FnOnce() -> V,
    ) -> &V {
        if self.current.len() < self.gen_limit {
            return match self.current.entry(key) {
                Entry::Occupied(mut entry) => {
                    if !matches(entry.get()) {
                        let replacement = self
                            .previous
                            .remove(entry.key())
                            .filter(&matches)
                            .unwrap_or_else(build);

                        entry.insert(replacement);
                    }

                    entry.into_mut()
                }
                Entry::Vacant(entry) => {
                    let value = self
                        .previous
                        .remove(entry.key())
                        .filter(&matches)
                        .unwrap_or_else(build);

                    entry.insert(value)
                }
            };
        }

        if self.current.get(&key).is_some_and(&matches) {
            return self.current.get(&key).expect("verified cache hit");
        }

        if let Some(promoted) = self.previous.remove(&key)
            && matches(&promoted)
        {
            return self.insert(key, promoted);
        }

        let value = build();

        self.insert(key, value)
    }
}

/// Entry stored inside a `BoundedGpuCache` that reports its estimated GPU byte cost and
/// yields its retired `Arc<RenderImage>` when evicted or overwritten.
pub trait GpuCacheEntry {
    fn estimated_gpu_bytes(&self) -> usize;

    fn into_render_image(self) -> Option<Arc<RenderImage>>;
}

/// Entry- and byte-bounded LRU cache that queues evicted `Arc<RenderImage>` handles for
/// foreground `cx.drop_image(...)` cleanup.
pub struct BoundedGpuCache<K, V> {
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
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: FxHashMap::default(),
            order: VecDeque::new(),
            total_gpu_bytes: 0,
            pending_gpu_drops: Vec::new(),
            max_entries,
            max_bytes,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_gpu_bytes(&self) -> usize {
        self.total_gpu_bytes
    }

    pub fn pending_gpu_drops_len(&self) -> usize {
        self.pending_gpu_drops.len()
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    pub fn peek(&self, key: &K) -> Option<V> {
        self.entries.get(key).cloned()
    }

    /// Looks up `key` and promotes it to the most-recently-used position in the eviction queue.
    pub fn get_lru(&mut self, key: &K) -> Option<V> {
        let value = self.entries.get(key)?.clone();

        if self.order.back() != Some(key)
            && let Some(pos) = self.order.iter().position(|existing| existing == key)
        {
            self.order.remove(pos);
            self.order.push_back(*key);
        }

        Some(value)
    }

    pub fn queue_gpu_drop(&mut self, image: Arc<RenderImage>) {
        self.pending_gpu_drops.push(image);
    }

    pub fn insert(&mut self, key: K, entry: V) {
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

    pub fn clear(&mut self) {
        for (_, entry) in self.entries.drain() {
            if let Some(image) = entry.into_render_image() {
                self.pending_gpu_drops.push(image);
            }
        }

        self.order.clear();

        self.total_gpu_bytes = 0;
    }

    pub fn take_pending_gpu_drops(&mut self) -> Vec<Arc<RenderImage>> {
        mem::take(&mut self.pending_gpu_drops)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_gen_cache_promotes_warm_hits_across_rotations() {
        let mut cache = TwoGenCache::new(2);

        assert_eq!(*cache.get_or_insert_with(1, || "a"), "a");
        assert_eq!(*cache.get_or_insert_with(2, || "b"), "b");
        // Inserts 3 -> rotates {1, 2} into previous.
        assert_eq!(*cache.get_or_insert_with(3, || "c"), "c");
        // Warm hit on 1 promotes it back into current.
        assert_eq!(cache.get_promoted(1), Some(&"a"));
        // Next insert rotates {1, 3} into previous, evicting 2.
        assert_eq!(*cache.get_or_insert_with(4, || "d"), "d");
        assert_eq!(cache.get_promoted(2), None);
        assert_eq!(cache.get_promoted(1), Some(&"a"));
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct TestGpuEntry(usize);

    impl GpuCacheEntry for TestGpuEntry {
        fn estimated_gpu_bytes(&self) -> usize {
            self.0
        }

        fn into_render_image(self) -> Option<Arc<RenderImage>> {
            None
        }
    }

    #[test]
    fn bounded_gpu_cache_get_lru_protects_hot_entries_from_eviction() {
        let mut cache = BoundedGpuCache::new(2, 1024);

        cache.insert(1u64, TestGpuEntry(10));
        cache.insert(2u64, TestGpuEntry(10));

        // Touch key 1 so key 2 becomes the least-recently-used entry.
        assert_eq!(cache.get_lru(&1), Some(TestGpuEntry(10)));

        // Inserting key 3 should evict key 2, keeping hot key 1.
        cache.insert(3u64, TestGpuEntry(10));

        assert_eq!(cache.peek(&2), None);
        assert_eq!(cache.peek(&1), Some(TestGpuEntry(10)));
        assert_eq!(cache.peek(&3), Some(TestGpuEntry(10)));
    }
}
