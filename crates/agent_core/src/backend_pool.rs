use std::collections::HashMap;
use std::future::pending;
use std::hash::Hash;
use std::mem;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use nmd_base::id::ProviderId;
use nmd_platform::ProcessTracker;
use parking_lot::Mutex;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Sleep, sleep};

use crate::agent_client::BoxFuture;
use crate::error::ChatError;

/// Pool key exposing its owning provider so a `SharedBackendPool` can filter or invalidate
/// servers by provider ID.
pub trait HasProviderId {
    fn provider_id(&self) -> &ProviderId;
}

/// Shared backend server managed by `SharedBackendPool`.
pub trait PooledServer: Send + Sync {
    fn shutdown_pooled(&self) -> BoxFuture<'_, ()>;
}

/// Generic cache of shared multiplexed backend servers keyed by launch/environment config,
/// supporting provider-scoped invalidation and graceful shutdown outside the map lock.
pub struct SharedBackendPool<K, S> {
    servers: Mutex<HashMap<K, Arc<S>>>,
}

impl<K, S> Default for SharedBackendPool<K, S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, S> SharedBackendPool<K, S> {
    pub fn new() -> Self {
        Self {
            servers: Mutex::new(HashMap::new()),
        }
    }

    pub fn acquire_or_insert_with(&self, key: K, create: impl FnOnce(&K) -> Arc<S>) -> Arc<S>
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

    pub fn len(&self) -> usize {
        self.servers.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.servers.lock().is_empty()
    }

    pub fn servers_for_provider(&self, provider_id: &ProviderId) -> Vec<Arc<S>>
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
    pub async fn invalidate(&self, provider_id: Option<&ProviderId>)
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

    pub async fn shutdown(&self)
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

/// Shared primary + child session routing table mapping backend session/thread IDs
/// to multiplexed subscriber IDs.
#[derive(Default)]
pub struct SessionRouteTable {
    primary: HashMap<String, u64>,
    children: HashMap<String, u64>,
}

impl SessionRouteTable {
    pub fn register_primary(&mut self, id: String, subscriber_id: u64) {
        self.primary.insert(id, subscriber_id);
    }

    pub fn unregister_primary(&mut self, id: &str, subscriber_id: u64) {
        if self.primary.get(id) == Some(&subscriber_id) {
            self.primary.remove(id);
        }
    }

    pub fn register_child(&mut self, child_id: String, subscriber_id: u64) {
        self.children.insert(child_id, subscriber_id);
    }

    pub fn unregister_children(&mut self, subscriber_id: u64) {
        self.children.retain(|_, sub| *sub != subscriber_id);
    }

    pub fn resolve(&self, id: &str) -> Option<u64> {
        self.primary
            .get(id)
            .or_else(|| self.children.get(id))
            .copied()
    }

    pub fn resolve_primary(&self, id: &str) -> Option<u64> {
        self.primary.get(id).copied()
    }

    pub fn remove_subscriber(&mut self, subscriber_id: u64) {
        self.primary.retain(|_, sub| *sub != subscriber_id);
        self.children.retain(|_, sub| *sub != subscriber_id);
    }

    pub fn clear(&mut self) {
        self.primary.clear();
        self.children.clear();
    }

    pub fn sender_for<'a, M>(
        &self,
        subscribers: &'a SubscriberSenders<M>,
        id: &str,
    ) -> Option<&'a mpsc::UnboundedSender<M>> {
        self.resolve(id).and_then(|sub| subscribers.get(&sub))
    }

    pub fn primary_sender_for<'a, M>(
        &self,
        subscribers: &'a SubscriberSenders<M>,
        id: &str,
    ) -> Option<&'a mpsc::UnboundedSender<M>> {
        self.resolve_primary(id)
            .and_then(|sub| subscribers.get(&sub))
    }
}

/// Active subscriber channels owned by [`MultiplexedBackendHost`].
pub type SubscriberSenders<M> = HashMap<u64, mpsc::UnboundedSender<M>>;

/// Broadcasts a freshly constructed message to every attached subscriber.
pub fn broadcast_subscribers<M>(
    subscribers: &SubscriberSenders<M>,
    mut make_msg: impl FnMut() -> M,
) {
    for tx in subscribers.values() {
        let _ = tx.send(make_msg());
    }
}

/// Outcome of connecting and handshaking a shared multiplexed backend process.
pub enum BootstrapOutcome<Running, Ready> {
    /// Backend process is live and ready to multiplex requests and events.
    Running { running: Running, ready: Ready },
    /// Handshake returned a non-running state (such as auth required) after tearing down
    /// temporary startup resources.
    NotStarted(Ready),
}

pub type BootstrapResult<Running, Ready> = Result<BootstrapOutcome<Running, Ready>, ChatError>;

pub type BootstrapFuture<Running, Ready> = BoxFuture<'static, BootstrapResult<Running, Ready>>;

/// Action requested by a protocol after handling one incoming backend event.
pub enum ProtocolEventOutcome {
    Continue { snapshot_dirty: bool },
    Closed { reason: String },
}

/// Cloneable sender letting protocol handlers dispatch follow-up route updates back to the actor.
pub struct RouteDispatcher<P: MultiplexedProtocol> {
    cmd_tx: mpsc::UnboundedSender<HostCommand<P>>,
}

impl<P: MultiplexedProtocol> Clone for RouteDispatcher<P> {
    fn clone(&self) -> Self {
        Self {
            cmd_tx: self.cmd_tx.clone(),
        }
    }
}

impl<P: MultiplexedProtocol> RouteDispatcher<P> {
    pub fn send(&self, cmd: P::RouteCmd) {
        let _ = self.cmd_tx.send(HostCommand::Route(cmd));
    }
}

/// Protocol specialization plugged into the single-owner [`MultiplexedBackendHost`] Tokio actor.
pub trait MultiplexedProtocol: Send + Sync + Sized + 'static {
    type Config: Clone + Send + Sync + 'static;

    type Running: Send + 'static;

    type Ready: Clone + Send + Sync + 'static;

    type Message: Send + 'static;

    type RouteCmd: Send + 'static;

    type Routes: Default + Send + 'static;

    type Event: Send + 'static;

    type Snapshot: Clone + Default + Send + Sync + 'static;

    const SHUTDOWN_MESSAGE: &'static str;

    fn idle_shutdown(config: &Self::Config) -> Duration;

    fn make_closed_message(reason: String) -> Self::Message;

    fn bootstrap(&self, config: Self::Config) -> BootstrapFuture<Self::Running, Self::Ready>;

    fn is_running_alive(running: &Self::Running) -> bool;

    fn process_tracker(running: &Self::Running) -> Option<ProcessTracker>;

    fn build_snapshot(
        running: Option<&Self::Running>,
        ready: Option<&Self::Ready>,
        routes: &Self::Routes,
    ) -> Self::Snapshot;

    fn next_event<'a>(running: &'a mut Self::Running) -> BoxFuture<'a, Option<Self::Event>>;

    fn handle_event(
        running: &mut Self::Running,
        ready: &mut Self::Ready,
        routes: &mut Self::Routes,
        subscribers: &SubscriberSenders<Self::Message>,
        event: Self::Event,
        dispatcher: &RouteDispatcher<Self>,
    ) -> ProtocolEventOutcome;

    /// Applies a route/control mutation on the actor thread, returning `true` when the published
    /// lock-free snapshot must refresh.
    fn handle_route_cmd(
        running: Option<&mut Self::Running>,
        ready: Option<&mut Self::Ready>,
        routes: &mut Self::Routes,
        subscribers: &SubscriberSenders<Self::Message>,
        cmd: Self::RouteCmd,
    ) -> bool;

    fn on_subscriber_detached(routes: &mut Self::Routes, subscriber_id: u64);

    fn clear_routes_on_teardown(routes: &mut Self::Routes, clear_caches: bool);

    fn teardown(running: Self::Running) -> BoxFuture<'static, ()>;
}

/// Lock-free state snapshot published by [`MultiplexedBackendHost`] over `tokio::sync::watch`.
#[derive(Clone)]
pub struct HostSnapshot<S> {
    pub is_running: bool,
    pub is_disposed: bool,
    pub process_tracker: Option<ProcessTracker>,
    pub protocol: S,
}

impl<S: Default> Default for HostSnapshot<S> {
    fn default() -> Self {
        Self {
            is_running: false,
            is_disposed: false,
            process_tracker: None,
            protocol: S::default(),
        }
    }
}

enum HostCommand<P: MultiplexedProtocol> {
    Attach {
        subscriber_id: u64,
        tx: mpsc::UnboundedSender<P::Message>,
    },
    Detach {
        subscriber_id: u64,
    },
    Route(P::RouteCmd),
    EnsureReady {
        reply: oneshot::Sender<Result<P::Ready, ChatError>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

enum ActorPhase<P: MultiplexedProtocol> {
    Idle,
    Starting {
        waiters: Vec<oneshot::Sender<Result<P::Ready, ChatError>>>,
        boot_rx: oneshot::Receiver<BootstrapResult<P::Running, P::Ready>>,
        detached_while_starting: bool,
    },
    Running {
        running: P::Running,
        ready: P::Ready,
    },
    Disposed,
}

/// Single-owner Tokio actor managing one shared multiplexed backend server: cold-start
/// deduplication, subscriber lifecycle, idle teardown, event routing, and lock-free `watch`
/// snapshots.
pub struct MultiplexedBackendHost<P: MultiplexedProtocol> {
    cmd_tx: mpsc::UnboundedSender<HostCommand<P>>,
    status_rx: watch::Receiver<HostSnapshot<P::Snapshot>>,
    next_subscriber_id: AtomicU64,
    subscriber_count: Arc<AtomicUsize>,
    pending_actor: Mutex<Option<BoxFuture<'static, ()>>>,
}

impl<P: MultiplexedProtocol> MultiplexedBackendHost<P> {
    pub fn new(protocol: Arc<P>, config: P::Config) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (status_tx, status_rx) = watch::channel(HostSnapshot::<P::Snapshot>::default());
        let subscriber_count = Arc::new(AtomicUsize::new(0));
        let actor_cmd_tx = cmd_tx.clone();
        let actor_sub_count = Arc::clone(&subscriber_count);

        let actor_fut: BoxFuture<'static, ()> = Box::pin(run_host_actor(
            protocol,
            config,
            actor_cmd_tx,
            cmd_rx,
            status_tx,
            actor_sub_count,
        ));

        let pending_actor = if let Ok(handle) = TokioHandle::try_current() {
            handle.spawn(actor_fut);
            Mutex::new(None)
        } else {
            Mutex::new(Some(actor_fut))
        };

        Self {
            cmd_tx,
            status_rx,
            next_subscriber_id: AtomicU64::new(1),
            subscriber_count,
            pending_actor,
        }
    }

    fn ensure_actor_started(&self) {
        if let Some(actor_fut) = self.pending_actor.lock().take() {
            tokio::spawn(actor_fut);
        }
    }

    pub fn active_subscriber_count(&self) -> usize {
        self.subscriber_count.load(Ordering::Acquire)
    }

    pub fn is_running(&self) -> bool {
        self.status_rx.borrow().is_running
    }

    pub fn is_disposed(&self) -> bool {
        self.status_rx.borrow().is_disposed
    }

    pub fn process_tracker(&self) -> Option<ProcessTracker> {
        self.status_rx.borrow().process_tracker.clone()
    }

    pub fn read_snapshot<R>(&self, f: impl FnOnce(&P::Snapshot) -> R) -> R {
        let guard = self.status_rx.borrow();
        f(&guard.protocol)
    }

    pub fn attach_subscriber(&self) -> (u64, mpsc::UnboundedReceiver<P::Message>) {
        if self.status_rx.borrow().is_disposed {
            let id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
            let (_tx, rx) = mpsc::unbounded_channel();
            return (id, rx);
        }

        let id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        self.subscriber_count.fetch_add(1, Ordering::AcqRel);
        let _ = self.cmd_tx.send(HostCommand::Attach {
            subscriber_id: id,
            tx,
        });

        (id, rx)
    }

    pub fn detach_subscriber(&self, subscriber_id: u64) {
        let _ = self
            .subscriber_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                Some(count.saturating_sub(1))
            });
        let _ = self.cmd_tx.send(HostCommand::Detach { subscriber_id });
    }

    pub fn send_route(&self, cmd: P::RouteCmd) {
        let _ = self.cmd_tx.send(HostCommand::Route(cmd));
    }

    pub async fn ensure_ready(&self) -> Result<P::Ready, ChatError> {
        self.ensure_actor_started();
        let (reply_tx, reply_rx) = oneshot::channel();

        if self
            .cmd_tx
            .send(HostCommand::EnsureReady { reply: reply_tx })
            .is_err()
        {
            return Err(ChatError::not_ready(P::SHUTDOWN_MESSAGE));
        }

        reply_rx
            .await
            .unwrap_or_else(|_| Err(ChatError::not_ready(P::SHUTDOWN_MESSAGE)))
    }

    pub async fn shutdown(&self) {
        self.ensure_actor_started();
        let (reply_tx, reply_rx) = oneshot::channel();

        if self
            .cmd_tx
            .send(HostCommand::Shutdown { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}

async fn run_host_actor<P: MultiplexedProtocol>(
    protocol: Arc<P>,
    config: P::Config,
    cmd_tx: mpsc::UnboundedSender<HostCommand<P>>,
    mut cmd_rx: mpsc::UnboundedReceiver<HostCommand<P>>,
    status_tx: watch::Sender<HostSnapshot<P::Snapshot>>,
    subscriber_count: Arc<AtomicUsize>,
) {
    let idle_duration = P::idle_shutdown(&config);
    let dispatcher = RouteDispatcher { cmd_tx };
    let mut phase: ActorPhase<P> = ActorPhase::Idle;
    let mut subscribers: SubscriberSenders<P::Message> = HashMap::new();
    let mut routes = P::Routes::default();
    let mut idle_timer: Option<Pin<Box<Sleep>>> = None;

    let publish_snapshot =
        |phase: &ActorPhase<P>,
         routes: &P::Routes,
         status_tx: &watch::Sender<HostSnapshot<P::Snapshot>>| {
            let (is_running, is_disposed, process_tracker, proto_snapshot) = match phase {
                ActorPhase::Running { running, ready } => (
                    P::is_running_alive(running),
                    false,
                    P::process_tracker(running),
                    P::build_snapshot(Some(running), Some(ready), routes),
                ),
                ActorPhase::Disposed => (false, true, None, P::build_snapshot(None, None, routes)),
                ActorPhase::Idle | ActorPhase::Starting { .. } => {
                    (false, false, None, P::build_snapshot(None, None, routes))
                }
            };

            let _ = status_tx.send(HostSnapshot {
                is_running,
                is_disposed,
                process_tracker,
                protocol: proto_snapshot,
            });
        };

    loop {
        tokio::select! {
            biased;

            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    if let ActorPhase::Running { running, .. } = mem::replace(&mut phase, ActorPhase::Disposed) {
                        P::teardown(running).await;
                    }
                    break;
                };

                match cmd {
                    HostCommand::Attach { subscriber_id, tx } => {
                        if matches!(phase, ActorPhase::Disposed) {
                            subscriber_count.store(0, Ordering::Release);
                            let _ = tx.send(P::make_closed_message(P::SHUTDOWN_MESSAGE.to_string()));
                            continue;
                        }

                        idle_timer = None;
                        subscribers.insert(subscriber_id, tx);
                        subscriber_count.store(subscribers.len(), Ordering::Release);
                    }
                    HostCommand::Detach { subscriber_id } => {
                        subscribers.remove(&subscriber_id);
                        subscriber_count.store(subscribers.len(), Ordering::Release);
                        P::on_subscriber_detached(&mut routes, subscriber_id);

                        if subscribers.is_empty() {
                            match &mut phase {
                                ActorPhase::Running { .. } => {
                                    idle_timer = Some(Box::pin(sleep(idle_duration)));
                                }
                                ActorPhase::Starting { detached_while_starting, .. } => {
                                    *detached_while_starting = true;
                                }
                                ActorPhase::Idle | ActorPhase::Disposed => {}
                            }
                        }
                    }
                    HostCommand::Route(route_cmd) => {
                        let dirty = match &mut phase {
                            ActorPhase::Running { running, ready } => P::handle_route_cmd(
                                Some(running),
                                Some(ready),
                                &mut routes,
                                &subscribers,
                                route_cmd,
                            ),
                            ActorPhase::Idle | ActorPhase::Starting { .. } => P::handle_route_cmd(
                                None,
                                None,
                                &mut routes,
                                &subscribers,
                                route_cmd,
                            ),
                            ActorPhase::Disposed => false,
                        };

                        if dirty {
                            publish_snapshot(&phase, &routes, &status_tx);
                        }
                    }
                    HostCommand::EnsureReady { reply } => {
                        match &mut phase {
                            ActorPhase::Disposed => {
                                let _ = reply.send(Err(ChatError::not_ready(P::SHUTDOWN_MESSAGE)));
                            }
                            ActorPhase::Running { running, ready } if P::is_running_alive(running) => {
                                idle_timer = None;
                                let _ = reply.send(Ok(ready.clone()));
                            }
                            ActorPhase::Starting { waiters, .. } => {
                                waiters.push(reply);
                            }
                            ActorPhase::Idle | ActorPhase::Running { .. } => {
                                idle_timer = None;

                                if let ActorPhase::Running { running, .. } =
                                    mem::replace(&mut phase, ActorPhase::Idle)
                                {
                                    P::clear_routes_on_teardown(&mut routes, false);
                                    publish_snapshot(&phase, &routes, &status_tx);
                                    P::teardown(running).await;
                                }

                                let (boot_tx, boot_rx) = oneshot::channel();
                                let proto = Arc::clone(&protocol);
                                let cfg = config.clone();

                                tokio::spawn(async move {
                                    let outcome = proto.bootstrap(cfg).await;

                                    if let Err(Ok(BootstrapOutcome::Running { running, .. })) =
                                        boot_tx.send(outcome)
                                    {
                                        // Actor already shut down before bootstrap completed;
                                        // tear down the newly started process immediately.
                                        P::teardown(running).await;
                                    }
                                });

                                phase = ActorPhase::Starting {
                                    waiters: vec![reply],
                                    boot_rx,
                                    detached_while_starting: false,
                                };
                            }
                        }
                    }
                    HostCommand::Shutdown { reply } => {
                        idle_timer = None;
                        let prev = mem::replace(&mut phase, ActorPhase::Disposed);
                        P::clear_routes_on_teardown(&mut routes, true);

                        broadcast_subscribers(&subscribers, || {
                            P::make_closed_message(P::SHUTDOWN_MESSAGE.to_string())
                        });
                        subscribers.clear();

                        subscriber_count.store(0, Ordering::Release);
                        publish_snapshot(&phase, &routes, &status_tx);

                        match prev {
                            ActorPhase::Running { running, .. } => {
                                P::teardown(running).await;
                            }
                            ActorPhase::Starting { waiters, boot_rx, .. } => {
                                for waiter in waiters {
                                    let _ = waiter
                                        .send(Err(ChatError::not_ready(P::SHUTDOWN_MESSAGE)));
                                }
                                // Drop `boot_rx` so the in-flight bootstrap task tears down its
                                // process cleanly when `boot_tx.send(...)` returns `Err`.
                                drop(boot_rx);
                            }
                            ActorPhase::Idle | ActorPhase::Disposed => {}
                        }

                        let _ = reply.send(());
                    }
                }
            }

            activity = poll_phase_activity::<P>(&mut phase), if !matches!(phase, ActorPhase::Idle | ActorPhase::Disposed) => {
                match activity {
                    PhaseActivity::BootstrapFinished(boot_res) => {
                        let ActorPhase::Starting {
                            waiters,
                            detached_while_starting,
                            ..
                        } = mem::replace(&mut phase, ActorPhase::Idle)
                        else {
                            continue;
                        };

                        match boot_res {
                            Ok(Ok(BootstrapOutcome::Running { running, ready })) => {
                                phase = ActorPhase::Running {
                                    running,
                                    ready: ready.clone(),
                                };
                                publish_snapshot(&phase, &routes, &status_tx);

                                for waiter in waiters {
                                    let _ = waiter.send(Ok(ready.clone()));
                                }

                                if subscribers.is_empty() && detached_while_starting {
                                    idle_timer = Some(Box::pin(sleep(idle_duration)));
                                }
                            }
                            Ok(Ok(BootstrapOutcome::NotStarted(ready))) => {
                                publish_snapshot(&phase, &routes, &status_tx);
                                for waiter in waiters {
                                    let _ = waiter.send(Ok(ready.clone()));
                                }
                            }
                            Ok(Err(err)) => {
                                publish_snapshot(&phase, &routes, &status_tx);
                                let code = err.code();
                                let msg = err.user_message();
                                let mut first_err = Some(err);

                                for waiter in waiters {
                                    let reply_err = first_err
                                        .take()
                                        .unwrap_or_else(|| ChatError::domain(code, msg.clone()));
                                    let _ = waiter.send(Err(reply_err));
                                }
                            }
                            Err(_) => {
                                publish_snapshot(&phase, &routes, &status_tx);

                                for waiter in waiters {
                                    let _ = waiter.send(Err(ChatError::internal(
                                        "Shared backend bootstrap task exited unexpectedly",
                                    )));
                                }
                            }
                        }
                    }
                    PhaseActivity::Event(maybe_event) => {
                        let closed_reason = match maybe_event {
                            Some(event) => {
                                if let ActorPhase::Running { running, ready } = &mut phase {
                                    match P::handle_event(
                                        running,
                                        ready,
                                        &mut routes,
                                        &subscribers,
                                        event,
                                        &dispatcher,
                                    ) {
                                        ProtocolEventOutcome::Continue { snapshot_dirty } => {
                                            if snapshot_dirty {
                                                publish_snapshot(&phase, &routes, &status_tx);
                                            }
                                            None
                                        }
                                        ProtocolEventOutcome::Closed { reason } => Some(reason),
                                    }
                                } else {
                                    None
                                }
                            }
                            None => Some("Shared backend stream closed".to_string()),
                        };

                        if let Some(reason) = closed_reason {
                            idle_timer = None;

                            if let ActorPhase::Running { running, .. } =
                                mem::replace(&mut phase, ActorPhase::Idle)
                            {
                                P::clear_routes_on_teardown(&mut routes, false);
                                publish_snapshot(&phase, &routes, &status_tx);
                                P::teardown(running).await;

                                broadcast_subscribers(&subscribers, || {
                                    P::make_closed_message(reason.clone())
                                });
                            }
                        }
                    }
                }
            }

            _ = poll_idle_timer(&mut idle_timer), if idle_timer.is_some() => {
                idle_timer = None;

                if subscribers.is_empty()
                    && matches!(phase, ActorPhase::Running { .. })
                    && let ActorPhase::Running { running, .. } =
                        mem::replace(&mut phase, ActorPhase::Idle)
                {
                    P::clear_routes_on_teardown(&mut routes, true);
                    publish_snapshot(&phase, &routes, &status_tx);
                    P::teardown(running).await;
                }
            }
        }
    }
}

enum PhaseActivity<P: MultiplexedProtocol> {
    BootstrapFinished(Result<BootstrapResult<P::Running, P::Ready>, oneshot::error::RecvError>),
    Event(Option<P::Event>),
}

async fn poll_phase_activity<P: MultiplexedProtocol>(
    phase: &mut ActorPhase<P>,
) -> PhaseActivity<P> {
    match phase {
        ActorPhase::Starting { boot_rx, .. } => PhaseActivity::BootstrapFinished(boot_rx.await),
        ActorPhase::Running { running, .. } => PhaseActivity::Event(P::next_event(running).await),
        ActorPhase::Idle | ActorPhase::Disposed => pending().await,
    }
}

async fn poll_idle_timer(timer: &mut Option<Pin<Box<Sleep>>>) {
    match timer.as_mut() {
        Some(sleep_fut) => sleep_fut.as_mut().await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::Notify;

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

    struct FakeProtocol {
        boot_calls: AtomicUsize,
        teardown_calls: Arc<AtomicUsize>,
        boot_entered: Arc<Notify>,
        boot_release: Arc<Notify>,
    }

    struct FakeRunning {
        teardown_calls: Arc<AtomicUsize>,
        rx: mpsc::UnboundedReceiver<String>,
        _tx: mpsc::UnboundedSender<String>,
    }

    impl MultiplexedProtocol for FakeProtocol {
        type Config = Duration;

        type Running = FakeRunning;

        type Ready = usize;

        type Message = String;

        type RouteCmd = ();

        type Routes = ();

        type Event = String;

        type Snapshot = ();

        const SHUTDOWN_MESSAGE: &'static str = "fake shutdown";

        fn idle_shutdown(config: &Self::Config) -> Duration {
            *config
        }

        fn make_closed_message(reason: String) -> Self::Message {
            reason
        }

        fn bootstrap(
            &self,
            _config: Self::Config,
        ) -> BoxFuture<'static, Result<BootstrapOutcome<Self::Running, Self::Ready>, ChatError>>
        {
            let count = self.boot_calls.fetch_add(1, Ordering::AcqRel) + 1;
            let entered = Arc::clone(&self.boot_entered);
            let release = Arc::clone(&self.boot_release);
            let teardown_calls = Arc::clone(&self.teardown_calls);

            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                let (tx, rx) = mpsc::unbounded_channel();

                Ok(BootstrapOutcome::Running {
                    running: FakeRunning {
                        teardown_calls,
                        rx,
                        _tx: tx,
                    },
                    ready: count,
                })
            })
        }

        fn is_running_alive(_running: &Self::Running) -> bool {
            true
        }

        fn process_tracker(_running: &Self::Running) -> Option<ProcessTracker> {
            None
        }

        fn build_snapshot(
            _running: Option<&Self::Running>,
            _ready: Option<&Self::Ready>,
            _routes: &Self::Routes,
        ) -> Self::Snapshot {
        }

        fn next_event<'a>(running: &'a mut Self::Running) -> BoxFuture<'a, Option<Self::Event>> {
            Box::pin(running.rx.recv())
        }

        fn handle_event(
            _running: &mut Self::Running,
            _ready: &mut Self::Ready,
            _routes: &mut Self::Routes,
            _subscribers: &SubscriberSenders<Self::Message>,
            _event: Self::Event,
            _dispatcher: &RouteDispatcher<Self>,
        ) -> ProtocolEventOutcome {
            ProtocolEventOutcome::Continue {
                snapshot_dirty: false,
            }
        }

        fn handle_route_cmd(
            _running: Option<&mut Self::Running>,
            _ready: Option<&mut Self::Ready>,
            _routes: &mut Self::Routes,
            _subscribers: &SubscriberSenders<Self::Message>,
            _cmd: Self::RouteCmd,
        ) -> bool {
            false
        }

        fn on_subscriber_detached(_routes: &mut Self::Routes, _subscriber_id: u64) {}

        fn clear_routes_on_teardown(_routes: &mut Self::Routes, _clear_caches: bool) {}

        fn teardown(running: Self::Running) -> BoxFuture<'static, ()> {
            running.teardown_calls.fetch_add(1, Ordering::AcqRel);
            Box::pin(async {})
        }
    }

    #[tokio::test]
    async fn multiplexed_host_dedups_startup_tears_down_on_idle_and_aborts_mid_boot_shutdown() {
        let teardown_calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let proto = Arc::new(FakeProtocol {
            boot_calls: AtomicUsize::new(0),
            teardown_calls: Arc::clone(&teardown_calls),
            boot_entered: Arc::clone(&entered),
            boot_release: Arc::clone(&release),
        });

        let host = Arc::new(MultiplexedBackendHost::new(
            Arc::clone(&proto),
            Duration::from_millis(25),
        ));

        let (sub_id, _rx) = host.attach_subscriber();
        assert_eq!(host.active_subscriber_count(), 1);

        let h1 = Arc::clone(&host);
        let h2 = Arc::clone(&host);
        let t1 = tokio::spawn(async move { h1.ensure_ready().await });
        let t2 = tokio::spawn(async move { h2.ensure_ready().await });
        entered.notified().await;
        release.notify_one();

        assert_eq!(t1.await.unwrap().unwrap(), 1);
        assert_eq!(t2.await.unwrap().unwrap(), 1);
        assert_eq!(proto.boot_calls.load(Ordering::Acquire), 1);
        assert!(host.is_running());

        // Detaching the last subscriber triggers idle teardown cleanly.
        host.detach_subscriber(sub_id);
        assert_eq!(host.active_subscriber_count(), 0);
        sleep(Duration::from_millis(80)).await;
        assert!(!host.is_running());
        assert_eq!(teardown_calls.load(Ordering::Acquire), 1);

        // Shutting down mid-bootstrap fails the waiter and tears down the late process.
        let h3 = Arc::clone(&host);
        let t3 = tokio::spawn(async move { h3.ensure_ready().await });
        entered.notified().await;
        host.shutdown().await;
        assert!(host.is_disposed());
        release.notify_one();
        assert!(t3.await.unwrap().is_err());
        sleep(Duration::from_millis(20)).await;
        assert_eq!(teardown_calls.load(Ordering::Acquire), 2);
    }

    #[test]
    fn route_table_and_broadcast_deliver_to_primary_child_and_all_subscribers() {
        let mut subs: SubscriberSenders<String> = HashMap::new();
        let mut routes = SessionRouteTable::default();
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();

        subs.insert(1, tx1);
        subs.insert(2, tx2);

        routes.register_primary("main-1".to_string(), 1);
        routes.register_child("child-1".to_string(), 1);

        let _ = routes
            .sender_for(&subs, "child-1")
            .expect("child sender")
            .send("to-child".to_string());
        assert_eq!(rx1.try_recv().as_deref(), Ok("to-child"));

        assert!(routes.primary_sender_for(&subs, "child-1").is_none());
        let _ = routes
            .primary_sender_for(&subs, "main-1")
            .expect("primary sender")
            .send("to-main".to_string());
        assert_eq!(rx1.try_recv().as_deref(), Ok("to-main"));

        broadcast_subscribers(&subs, || "all".to_string());
        assert_eq!(rx1.try_recv().as_deref(), Ok("all"));
        assert_eq!(rx2.try_recv().as_deref(), Ok("all"));
    }
}
