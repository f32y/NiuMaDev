//! Bounded LRU cache with concurrent in-flight deduplication and generation-based invalidation.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use parking_lot::Mutex;
use tokio::sync::watch;

struct InFlightEntry<R> {
    id: u64,
    rx: watch::Receiver<Option<R>>,
}

struct CacheState<K, V, R> {
    cache: HashMap<K, V>,
    order: VecDeque<K>,
    in_flight: HashMap<K, InFlightEntry<R>>,
}

struct InFlightGuard<'a, K: Eq + Hash, V, R> {
    state: &'a Mutex<CacheState<K, V, R>>,
    key: K,
    id: u64,
    armed: bool,
}

impl<K: Eq + Hash, V, R> InFlightGuard<'_, K, V, R> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<K: Eq + Hash, V, R> Drop for InFlightGuard<'_, K, V, R> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let mut guard = self.state.lock();

        if guard
            .in_flight
            .get(&self.key)
            .is_some_and(|entry| entry.id == self.id)
        {
            guard.in_flight.remove(&self.key);
        }
    }
}

/// Bounded LRU cache that collapses concurrent misses for the same key onto one leader future
/// and drops evicted values outside its mutex.
pub(crate) struct SingleflightLruCache<K, V, R> {
    max_entries: usize,
    generation: AtomicU64,
    next_id: AtomicU64,
    state: Mutex<CacheState<K, V, R>>,
}

impl<K, V, R> SingleflightLruCache<K, V, R>
where
    K: Clone + Eq + Hash,
    V: Clone,
    R: Clone,
{
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            generation: AtomicU64::new(0),
            next_id: AtomicU64::new(1),
            state: Mutex::new(CacheState {
                cache: HashMap::new(),
                order: VecDeque::new(),
                in_flight: HashMap::new(),
            }),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.state.lock().cache.len()
    }

    /// Evicts expired entries outside the mutex and returns the earliest remaining deadline.
    pub(crate) fn prune_and_next_deadline(
        &self,
        is_expired: impl Fn(&V) -> bool,
        deadline_of: impl Fn(&V) -> Instant,
    ) -> Option<Instant> {
        let (evicted, next_deadline) = {
            let mut guard = self.state.lock();
            let evicted = prune_entries(&mut guard, &is_expired, self.max_entries);
            let next_deadline = guard.cache.values().map(deadline_of).min();
            (evicted, next_deadline)
        };

        drop(evicted);

        next_deadline
    }

    pub(crate) fn invalidate(&self, key: Option<&K>) {
        self.generation.fetch_add(1, Ordering::SeqCst);

        let (dropped_entries, dropped_in_flight) = {
            let mut guard = self.state.lock();

            if let Some(key) = key {
                let entry = guard.cache.remove(key);
                guard.order.retain(|existing| existing != key);
                let in_flight = guard.in_flight.remove(key);
                (
                    entry.into_iter().collect::<Vec<_>>(),
                    in_flight.into_iter().collect::<Vec<_>>(),
                )
            } else {
                let entries: Vec<_> = guard.cache.drain().map(|(_, v)| v).collect();
                guard.order.clear();
                let in_flight: Vec<_> = guard.in_flight.drain().map(|(_, v)| v).collect();
                (entries, in_flight)
            }
        };

        drop(dropped_entries);
        drop(dropped_in_flight);
    }

    /// Returns a cached value when `try_hit` accepts it, awaits an in-flight leader for `key`,
    /// or runs `leader` and commits its returned optional cache value if generation matches.
    pub(crate) async fn get_or_run<HitFn, ExpiredFn, LeaderFn, LeaderFut, FallbackFn, FallbackFut>(
        &self,
        key: K,
        try_hit: HitFn,
        is_expired: ExpiredFn,
        leader: LeaderFn,
        fallback: FallbackFn,
    ) -> R
    where
        HitFn: FnOnce(&V) -> Option<R>,
        ExpiredFn: Fn(&V) -> bool,
        LeaderFn: FnOnce(Option<V>) -> LeaderFut,
        LeaderFut: Future<Output = (R, Option<V>)>,
        FallbackFn: FnOnce() -> FallbackFut,
        FallbackFut: Future<Output = R>,
    {
        enum Action<V, R> {
            Hit(R),
            Wait(watch::Receiver<Option<R>>),
            Run(watch::Sender<Option<R>>, Option<V>, u64, u64),
        }

        let (action, evicted) = {
            let mut guard = self.state.lock();
            let evicted = prune_entries(&mut guard, &is_expired, self.max_entries);

            let hit = guard.cache.get(&key).and_then(try_hit);

            let action = if let Some(result) = hit {
                touch_order(&mut guard.order, &key);
                Action::Hit(result)
            } else if let Some(existing) = guard.in_flight.get(&key) {
                Action::Wait(existing.rx.clone())
            } else {
                let cached_hint = guard.cache.get(&key).cloned();
                let (tx, rx) = watch::channel(None);
                let run_gen = self.generation.load(Ordering::SeqCst);
                let run_id = self.next_id.fetch_add(1, Ordering::Relaxed);
                guard
                    .in_flight
                    .insert(key.clone(), InFlightEntry { id: run_id, rx });

                Action::Run(tx, cached_hint, run_gen, run_id)
            };

            (action, evicted)
        };

        drop(evicted);

        match action {
            Action::Hit(result) => result,
            Action::Wait(mut rx) => {
                loop {
                    if let Some(result) = rx.borrow().clone() {
                        return result;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                }

                fallback().await
            }
            Action::Run(tx, cached_hint, run_gen, run_id) => {
                let mut in_flight_guard = InFlightGuard {
                    state: &self.state,
                    key: key.clone(),
                    id: run_id,
                    armed: true,
                };

                let (result, next_cached) = leader(cached_hint).await;
                let current_gen = self.generation.load(Ordering::SeqCst);

                let evicted = {
                    let mut guard = self.state.lock();

                    if guard
                        .in_flight
                        .get(&key)
                        .is_some_and(|entry| entry.id == run_id)
                    {
                        guard.in_flight.remove(&key);
                    }

                    in_flight_guard.disarm();

                    if current_gen == run_gen {
                        let mut evicted = Vec::new();

                        if let Some(value) = next_cached {
                            if let Some(old) = guard.cache.insert(key.clone(), value) {
                                evicted.push(old);
                            }

                            touch_order(&mut guard.order, &key);

                            evicted.extend(prune_entries(
                                &mut guard,
                                &is_expired,
                                self.max_entries,
                            ));
                        } else {
                            if let Some(old) = guard.cache.remove(&key) {
                                evicted.push(old);
                            }
                            guard.order.retain(|existing| existing != &key);
                        }

                        evicted
                    } else {
                        Vec::new()
                    }
                };

                drop(evicted);
                let _ = tx.send(Some(result.clone()));

                result
            }
        }
    }
}

fn touch_order<K: Clone + Eq>(order: &mut VecDeque<K>, key: &K) {
    order.retain(|existing| existing != key);
    order.push_back(key.clone());
}

fn prune_entries<K: Clone + Eq + Hash, V, R>(
    state: &mut CacheState<K, V, R>,
    is_expired: &impl Fn(&V) -> bool,
    max_entries: usize,
) -> Vec<V> {
    let mut evicted = Vec::new();

    let expired_keys: Vec<K> = state
        .cache
        .iter()
        .filter(|(_, value)| is_expired(value))
        .map(|(key, _)| key.clone())
        .collect();

    for key in expired_keys {
        if let Some(value) = state.cache.remove(&key) {
            evicted.push(value);
        }
    }

    state.order.retain(|key| state.cache.contains_key(key));

    while state.cache.len() > max_entries {
        let Some(oldest) = state.order.pop_front() else {
            break;
        };
        if let Some(value) = state.cache.remove(&oldest) {
            evicted.push(value);
        }
    }

    evicted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_guard_cleans_up_on_drop_and_preserves_newer_entry() {
        let cache: SingleflightLruCache<String, String, String> = SingleflightLruCache::new(4);
        let key = "repo-key".to_string();

        let (_tx1, rx1) = watch::channel(None);

        cache
            .state
            .lock()
            .in_flight
            .insert(key.clone(), InFlightEntry { id: 1, rx: rx1 });

        {
            let _guard = InFlightGuard {
                state: &cache.state,
                key: key.clone(),
                id: 1,
                armed: true,
            };
        }

        assert!(
            !cache.state.lock().in_flight.contains_key(&key),
            "dropped guard must remove its own in_flight entry"
        );

        let (_tx2, rx2) = watch::channel(None);

        cache
            .state
            .lock()
            .in_flight
            .insert(key.clone(), InFlightEntry { id: 2, rx: rx2 });

        {
            let _stale_guard = InFlightGuard {
                state: &cache.state,
                key: key.clone(),
                id: 1,
                armed: true,
            };
        }

        assert_eq!(
            cache.state.lock().in_flight.get(&key).map(|entry| entry.id),
            Some(2),
            "stale guard must not evict a newer in_flight entry"
        );
    }
}
