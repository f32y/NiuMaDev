//! Desktop v3 remote host service coordinating LAN WS, mDNS, Relay, pairing, push, and RPCs.

pub(crate) use self::rpc::RpcSessionState;

pub(crate) mod resume;

mod compaction;
mod config;
mod projections;
mod rpc;
mod session;
mod transport;

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use nmd_base::id::{BotId, ChatId, DeviceId};
use nmd_base::now_ms;
use nmd_bot::{AutomationSchedulerService, BotRuntimeService};
use nmd_chat::host_events::HostEvent;
use nmd_chat::runtime::ChatRuntime;
use nmd_protocol::workspace::ChatType;
use nmd_remote_core::DeviceKey;
use nmd_remote_core::protocol::{
    RemoteBotSummary, RemoteCommand, RemoteConnectionPath, RemoteControlMessage,
    RemoteDevicePlatform, RemoteError, RemoteErrorCode, RemoteEvent, RemoteRelayHint,
    RemoteRelayStatus, RemoteResponseResult,
};
use nmd_remote_core::transport_policy::RPC_TIMEOUT_MS;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc, oneshot, watch};
use tokio::time::{sleep, timeout};

use self::config::load_or_create_host_identity;
use self::resume::{ParkedSession, SessionEventSink};
use crate::discovery::LanAnnouncer;
use crate::error::RemoteTransportError;
use crate::lan::{IncomingLanSocket, LanWebSocketServer};
use crate::lan_wt::{IncomingWebTransportStream, LanWebTransportServer};
use crate::pairing::PairingSessionManager;
use crate::push_sender::PushDispatcher;
use crate::relay_host::{IncomingRelaySocket, RelayHostClient, RelayRuntimeStatus};
use crate::ws_channel::{EncryptedChannel, HostSocket};

const HOST_PRIVKEY_AAD: &[u8] = b"remote:host_private_key";
pub(crate) const RELAY_ACCESS_KEY_AAD: &[u8] = b"remote:relay_access_key";
const RELAY_HOST_TOKEN_AAD: &[u8] = b"remote:relay_host_token";
const DEFAULT_CHAT_PAGE_SIZE: usize = 40;
const WT_ROTATION_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const WT_BIND_RETRY_ATTEMPTS: usize = 10;
const WT_BIND_RETRY_DELAY: Duration = Duration::from_millis(20);

type DuplexRpcWaiters = Arc<Mutex<HashMap<String, oneshot::Sender<RemoteResponseResult>>>>;

struct ConnectedClient {
    conn_id: u64,
    name: String,
    platform: RemoteDevicePlatform,
    path: RemoteConnectionPath,
    channel: EncryptedChannel,
    event_sink: Arc<SessionEventSink>,
    scopes: Arc<AtomicU32>,
    duplex_enabled: bool,
    duplex_waiters: DuplexRpcWaiters,
}

/// Summary of one currently connected inbound remote client for status-bar visibility.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundConnectedDevice {
    pub device_id: DeviceId,
    pub name: String,
    pub platform: RemoteDevicePlatform,
    pub path: RemoteConnectionPath,
    pub connections: u32,
}

/// Snapshot of active inbound remote clients published over a lock-free `watch` channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InboundConnectionSnapshot {
    pub connected_devices: Vec<InboundConnectedDevice>,
}

/// Composable desktop services injected into [`RemoteHostService`].
///
/// Additional in-app service domains (such as workspace filesystem/Git services or a future
/// `TerminalRuntimeRegistry`) attach here without changing host startup call sites.
#[derive(Clone)]
pub struct HostServices {
    pub chat: Arc<ChatRuntime>,
    pub bot_service: Option<BotRuntimeService>,
    pub bot_scheduler: Option<AutomationSchedulerService>,
}

impl HostServices {
    pub fn new(chat: Arc<ChatRuntime>) -> Self {
        Self {
            chat,
            bot_service: None,
            bot_scheduler: None,
        }
    }

    #[must_use]
    pub fn with_bots(
        mut self,
        service: Option<BotRuntimeService>,
        scheduler: Option<AutomationSchedulerService>,
    ) -> Self {
        self.bot_service = service;
        self.bot_scheduler = scheduler;
        self
    }
}

struct RelaySlot {
    client: Option<RelayHostClient>,
    key: Option<(String, String, String, String)>,
    status_rx: watch::Receiver<RelayRuntimeStatus>,
}

impl RelaySlot {
    fn disabled() -> Self {
        let (_tx, status_rx) = watch::channel(RelayRuntimeStatus {
            status: RemoteRelayStatus::Disabled,
            last_error: None,
        });

        Self {
            client: None,
            key: None,
            status_rx,
        }
    }
}

struct ActiveHostTransport {
    lan_server: Option<LanWebSocketServer>,
    lan_wt_server: Option<LanWebTransportServer>,
    announcer: Option<LanAnnouncer>,
    announcer_key: Option<(String, u16)>,
    relays: [RelaySlot; 2],
    bound_lan_addr: Option<SocketAddr>,
    bound_lan_wt_addr: Option<SocketAddr>,
}

#[derive(Clone)]
struct BoundBotServices {
    service: BotRuntimeService,
    scheduler: Option<AutomationSchedulerService>,
}

#[derive(Default)]
pub(super) struct DirectPairRateState {
    pub(super) in_flight: bool,
    pub(super) recent_attempts_ms: VecDeque<u64>,
}

struct HostInner {
    runtime: Arc<ChatRuntime>,
    host_key: DeviceKey,
    app_version: String,
    bind_ip_override: Option<IpAddr>,
    allow_mdns: bool,
    pairing: Mutex<PairingSessionManager>,
    direct_pair: Mutex<DirectPairRateState>,
    clients: Mutex<HashMap<DeviceId, Vec<ConnectedClient>>>,
    parked_sessions: Mutex<HashMap<(DeviceId, String), ParkedSession>>,
    next_park_token: AtomicU64,
    reconcile_lock: AsyncMutex<()>,
    transport: Mutex<ActiveHostTransport>,
    unread_chats: Mutex<HashSet<ChatId>>,
    next_conn_id: AtomicU64,
    next_duplex_req_id: AtomicU64,
    lan_incoming_tx: mpsc::Sender<IncomingLanSocket>,
    lan_wt_incoming_tx: mpsc::Sender<IncomingWebTransportStream>,
    relay_incoming_tx: mpsc::Sender<IncomingRelaySocket>,
    _push_dispatcher: PushDispatcher,
    bot_service_tx: watch::Sender<Option<BoundBotServices>>,
    inbound_connections_tx: watch::Sender<InboundConnectionSnapshot>,
    mutual_peer_tx: broadcast::Sender<DeviceId>,
    relay_config_rev_tx: watch::Sender<u64>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for HostInner {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Top-level v3 desktop remote host coordinator owned by `AppRuntime`.
#[derive(Clone)]
pub struct RemoteHostService {
    inner: Arc<HostInner>,
}

impl RemoteHostService {
    /// Starts the desktop remote host service using persisted SQLite config.
    pub async fn start(
        runtime: Arc<ChatRuntime>,
        app_version: String,
    ) -> Result<Self, RemoteTransportError> {
        Self::start_with_options(runtime, app_version, None, true).await
    }

    /// Starts the host service with custom bind IP and mDNS toggle (used by loopback tests).
    pub async fn start_with_options(
        runtime: Arc<ChatRuntime>,
        app_version: String,
        bind_ip_override: Option<IpAddr>,
        allow_mdns: bool,
    ) -> Result<Self, RemoteTransportError> {
        Self::start_with_services(
            HostServices::new(runtime),
            app_version,
            bind_ip_override,
            allow_mdns,
        )
        .await
    }

    /// Starts the host service from a composable [`HostServices`] bundle.
    pub async fn start_with_services(
        services: HostServices,
        app_version: String,
        bind_ip_override: Option<IpAddr>,
        allow_mdns: bool,
    ) -> Result<Self, RemoteTransportError> {
        let runtime = services.chat;
        let initial_bots = services.bot_service.map(|service| BoundBotServices {
            service,
            scheduler: services.bot_scheduler,
        });
        let host_key = load_or_create_host_identity(&runtime).await?;
        let host_id = host_key.device_id();
        let (lan_incoming_tx, mut lan_incoming_rx) = mpsc::channel::<IncomingLanSocket>(64);
        let (lan_wt_incoming_tx, mut lan_wt_incoming_rx) =
            mpsc::channel::<IncomingWebTransportStream>(64);
        let (relay_incoming_tx, mut relay_incoming_rx) = mpsc::channel::<IncomingRelaySocket>(64);

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let (bot_service_tx, mut bot_service_rx) =
            watch::channel::<Option<BoundBotServices>>(initial_bots);
        let (inbound_connections_tx, _) = watch::channel(InboundConnectionSnapshot::default());
        let (mutual_peer_tx, _) = broadcast::channel(32);
        let (relay_config_rev_tx, _) = watch::channel(0u64);
        let push_dispatcher = PushDispatcher::start(Arc::clone(&runtime), host_id);

        let inner = Arc::new(HostInner {
            runtime: Arc::clone(&runtime),
            host_key,
            app_version,
            bind_ip_override,
            allow_mdns,
            pairing: Mutex::new(PairingSessionManager::default()),
            direct_pair: Mutex::new(DirectPairRateState::default()),
            clients: Mutex::new(HashMap::new()),
            parked_sessions: Mutex::new(HashMap::new()),
            next_park_token: AtomicU64::new(1),
            reconcile_lock: AsyncMutex::new(()),
            transport: Mutex::new(ActiveHostTransport {
                lan_server: None,
                lan_wt_server: None,
                announcer: None,
                announcer_key: None,
                relays: [RelaySlot::disabled(), RelaySlot::disabled()],
                bound_lan_addr: None,
                bound_lan_wt_addr: None,
            }),
            unread_chats: Mutex::new(HashSet::new()),
            next_conn_id: AtomicU64::new(1),
            next_duplex_req_id: AtomicU64::new(1),
            lan_incoming_tx,
            lan_wt_incoming_tx,
            relay_incoming_tx,
            _push_dispatcher: push_dispatcher,
            bot_service_tx,
            inbound_connections_tx,
            mutual_peer_tx,
            relay_config_rev_tx,
            shutdown_tx,
        });
        let service = Self { inner };
        service.reconcile_transports().await?;

        // Incoming LAN (WS + WebTransport) and Relay socket dispatcher.
        let accept_weak = Arc::downgrade(&service.inner);

        tokio::spawn(async move {
            loop {
                let incoming = tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }

                    lan_sock = lan_incoming_rx.recv() => {
                        lan_sock.map(|s| (HostSocket::Ws(Box::new(s.stream)), RemoteConnectionPath::Lan, None))
                    }

                    wt_sock = lan_wt_incoming_rx.recv() => {
                        wt_sock.map(|s| (HostSocket::LanWt(s), RemoteConnectionPath::Lan, None))
                    }

                    relay_sock = relay_incoming_rx.recv() => {
                        relay_sock.map(|s| {
                            (
                                HostSocket::Ws(Box::new(s.stream)),
                                RemoteConnectionPath::Relay,
                                s.prefetched_init,
                            )
                        })
                    }
                };

                let (Some((socket, path, prefetched_init)), Some(inner)) =
                    (incoming, accept_weak.upgrade())
                else {
                    break;
                };

                let svc = Self { inner };

                tokio::spawn(async move {
                    svc.handle_incoming_socket(socket, path, prefetched_init)
                        .await;
                });
            }
        });

        // Periodic check for overlapping Day-7 pre-generation and Day-12 WebTransport cert cutover.
        let wt_rot_weak = Arc::downgrade(&service.inner);
        let mut wt_rot_shutdown = service.inner.shutdown_tx.subscribe();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = wt_rot_shutdown.changed() => {
                        if changed.is_err() || *wt_rot_shutdown.borrow() {
                            break;
                        }
                    }

                    _ = sleep(WT_ROTATION_CHECK_INTERVAL) => {
                        let Some(inner) = wt_rot_weak.upgrade() else { break };
                        Self { inner }.check_wt_cert_rotation().await;
                    }
                }
            }
        });

        // Broadcast runtime host events to all connected remote clients.
        let fanout_weak = Arc::downgrade(&service.inner);
        let mut host_events_rx = runtime.subscribe_host_events();
        let mut fanout_shutdown = service.inner.shutdown_tx.subscribe();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = fanout_shutdown.changed() => {
                        if changed.is_err() || *fanout_shutdown.borrow() {
                            break;
                        }
                    }

                    event = host_events_rx.recv() => {
                        match event {
                            Ok(host_event) => {
                                let Some(inner) = fanout_weak.upgrade() else { break };
                                Self { inner }.handle_host_event(host_event).await;
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });

        // Forward Bot catalog snapshots and hot-toggle state changes to connected remote clients.
        let bot_fanout_weak = Arc::downgrade(&service.inner);
        let mut bot_fanout_shutdown = service.inner.shutdown_tx.subscribe();

        tokio::spawn(async move {
            let mut last_broadcast: Option<(bool, Vec<RemoteBotSummary>)> = None;

            let mut publish_if_changed = |enabled: bool, bots: Vec<RemoteBotSummary>| -> bool {
                let Some(inner) = bot_fanout_weak.upgrade() else {
                    return false;
                };

                if last_broadcast
                    .as_ref()
                    .is_some_and(|(prev_enabled, prev_bots)| {
                        *prev_enabled == enabled && *prev_bots == bots
                    })
                {
                    return true;
                }

                last_broadcast = Some((enabled, bots.clone()));

                Self { inner }.broadcast_event(RemoteEvent::BotsChanged {
                    bots_enabled: enabled,
                    bots,
                });

                true
            };

            loop {
                let current_svc = bot_service_rx
                    .borrow_and_update()
                    .as_ref()
                    .map(|bound| bound.service.clone());

                if let Some(svc) = current_svc {
                    let mut catalog_rx = svc.subscribe_catalog();
                    let mut items_rx = svc.subscribe_items();
                    let mut automations_rx = svc.subscribe_automations();
                    let mut prev_items_snap = Arc::clone(&items_rx.borrow_and_update());
                    let mut prev_auto_snap = Arc::clone(&automations_rx.borrow_and_update());

                    let bots: Vec<RemoteBotSummary> = catalog_rx
                        .borrow_and_update()
                        .bots
                        .iter()
                        .map(RemoteBotSummary::from)
                        .collect();

                    if !publish_if_changed(true, bots) {
                        break;
                    }

                    loop {
                        tokio::select! {
                            changed = bot_fanout_shutdown.changed() => {
                                if changed.is_err() || *bot_fanout_shutdown.borrow() {
                                    return;
                                }
                            }

                            svc_changed = bot_service_rx.changed() => {
                                if svc_changed.is_err() {
                                    return;
                                }
                                break;
                            }

                            cat_changed = catalog_rx.changed() => {
                                if cat_changed.is_err() {
                                    break;
                                }

                                let bots: Vec<RemoteBotSummary> = catalog_rx
                                    .borrow_and_update()
                                    .bots
                                    .iter()
                                    .map(RemoteBotSummary::from)
                                    .collect();

                                if !publish_if_changed(true, bots) {
                                    return;
                                }
                            }

                            items_changed = items_rx.changed() => {
                                if items_changed.is_err() {
                                    break;
                                }

                                let next_items_snap = Arc::clone(&items_rx.borrow_and_update());

                                let scope = diff_changed_bot_scope(
                                    &prev_items_snap.items,
                                    &next_items_snap.items,
                                    |item| &item.bot_id,
                                );

                                prev_items_snap = next_items_snap;

                                if let Some(bot_id) = scope {
                                    if let Some(inner) = bot_fanout_weak.upgrade() {
                                        Self { inner }.broadcast_event(
                                            RemoteEvent::BotDetailChanged { bot_id },
                                        );
                                    } else {
                                        return;
                                    }
                                }
                            }

                            autos_changed = automations_rx.changed() => {
                                if autos_changed.is_err() {
                                    break;
                                }

                                let next_snap = Arc::clone(&automations_rx.borrow_and_update());

                                let auto_scope = diff_changed_bot_scope(
                                    &prev_auto_snap.automations,
                                    &next_snap.automations,
                                    |auto| &auto.bot_id,
                                );

                                let run_scope = diff_changed_bot_scope(
                                    &prev_auto_snap.recent_runs,
                                    &next_snap.recent_runs,
                                    |run| &run.bot_id,
                                );

                                prev_auto_snap = next_snap;

                                let merged = match (auto_scope, run_scope) {
                                    (None, None) => None,
                                    (Some(a), None) => Some(a),
                                    (None, Some(b)) => Some(b),
                                    (Some(Some(a)), Some(Some(b))) if a == b => Some(Some(a)),
                                    _ => Some(None),
                                };

                                if let Some(bot_id) = merged {
                                    if let Some(inner) = bot_fanout_weak.upgrade() {
                                        Self { inner }.broadcast_event(
                                            RemoteEvent::BotDetailChanged { bot_id },
                                        );
                                    } else {
                                        return;
                                    }
                                }
                            }
                        }
                    }

                    if bot_service_rx.borrow().is_none() && !publish_if_changed(false, Vec::new()) {
                        break;
                    }
                } else {
                    tokio::select! {
                        changed = bot_fanout_shutdown.changed() => {
                            if changed.is_err() || *bot_fanout_shutdown.borrow() {
                                break;
                            }
                        }

                        svc_changed = bot_service_rx.changed() => {
                            if svc_changed.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(service)
    }

    /// Binds or clears the running `BotRuntimeService`, broadcasting `BotsChanged` to clients.
    pub fn set_bot_service(&self, service: Option<BotRuntimeService>) {
        self.set_bot_services(service, None);
    }

    /// Binds or clears both `BotRuntimeService` and `AutomationSchedulerService`.
    pub fn set_bot_services(
        &self,
        service: Option<BotRuntimeService>,
        scheduler: Option<AutomationSchedulerService>,
    ) {
        let next = service.map(|service| BoundBotServices { service, scheduler });
        let _ = self.inner.bot_service_tx.send(next);
    }

    pub(super) fn bot_service(&self) -> Option<BotRuntimeService> {
        self.inner
            .bot_service_tx
            .borrow()
            .as_ref()
            .map(|bound| bound.service.clone())
    }

    pub(super) fn bot_scheduler(&self) -> Option<AutomationSchedulerService> {
        self.inner
            .bot_service_tx
            .borrow()
            .as_ref()
            .and_then(|bound| bound.scheduler.clone())
    }

    pub fn host_id(&self) -> DeviceId {
        self.inner.host_key.device_id()
    }

    /// Returns this host's canonical static X25519 identity key so the desktop client role
    /// shares the exact same `DeviceId` when connecting outbound to peer computers.
    pub fn device_key(&self) -> DeviceKey {
        self.inner.host_key.clone()
    }

    /// Subscribes to live inbound connection count/device snapshots for the desktop status bar.
    pub fn subscribe_inbound_connections(&self) -> watch::Receiver<InboundConnectionSnapshot> {
        self.inner.inbound_connections_tx.subscribe()
    }

    /// Subscribes to notifications whenever a peer completes mutual pairing into this host.
    pub fn subscribe_mutual_peers(&self) -> broadcast::Receiver<DeviceId> {
        self.inner.mutual_peer_tx.subscribe()
    }

    /// Subscribes to transport reconciliation revisions so sibling desktop actors refresh
    /// relay discovery whenever the host's Relay configuration changes.
    pub fn subscribe_relay_config_revision(&self) -> watch::Receiver<u64> {
        self.inner.relay_config_rev_tx.subscribe()
    }

    /// Returns the currently configured Relay URLs and access key when host mode is enabled.
    pub async fn configured_relay_hint(&self) -> Option<RemoteRelayHint> {
        let cfg = self.load_stored_config().await;

        if !cfg.enabled {
            return None;
        }

        self.decrypt_relay_hint(&cfg)
    }

    /// Immediately disconnects all active inbound remote clients without revoking their pairing.
    pub fn disconnect_all_inbound(&self) -> usize {
        let removed: Vec<ConnectedClient> = {
            let mut clients = self.inner.clients.lock();
            clients.drain().flat_map(|(_, list)| list).collect()
        };

        let parked: Vec<ParkedSession> = self
            .inner
            .parked_sessions
            .lock()
            .drain()
            .map(|(_, session)| session)
            .collect();

        for session in parked {
            session.shutdown();
        }

        let count = removed.len();

        for client in removed {
            client.event_sink.close();
            client.duplex_waiters.lock().clear();
            client.channel.close(1000, "disconnected by host");
        }

        self.publish_inbound_connections();

        count
    }

    pub(super) fn take_parked_sessions_for_device(
        &self,
        device_id: &DeviceId,
    ) -> Vec<ParkedSession> {
        let mut parked = self.inner.parked_sessions.lock();

        let keys: Vec<(DeviceId, String)> = parked
            .keys()
            .filter(|(dev, _)| dev == device_id)
            .cloned()
            .collect();

        keys.into_iter()
            .filter_map(|key| parked.remove(&key))
            .collect()
    }

    /// Returns `true` when `device_id` currently holds an active inbound `duplex.v1` session
    /// that can serve reverse RPC requests from this host without opening a second socket.
    pub fn has_duplex_channel(&self, device_id: &DeviceId) -> bool {
        self.duplex_connection_path(device_id).is_some()
    }

    /// Returns the preferred transport path (`LAN` over `Relay`) for an active inbound `duplex.v1`
    /// session owned by `device_id`, if any.
    pub fn duplex_connection_path(&self, device_id: &DeviceId) -> Option<RemoteConnectionPath> {
        let clients = self.inner.clients.lock();
        let list = clients.get(device_id)?;

        if list
            .iter()
            .any(|c| c.duplex_enabled && c.path == RemoteConnectionPath::Lan)
        {
            Some(RemoteConnectionPath::Lan)
        } else if list.iter().any(|c| c.duplex_enabled) {
            Some(RemoteConnectionPath::Relay)
        } else {
            None
        }
    }

    /// Sends a symmetric reverse RPC to a peer over its existing inbound `duplex.v1` encrypted
    /// channel, enabling bidirectional control across asymmetric NAT without a second connection.
    pub async fn request_duplex_peer(
        &self,
        device_id: &DeviceId,
        command: RemoteCommand,
    ) -> Result<Value, RemoteTransportError> {
        let (channel, waiters) = {
            let clients = self.inner.clients.lock();
            let list = clients.get(device_id).ok_or_else(|| {
                RemoteTransportError::ChannelClosed("peer has no active duplex channel".into())
            })?;

            let chosen = list
                .iter()
                .rev()
                .find(|c| c.duplex_enabled && c.path == RemoteConnectionPath::Lan)
                .or_else(|| list.iter().rev().find(|c| c.duplex_enabled))
                .ok_or_else(|| {
                    RemoteTransportError::ChannelClosed("peer does not support duplex.v1".into())
                })?;

            (chosen.channel.clone(), Arc::clone(&chosen.duplex_waiters))
        };

        let seq = self
            .inner
            .next_duplex_req_id
            .fetch_add(1, Ordering::Relaxed);
        let req_id = format!("h{seq}");
        let (tx, rx) = oneshot::channel();
        waiters.lock().insert(req_id.clone(), tx);

        let message = RemoteControlMessage::Request {
            id: req_id.clone(),
            command: Box::new(command),
        };

        if let Err(err) = channel.send_control_async(&message).await {
            waiters.lock().remove(&req_id);
            return Err(err);
        }

        let res = match timeout(Duration::from_millis(RPC_TIMEOUT_MS), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                return Err(RemoteTransportError::ChannelClosed(
                    "duplex channel closed before reply".into(),
                ));
            }
            Err(_) => {
                waiters.lock().remove(&req_id);
                return Err(RemoteTransportError::RequestTimeout);
            }
        };

        match res {
            RemoteResponseResult::Ok { data } => Ok(data),
            RemoteResponseResult::Err { error } => Err(RemoteTransportError::Rpc(error)),
        }
    }

    /// Loads the stored capability scope bitmask for `peer_device_id`, returning `None` if that
    /// peer is not paired to control this host.
    pub(crate) async fn load_peer_scopes_bits(&self, peer_device_id: &DeviceId) -> Option<u32> {
        let lookup = peer_device_id.clone();

        self.inner
            .runtime
            .db()
            .read(move |db| db.get_remote_paired_device(&lookup))
            .await
            .ok()
            .flatten()
            .map(|dev| dev.scopes.bits())
    }

    /// Dispatches a reverse `duplex.v1` RPC received over an outbound client channel against this
    /// local host service while enforcing the peer's live stored capability scopes.
    pub(crate) async fn dispatch_duplex_request(
        &self,
        peer_device_id: &DeviceId,
        channel: &EncryptedChannel,
        id: String,
        command: RemoteCommand,
        session: &mut RpcSessionState,
    ) {
        let Some(live_bits) = self.load_peer_scopes_bits(peer_device_id).await else {
            let reply = RemoteControlMessage::Response {
                id,
                result: RemoteResponseResult::Err {
                    error: RemoteError::new(
                        RemoteErrorCode::Forbidden,
                        "Peer is not authorized to control this host",
                    ),
                },
            };
            let _ = channel.send_control_async(&reply).await;

            return;
        };

        session.scopes.store(live_bits, Ordering::Relaxed);

        let response = self
            .handle_rpc_command(peer_device_id, channel, command, session)
            .await;

        let reply = RemoteControlMessage::Response {
            id,
            result: response,
        };
        let _ = channel.send_response_async(&reply).await;
    }

    pub(super) fn publish_inbound_connections(&self) {
        let mut connected_devices: Vec<InboundConnectedDevice> = {
            let clients = self.inner.clients.lock();

            clients
                .iter()
                .filter_map(|(device_id, list)| {
                    let first = list.first()?;

                    let path = if list.iter().any(|c| c.path == RemoteConnectionPath::Lan) {
                        RemoteConnectionPath::Lan
                    } else {
                        RemoteConnectionPath::Relay
                    };

                    Some(InboundConnectedDevice {
                        device_id: device_id.clone(),
                        name: first.name.clone(),
                        platform: first.platform,
                        path,
                        connections: list.len() as u32,
                    })
                })
                .collect()
        };

        connected_devices.sort_by(|a, b| a.device_id.as_str().cmp(b.device_id.as_str()));
        let next = InboundConnectionSnapshot { connected_devices };

        self.inner.inbound_connections_tx.send_if_modified(|cur| {
            if *cur == next {
                false
            } else {
                *cur = next;
                true
            }
        });
    }

    /// Returns the actual bound LAN TCP socket address if the LAN listener is active.
    pub fn bound_lan_addr(&self) -> Option<SocketAddr> {
        self.inner.transport.lock().bound_lan_addr
    }

    /// Returns the actual bound LAN UDP WebTransport socket address if active.
    pub fn bound_lan_wt_addr(&self) -> Option<SocketAddr> {
        self.inner.transport.lock().bound_lan_wt_addr
    }

    pub fn shutdown(&self) {
        let _ = self.inner.shutdown_tx.send(true);
        self.disconnect_all_clients(1000, "host shutting down");

        let (lan_server, lan_wt_server, announcer, relays) = {
            let mut transport = self.inner.transport.lock();
            transport.announcer_key = None;
            transport.bound_lan_addr = None;
            transport.bound_lan_wt_addr = None;
            let relays = transport.relays.each_mut().map(|slot| {
                slot.key = None;
                slot.client.take()
            });

            (
                transport.lan_server.take(),
                transport.lan_wt_server.take(),
                transport.announcer.take(),
                relays,
            )
        };

        drop(lan_server);
        drop(lan_wt_server);
        drop(relays);
        drop(announcer);
    }

    async fn handle_host_event(&self, event: HostEvent) {
        match event {
            HostEvent::WorkspacesChanged => {
                let workspaces = self.list_remote_workspaces().await;
                self.broadcast_event(RemoteEvent::WorkspacesChanged { workspaces });
            }
            HostEvent::ProvidersChanged => {
                let providers = self.list_remote_providers().await;
                self.broadcast_event(RemoteEvent::ProvidersChanged { providers });
            }
            HostEvent::ProviderStatus(status) => {
                self.broadcast_event(RemoteEvent::ProviderStatus { status });
            }
            HostEvent::ProviderQuotas(quotas) => {
                self.broadcast_event(RemoteEvent::ProviderQuotas { quotas });
            }
            HostEvent::ChatSummaryChanged { chat_id } => {
                self.broadcast_chat_summary(&chat_id).await;
            }
            HostEvent::ChatDeleted { chat_id } => {
                self.inner.unread_chats.lock().remove(&chat_id);
                self.broadcast_event(RemoteEvent::ChatDeleted { chat_id });
            }
            HostEvent::TurnSettled { .. } => {}
            HostEvent::Attention(attention) => {
                self.inner
                    .unread_chats
                    .lock()
                    .insert(attention.chat_id.clone());
                self.broadcast_chat_summary(&attention.chat_id).await;
            }
        }
    }

    async fn broadcast_chat_summary(&self, chat_id: &ChatId) {
        if let Some(summary) = self.build_chat_summary(chat_id).await
            && summary.chat_type == ChatType::Main
        {
            self.broadcast_event(RemoteEvent::ChatSummaryChanged {
                summary: Box::new(summary),
            });
        }
    }

    fn broadcast_event(&self, event: RemoteEvent) {
        let mut sinks: Vec<Arc<SessionEventSink>> = self
            .inner
            .clients
            .lock()
            .values()
            .flat_map(|list| list.iter().map(|entry| Arc::clone(&entry.event_sink)))
            .collect();

        sinks.extend(
            self.inner
                .parked_sessions
                .lock()
                .values()
                .map(|parked| Arc::clone(&parked.sink)),
        );

        if sinks.is_empty() {
            return;
        }

        for sink in sinks {
            let _ = sink.emit_event(event.clone());
        }
    }

    fn disconnect_all_clients(&self, code: u16, reason: &str) {
        let parked: Vec<ParkedSession> = self
            .inner
            .parked_sessions
            .lock()
            .drain()
            .map(|(_, session)| session)
            .collect();

        for session in parked {
            session.shutdown();
        }

        let removed: Vec<ConnectedClient> = self
            .inner
            .clients
            .lock()
            .drain()
            .flat_map(|(_, list)| list)
            .collect();

        for client in removed {
            client.event_sink.close();
            client.channel.close(code, reason);
        }

        self.publish_inbound_connections();
    }
}

/// Computes which Bot's detail records changed between two watch snapshots:
/// - `None`: no difference (suppress broadcast)
/// - `Some(Some(bot_id))`: exactly one Bot changed
/// - `Some(None)`: multiple Bots changed
fn diff_changed_bot_scope<T: PartialEq>(
    prev: &[T],
    next: &[T],
    bot_id_of: fn(&T) -> &BotId,
) -> Option<Option<BotId>> {
    if prev == next {
        return None;
    }

    let mut changed_bots: HashSet<BotId> = HashSet::new();

    for item in prev {
        if !next.contains(item) {
            changed_bots.insert(bot_id_of(item).clone());
        }
    }

    for item in next {
        if !prev.contains(item) {
            changed_bots.insert(bot_id_of(item).clone());
        }
    }

    if changed_bots.len() == 1 {
        Some(changed_bots.into_iter().next())
    } else {
        Some(None)
    }
}
