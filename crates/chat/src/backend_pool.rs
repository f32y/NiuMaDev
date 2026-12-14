use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use nmd_protocol::id::ProviderId;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::agent_client::BoxFuture;

/// Pool key exposing its owning provider so a `SharedBackendPool` can filter or invalidate
/// servers by provider ID.
pub(crate) trait HasProviderId {
    fn provider_id(&self) -> &ProviderId;
}

/// Shared backend server managed by `SharedBackendPool`.
pub(crate) trait PooledServer: Send + Sync {
    fn shutdown_pooled(&self) -> BoxFuture<'_, ()>;
}

/// Generic cache of shared multiplexed backend servers keyed by launch/environment config,
/// supporting provider-scoped invalidation and graceful shutdown outside the map lock.
pub(crate) struct SharedBackendPool<K, S> {
    servers: Mutex<HashMap<K, Arc<S>>>,
}

impl<K, S> Default for SharedBackendPool<K, S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, S> SharedBackendPool<K, S> {
    pub(crate) fn new() -> Self {
        Self {
            servers: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn acquire_or_insert_with(&self, key: K, create: impl FnOnce(&K) -> Arc<S>) -> Arc<S>
    where
        K: Eq + Hash,
    {
        let mut guard = self.servers.lock();

        if let Some(existing) = guard.get(&key) {
            return Arc::clone(existing);
        }

        let server = create(&key);

        guard.insert(key, Arc::clone(&server));

        server
    }

    pub(crate) fn len(&self) -> usize {
        self.servers.lock().len()
    }

    pub(crate) fn servers_for_provider(&self, provider_id: &ProviderId) -> Vec<Arc<S>>
    where
        K: HasProviderId,
    {
        self.servers
            .lock()
            .iter()
            .filter(|(key, _)| key.provider_id() == provider_id)
            .map(|(_, server)| Arc::clone(server))
            .collect()
    }

    /// Removes and shuts down pooled servers matching `provider_id` (or all servers when `None`).
    pub(crate) async fn invalidate(&self, provider_id: Option<&ProviderId>)
    where
        K: Eq + Hash + Clone + HasProviderId,
        S: PooledServer,
    {
        let removed: Vec<Arc<S>> = {
            let mut guard = self.servers.lock();

            let keys: Vec<K> = guard
                .keys()
                .filter(|key| provider_id.is_none_or(|target| key.provider_id() == target))
                .cloned()
                .collect();

            keys.into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect()
        };

        for server in removed {
            server.shutdown_pooled().await;
        }
    }

    pub(crate) async fn shutdown(&self)
    where
        S: PooledServer,
    {
        let servers: Vec<Arc<S>> = self
            .servers
            .lock()
            .drain()
            .map(|(_, server)| server)
            .collect();

        for server in servers {
            server.shutdown_pooled().await;
        }
    }
}

/// Shared subscriber map, disposal flag, and generation-guarded idle teardown timer embedded
/// inside multiplexed backend servers (such as Codex and DSH).
pub(crate) struct SubscriberLifecycle<M> {
    subscribers: HashMap<u64, mpsc::UnboundedSender<M>>,
    idle_generation: u64,
    idle_task: Option<JoinHandle<()>>,
    disposed: bool,
}

impl<M> Default for SubscriberLifecycle<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M> SubscriberLifecycle<M> {
    pub(crate) fn new() -> Self {
        Self {
            subscribers: HashMap::new(),
            idle_generation: 0,
            idle_task: None,
            disposed: false,
        }
    }

    pub(crate) fn subscriber_count(&self) -> usize {
        self.subscribers.len()
    }

    pub(crate) fn is_disposed(&self) -> bool {
        self.disposed
    }

    pub(crate) fn contains(&self, subscriber_id: u64) -> bool {
        self.subscribers.contains_key(&subscriber_id)
    }

    pub(crate) fn sender(&self, subscriber_id: u64) -> Option<mpsc::UnboundedSender<M>> {
        self.subscribers.get(&subscriber_id).cloned()
    }

    pub(crate) fn senders_snapshot(&self) -> Vec<mpsc::UnboundedSender<M>> {
        self.subscribers.values().cloned().collect()
    }

    pub(crate) fn attach(&mut self, subscriber_id: u64, tx: mpsc::UnboundedSender<M>) {
        self.idle_generation = self.idle_generation.saturating_add(1);

        if let Some(timer) = self.idle_task.take() {
            timer.abort();
        }

        self.subscribers.insert(subscriber_id, tx);
    }

    /// Removes `subscriber_id` and returns the idle generation to schedule when no subscribers
    /// remain on a live, non-disposed backend.
    pub(crate) fn detach(&mut self, subscriber_id: u64, backend_live: bool) -> Option<u64> {
        self.subscribers.remove(&subscriber_id);

        if self.subscribers.is_empty() && backend_live && !self.disposed {
            self.idle_generation = self.idle_generation.saturating_add(1);

            Some(self.idle_generation)
        } else {
            None
        }
    }

    /// Stores a newly spawned idle teardown timer, aborting it immediately if a subscriber
    /// re-attached or the server was disposed before the timer handle could be registered.
    pub(crate) fn install_idle_task(&mut self, expected_gen: u64, handle: JoinHandle<()>) {
        if self.disposed || self.idle_generation != expected_gen {
            handle.abort();

            return;
        }

        if let Some(old) = self.idle_task.replace(handle) {
            old.abort();
        }
    }

    /// Checks whether an idle teardown fired for `expected_gen` is still valid, clearing the
    /// tracked timer slot before the caller detaches backend resources.
    pub(crate) fn begin_idle_teardown(&mut self, expected_gen: u64) -> bool {
        if self.disposed || !self.subscribers.is_empty() || self.idle_generation != expected_gen {
            return false;
        }

        self.idle_task = None;

        true
    }

    /// Marks the server disposed, notifies and drains all subscribers, and returns any pending
    /// idle timer so the caller can abort it outside the lock.
    pub(crate) fn dispose_and_notify(
        &mut self,
        mut make_closed: impl FnMut() -> M,
    ) -> Option<JoinHandle<()>> {
        self.disposed = true;

        for (_, tx) in self.subscribers.drain() {
            let _ = tx.send(make_closed());
        }

        self.idle_task.take()
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct TestKey {
        provider_id: ProviderId,
        slot: u32,
    }

    impl HasProviderId for TestKey {
        fn provider_id(&self) -> &ProviderId {
            &self.provider_id
        }
    }

    struct DummyServer {
        shutdown_calls: AtomicUsize,
    }

    impl DummyServer {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                shutdown_calls: AtomicUsize::new(0),
            })
        }
    }

    impl PooledServer for DummyServer {
        fn shutdown_pooled(&self) -> BoxFuture<'_, ()> {
            self.shutdown_calls.fetch_add(1, Ordering::AcqRel);

            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn shared_backend_pool_deduplicates_invalidates_by_provider_and_shuts_down() {
        let pool = SharedBackendPool::<TestKey, DummyServer>::new();

        let key_a1 = TestKey {
            provider_id: ProviderId::from("prov-a"),
            slot: 1,
        };

        let key_a2 = TestKey {
            provider_id: ProviderId::from("prov-a"),
            slot: 2,
        };

        let key_b1 = TestKey {
            provider_id: ProviderId::from("prov-b"),
            slot: 1,
        };

        let srv_a1 = pool.acquire_or_insert_with(key_a1.clone(), |_| DummyServer::new());
        let srv_a1_again = pool.acquire_or_insert_with(key_a1, |_| DummyServer::new());

        assert!(Arc::ptr_eq(&srv_a1, &srv_a1_again));

        let srv_a2 = pool.acquire_or_insert_with(key_a2, |_| DummyServer::new());
        let srv_b1 = pool.acquire_or_insert_with(key_b1, |_| DummyServer::new());

        assert_eq!(pool.len(), 3);
        assert_eq!(
            pool.servers_for_provider(&ProviderId::from("prov-a")).len(),
            2
        );

        pool.invalidate(Some(&ProviderId::from("prov-a"))).await;

        assert_eq!(pool.len(), 1);
        assert_eq!(srv_a1.shutdown_calls.load(Ordering::Acquire), 1);
        assert_eq!(srv_a2.shutdown_calls.load(Ordering::Acquire), 1);
        assert_eq!(srv_b1.shutdown_calls.load(Ordering::Acquire), 0);

        pool.shutdown().await;

        assert_eq!(pool.len(), 0);
        assert_eq!(srv_b1.shutdown_calls.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn subscriber_lifecycle_aborts_stale_idle_task_after_reattach_or_dispose() {
        let mut lifecycle = SubscriberLifecycle::<&'static str>::new();

        let (tx1, _rx1) = mpsc::unbounded_channel();

        lifecycle.attach(1, tx1);

        let idle_gen = lifecycle.detach(1, true).expect("should schedule idle");

        // Re-attach before the spawned idle task is installed: install must abort it immediately.
        let (tx2, mut rx2) = mpsc::unbounded_channel();

        lifecycle.attach(2, tx2);

        let stale_handle = tokio::spawn(pending::<()>());

        lifecycle.install_idle_task(idle_gen, stale_handle);

        assert!(!lifecycle.begin_idle_teardown(idle_gen));

        let pending_timer = lifecycle.dispose_and_notify(|| "closed");

        assert!(pending_timer.is_none());
        assert!(lifecycle.is_disposed());
        assert_eq!(rx2.try_recv().ok(), Some("closed"));
    }
}
