//! Reusable bounded caches for GPUI rendering hot paths (`TwoGenCache`, `BoundedLru`, and `BoundedGpuCache`).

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
    measure: Option<fn(&V) -> usize>,
    current_bytes: usize,
    previous_bytes: usize,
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
            measure: None,
            current_bytes: 0,
            previous_bytes: 0,
        }
    }

    /// Creates a two-generation cache that incrementally tracks total estimated entry bytes in
    /// O(1) across insertions, promotions, rotations, and retention.
    pub fn with_byte_estimator(gen_limit: usize, measure: fn(&V) -> usize) -> Self {
        Self {
            measure: Some(measure),
            ..Self::new(gen_limit)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.current.is_empty() && self.previous.is_empty()
    }

    pub fn len(&self) -> usize {
        self.current.len() + self.previous.len()
    }

    pub fn estimated_bytes(&self) -> usize {
        self.current_bytes.saturating_add(self.previous_bytes)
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
        self.current_bytes = 0;
        self.previous_bytes = 0;
    }

    pub fn retain(&mut self, mut predicate: impl FnMut(&K, &mut V) -> bool) {
        if let Some(measure) = self.measure {
            let mut current_bytes = 0usize;

            self.current.retain(|key, value| {
                let keep = predicate(key, value);
                if keep {
                    current_bytes = current_bytes.saturating_add(measure(value));
                }
                keep
            });

            let mut previous_bytes = 0usize;

            self.previous.retain(|key, value| {
                let keep = predicate(key, value);
                if keep {
                    previous_bytes = previous_bytes.saturating_add(measure(value));
                }
                keep
            });

            self.current_bytes = current_bytes;
            self.previous_bytes = previous_bytes;
        } else {
            self.current.retain(&mut predicate);
            self.previous.retain(&mut predicate);
        }
    }

    fn rotate_if_full(&mut self) {
        if self.current.len() >= self.gen_limit {
            self.previous.clear();
            self.previous_bytes = 0;
            mem::swap(&mut self.current, &mut self.previous);
            mem::swap(&mut self.current_bytes, &mut self.previous_bytes);
        }
    }

    /// Inserts `value` into the active generation, rotating if full, and returns a reference.
    pub fn insert(&mut self, key: K, value: V) -> &V {
        self.rotate_if_full();
        let next_bytes = self.measure.map_or(0, |measure| measure(&value));

        match self.current.entry(key) {
            Entry::Occupied(mut entry) => {
                if let Some(measure) = self.measure {
                    let old_bytes = measure(entry.get());
                    self.current_bytes = self
                        .current_bytes
                        .saturating_sub(old_bytes)
                        .saturating_add(next_bytes);
                }

                entry.insert(value);

                entry.into_mut()
            }
            Entry::Vacant(entry) => {
                self.current_bytes = self.current_bytes.saturating_add(next_bytes);
                entry.insert(value)
            }
        }
    }

    /// Looks up `key`, promoting from `previous` into `current` on a warm hit.
    pub fn get_promoted(&mut self, key: K) -> Option<&V> {
        if self.current.len() < self.gen_limit {
            let measure = self.measure;

            return match self.current.entry(key) {
                Entry::Occupied(entry) => Some(entry.into_mut()),
                Entry::Vacant(entry) => {
                    let promoted = self.previous.remove(entry.key())?;

                    if let Some(measure) = measure {
                        let bytes = measure(&promoted);
                        self.previous_bytes = self.previous_bytes.saturating_sub(bytes);
                        self.current_bytes = self.current_bytes.saturating_add(bytes);
                    }

                    Some(entry.insert(promoted))
                }
            };
        }
        if self.current.contains_key(&key) {
            return self.current.get(&key);
        }
        if let Some(promoted) = self.previous.remove(&key) {
            if let Some(measure) = self.measure {
                self.previous_bytes = self.previous_bytes.saturating_sub(measure(&promoted));
            }
            return Some(self.insert(key, promoted));
        }

        None
    }

    /// Looks up `key`, promoting on warm hit, or computes and inserts a new value on miss.
    pub fn get_or_insert_with(&mut self, key: K, build: impl FnOnce() -> V) -> &V {
        if self.current.len() < self.gen_limit {
            let measure = self.measure;

            return match self.current.entry(key) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let value = if let Some(promoted) = self.previous.remove(entry.key()) {
                        if let Some(measure) = measure {
                            self.previous_bytes =
                                self.previous_bytes.saturating_sub(measure(&promoted));
                        }
                        promoted
                    } else {
                        build()
                    };

                    if let Some(measure) = measure {
                        self.current_bytes = self.current_bytes.saturating_add(measure(&value));
                    }

                    entry.insert(value)
                }
            };
        }
        if self.current.contains_key(&key) {
            return self.current.get(&key).expect("verified cache hit");
        }
        if let Some(promoted) = self.previous.remove(&key) {
            if let Some(measure) = self.measure {
                self.previous_bytes = self.previous_bytes.saturating_sub(measure(&promoted));
            }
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
            let measure = self.measure;

            return match self.current.entry(key) {
                Entry::Occupied(mut entry) => {
                    if !matches(entry.get()) {
                        let promoted = self.previous.remove(entry.key()).and_then(|removed| {
                            if let Some(measure) = measure {
                                self.previous_bytes =
                                    self.previous_bytes.saturating_sub(measure(&removed));
                            }
                            matches(&removed).then_some(removed)
                        });
                        let replacement = promoted.unwrap_or_else(build);

                        if let Some(measure) = measure {
                            let old_bytes = measure(entry.get());
                            let next_bytes = measure(&replacement);
                            self.current_bytes = self
                                .current_bytes
                                .saturating_sub(old_bytes)
                                .saturating_add(next_bytes);
                        }

                        entry.insert(replacement);
                    }

                    entry.into_mut()
                }
                Entry::Vacant(entry) => {
                    let promoted = self.previous.remove(entry.key()).and_then(|removed| {
                        if let Some(measure) = measure {
                            self.previous_bytes =
                                self.previous_bytes.saturating_sub(measure(&removed));
                        }
                        matches(&removed).then_some(removed)
                    });
                    let value = promoted.unwrap_or_else(build);

                    if let Some(measure) = measure {
                        self.current_bytes = self.current_bytes.saturating_add(measure(&value));
                    }

                    entry.insert(value)
                }
            };
        }
        if self.current.get(&key).is_some_and(&matches) {
            return self.current.get(&key).expect("verified cache hit");
        }

        if let Some(removed) = self.previous.remove(&key) {
            if let Some(measure) = self.measure {
                self.previous_bytes = self.previous_bytes.saturating_sub(measure(&removed));
            }
            if matches(&removed) {
                return self.insert(key, removed);
            }
        }

        let value = build();
        self.insert(key, value)
    }
}

/// Entry- and optional-byte-bounded LRU cache backed by `FxHashMap` and `VecDeque`.
pub struct BoundedLru<K, V> {
    entries: FxHashMap<K, (V, usize)>,
    order: VecDeque<K>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: Option<usize>,
}

impl<K, V> BoundedLru<K, V>
where
    K: Clone + Eq + Hash,
{
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: FxHashMap::default(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: None,
        }
    }

    pub fn with_byte_limit(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_bytes: Some(max_bytes),
            ..Self::new(max_entries)
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    pub fn peek(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(value, _)| value)
    }

    fn touch_existing(&mut self, key: &K) {
        if self.order.back() != Some(key)
            && let Some(pos) = self.order.iter().position(|existing| existing == key)
        {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
    }

    /// Looks up `key` and promotes it to the most-recently-used position.
    pub fn get_lru(&mut self, key: &K) -> Option<&V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        self.touch_existing(key);
        self.entries.get(key).map(|(value, _)| value)
    }

    /// Inserts `value` with estimated byte cost `bytes` and returns any replaced or evicted values.
    pub fn insert(&mut self, key: K, value: V, bytes: usize) -> Vec<V> {
        let mut evicted = Vec::new();

        if let Some((previous, prev_bytes)) = self.entries.insert(key.clone(), (value, bytes)) {
            self.total_bytes = self.total_bytes.saturating_sub(prev_bytes);
            if let Some(pos) = self.order.iter().position(|existing| existing == &key) {
                self.order.remove(pos);
            }
            evicted.push(previous);
        }

        self.order.push_back(key);
        self.total_bytes = self.total_bytes.saturating_add(bytes);

        while (self.entries.len() > self.max_entries
            || self.max_bytes.is_some_and(|limit| self.total_bytes > limit))
            && self.order.len() > 1
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((removed, removed_bytes)) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
                evicted.push(removed);
            }
        }

        evicted
    }

    pub fn clear(&mut self) -> Vec<V> {
        let removed: Vec<V> = self.entries.drain().map(|(_, (value, _))| value).collect();
        self.order.clear();
        self.total_bytes = 0;
        removed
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
    lru: BoundedLru<K, V>,
    pending_gpu_drops: Vec<Arc<RenderImage>>,
}

impl<K, V> BoundedGpuCache<K, V>
where
    K: Copy + Eq + Hash,
    V: Clone + GpuCacheEntry,
{
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            lru: BoundedLru::with_byte_limit(max_entries, max_bytes),
            pending_gpu_drops: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.lru.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lru.is_empty()
    }

    pub fn total_gpu_bytes(&self) -> usize {
        self.lru.total_bytes()
    }

    pub fn pending_gpu_drops_len(&self) -> usize {
        self.pending_gpu_drops.len()
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.lru.contains_key(key)
    }

    pub fn peek(&self, key: &K) -> Option<V> {
        self.lru.peek(key).cloned()
    }

    /// Looks up `key` and promotes it to the most-recently-used position in the eviction queue.
    pub fn get_lru(&mut self, key: &K) -> Option<V> {
        self.lru.get_lru(key).cloned()
    }

    pub fn queue_gpu_drop(&mut self, image: Arc<RenderImage>) {
        self.pending_gpu_drops.push(image);
    }

    fn retire_entries(&mut self, removed: Vec<V>) {
        for entry in removed {
            if let Some(image) = entry.into_render_image() {
                self.pending_gpu_drops.push(image);
            }
        }
    }

    pub fn insert(&mut self, key: K, entry: V) {
        let entry_bytes = entry.estimated_gpu_bytes();
        let evicted = self.lru.insert(key, entry, entry_bytes);
        self.retire_entries(evicted);
    }

    pub fn clear(&mut self) {
        let removed = self.lru.clear();
        self.retire_entries(removed);
    }

    pub fn take_pending_gpu_drops(&mut self) -> Vec<Arc<RenderImage>> {
        mem::take(&mut self.pending_gpu_drops)
    }
}

/// Key-checked single-slot cache for derived dashboard and popover view models.
#[derive(Debug)]
pub struct Memoized<K, V> {
    slot: Option<(K, V)>,
}

impl<K, V> Default for Memoized<K, V> {
    fn default() -> Self {
        Self { slot: None }
    }
}

impl<K, V> Memoized<K, V> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn value(&self) -> Option<&V> {
        self.slot.as_ref().map(|(_, value)| value)
    }

    pub fn clear(&mut self) {
        self.slot = None;
    }

    pub fn get_or_insert_with(&mut self, key: K, build: impl FnOnce() -> V) -> &V
    where
        K: PartialEq,
    {
        let hit = self
            .slot
            .as_ref()
            .is_some_and(|(cached_key, _)| *cached_key == key);

        if !hit {
            let value = build();
            self.slot = Some((key, value));
        }

        &self.slot.as_ref().expect("memoized slot populated above").1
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

    #[test]
    fn two_gen_cache_tracks_estimated_bytes_across_mutations() {
        let assert_exact = |cache: &TwoGenCache<u32, String>| {
            let expected: usize = cache.values().map(String::len).sum();
            assert_eq!(cache.estimated_bytes(), expected);
        };
        let mut cache = TwoGenCache::with_byte_estimator(2, String::len);
        assert_exact(&cache);
        cache.insert(1, "alpha".to_string());
        assert_exact(&cache);

        // Overwriting an existing key adjusts current_bytes cleanly.
        cache.insert(1, "alpha-extended".to_string());
        assert_exact(&cache);
        cache.get_or_insert_with(2, || "bb".to_string());
        assert_exact(&cache);

        // Inserting key 3 rotates {1, 2} into previous.
        cache.insert(3, "ccc".to_string());
        assert_exact(&cache);

        // Warm promotion moves bytes from previous to current.
        assert_eq!(
            cache.get_promoted(1).map(String::as_str),
            Some("alpha-extended")
        );
        assert_exact(&cache);

        // Mismatch replacement updates bytes even when previous had an entry for the same key.
        cache.get_or_insert_matching(2, |v| v == "mismatch", || "replaced".to_string());
        assert_exact(&cache);
        cache.get_or_insert_matching(2, |v| v == "other", || "tiny".to_string());
        assert_exact(&cache);
        cache.retain(|&k, _| k != 3);
        assert_exact(&cache);
        cache.clear();
        assert_eq!(cache.estimated_bytes(), 0);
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

    #[test]
    fn memoized_recomputes_only_when_key_changes() {
        let mut cache = Memoized::new();
        let mut builds = 0usize;

        let first = *cache.get_or_insert_with((1u64, "a"), || {
            builds += 1;
            42
        });
        let second = *cache.get_or_insert_with((1u64, "a"), || {
            builds += 1;
            99
        });
        let third = *cache.get_or_insert_with((2u64, "a"), || {
            builds += 1;
            7
        });

        assert_eq!((first, second, third, builds), (42, 42, 7, 2));

        cache.clear();
        let fourth = *cache.get_or_insert_with((2u64, "a"), || {
            builds += 1;
            13
        });

        assert_eq!((fourth, builds), (13, 3));
    }
}
