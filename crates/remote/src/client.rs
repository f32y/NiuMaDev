//! Mobile/client connection manager: pairing, Happy Eyeballs racing, Relay->LAN upgrade, and RPCs.

pub use nmd_remote_core::sync::ClientConnectionState as HostConnectionState;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::mem;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use nmd_base::id::{BlobId, DeviceId, HtmlRenderId};
use nmd_base::now_ms;
use nmd_protocol::chat::BlobRef;
use nmd_remote_core::protocol::{
    REMOTE_CAP_MUTUAL_V1, REMOTE_CAP_MUX_V1, REMOTE_PROTOCOL_MAJOR, RemoteBinaryTransferMeta,
    RemoteBlobPutResult, RemoteClientHello, RemoteCommand, RemoteConnectionPath,
    RemoteControlMessage, RemoteDevicePlatform, RemoteEvent, RemoteHostHello, RemoteHostOffer,
    RemotePairingMode, RemoteRelayHint, RemoteResponseResult,
};
use nmd_remote_core::sync::connection::{
    ConnectionRetryPolicy, DialFailureKind, ordered_relay_urls,
};
use nmd_remote_core::transport_policy::{
    DialErrorKind, EARLY_BINARY_BUFFER_CAP, HANDSHAKE_TIMEOUT_MS, LAN_DIAL_TIMEOUT_MS,
    LAN_HEAD_START_MS, RELAY_DIAL_TIMEOUT_MS, RELAY_OPEN_TIMEOUT_MS, RELAY_STAGGER_DELAY_MS,
    RELAY_TO_LAN_UPGRADE_INTERVAL_MS, RPC_TIMEOUT_MS, WsCloseKind, allocate_monotonic_hello_ms,
    classify_ws_close_code, dial_error_priority,
};
use nmd_remote_core::{DeviceKey, NoiseTransport, PairingUri};
use parking_lot::Mutex;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio::sync::{Notify, broadcast, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant as TokioInstant, Sleep, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::{debug, info, warn};

use crate::error::RemoteTransportError;
use crate::store::{PairedHostRecord, PairedHostStore};
use crate::utils::to_ws_origin;
use crate::ws_channel::{
    ChannelCloseReason, ChannelInbound, EncryptedChannel, EncryptedChannelRx,
    client_handshake_with_timeout, spawn_encrypted_channel,
};

const LAN_HEAD_START: Duration = Duration::from_millis(LAN_HEAD_START_MS);
const RELAY_STAGGER_DELAY: Duration = Duration::from_millis(RELAY_STAGGER_DELAY_MS);
const LAN_DIAL_TIMEOUT: Duration = Duration::from_millis(LAN_DIAL_TIMEOUT_MS);
const RELAY_DIAL_TIMEOUT: Duration = Duration::from_millis(RELAY_DIAL_TIMEOUT_MS);
const RELAY_OPEN_TIMEOUT: Duration = Duration::from_millis(RELAY_OPEN_TIMEOUT_MS);
const RPC_TIMEOUT: Duration = Duration::from_millis(RPC_TIMEOUT_MS);
const LAN_UPGRADE_INTERVAL: Duration = Duration::from_millis(RELAY_TO_LAN_UPGRADE_INTERVAL_MS);
const MUTUAL_PAIRING_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(65);

type RpcWaiter = oneshot::Sender<Result<Value, RemoteTransportError>>;

type UpgradeTask = JoinHandle<Option<(EncryptedChannel, EncryptedChannelRx)>>;

type HandshakenStream = (
    WebSocketStream<MaybeTlsStream<TcpStream>>,
    NoiseTransport,
    RemoteHostHello,
    RemoteConnectionPath,
    Option<String>,
);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum NetworkPreference {
    #[default]
    Auto = 0,
    RelayOnly = 1,
    LanOnly = 2,
}

impl NetworkPreference {
    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::RelayOnly,
            2 => Self::LanOnly,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientIdentityMeta {
    pub device_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
}

impl ClientIdentityMeta {
    fn to_client_hello(
        &self,
        hello_ms: u64,
        host_offer: Option<RemoteHostOffer>,
    ) -> RemoteClientHello {
        RemoteClientHello {
            device_name: self.device_name.clone(),
            platform: self.platform,
            app_version: self.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            hello_ms,
            capabilities: vec![
                REMOTE_CAP_MUX_V1.to_string(),
                REMOTE_CAP_MUTUAL_V1.to_string(),
            ],
            host_offer,
        }
    }
}

/// Result of a desktop-to-desktop pairing attempt (which may complete as mutual or one-way).
#[derive(Clone, Debug)]
pub struct MutualPairingOutcome {
    pub outbound_host: PairedHostRecord,
    pub host_public_key: [u8; 32],
    pub host_hello: RemoteHostHello,
    pub mutual_accepted: bool,
}

#[derive(Clone, Debug)]
pub enum ClientHostEvent {
    StateChanged {
        host_id: DeviceId,
        state: HostConnectionState,
    },
    HostUpdated {
        record: Box<PairedHostRecord>,
    },
    RemoteEvent {
        host_id: DeviceId,
        event: Box<RemoteEvent>,
    },
}

#[derive(Deserialize)]
struct RelayOpenFrame {
    t: String,
}

struct ActiveChannelHandle {
    channel: EncryptedChannel,
    path: RemoteConnectionPath,
}

#[derive(Default)]
struct PendingWaiters {
    rpcs: HashMap<String, RpcWaiter>,
    binaries: HashMap<u64, oneshot::Sender<Vec<u8>>>,
    early_binaries: HashMap<u64, Vec<u8>>,
}

struct ClientInner {
    host_id: DeviceId,
    device_key: DeviceKey,
    identity: ClientIdentityMeta,
    store: Arc<PairedHostStore>,
    preference: AtomicU8,
    state: Mutex<HostConnectionState>,
    discovered_lan_addresses: Mutex<Vec<String>>,
    last_winning_relay_url: Mutex<Option<String>>,
    active: Mutex<Option<ActiveChannelHandle>>,
    waiters: Mutex<PendingWaiters>,
    next_req_id: AtomicU64,
    events_tx: broadcast::Sender<ClientHostEvent>,
    foreground_tx: watch::Sender<bool>,
    wake_notify: Arc<Notify>,
    dial_reset_tx: watch::Sender<u64>,
    lan_probe_tx: watch::Sender<u64>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

#[derive(Clone)]
struct HandshakeParams {
    device_key: DeviceKey,
    host_public_key: [u8; 32],
    psk: Option<[u8; 32]>,
    client_hello: RemoteClientHello,
    timeout: Duration,
}

impl HandshakeParams {
    async fn run_handshake(
        &self,
        ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
        path: RemoteConnectionPath,
        relay_url: Option<String>,
    ) -> Result<HandshakenStream, RemoteTransportError> {
        let (ws, transport, host_hello) = client_handshake_with_timeout(
            ws,
            &self.device_key,
            &self.host_public_key,
            self.psk.as_ref(),
            &self.client_hello,
            self.timeout,
        )
        .await?;

        Ok((ws, transport, host_hello, path, relay_url))
    }
}

struct DialTarget<'a> {
    host_id: &'a DeviceId,
    lan_addresses: &'a [String],
    lan_wss_urls: &'a [String],
    relay: Option<&'a RemoteRelayHint>,
    preferred_relay_url: Option<&'a str>,
    preference: NetworkPreference,
}

/// Pairs with a desktop host using a `nmd://pair?v=3&...` URI over LAN / Relay Happy Eyeballs.
pub async fn pair_with_uri(
    device_key: &DeviceKey,
    identity: &ClientIdentityMeta,
    uri_str: &str,
) -> Result<PairedHostRecord, RemoteTransportError> {
    let outcome = pair_mutual_with_uri(device_key, identity, None, uri_str).await?;
    Ok(outcome.outbound_host)
}

/// Pairs with a desktop host, optionally attaching this desktop's `RemoteHostOffer` when the
/// pairing URI requests `RemotePairingMode::Mutual` so both computers trust each other in one step.
pub async fn pair_mutual_with_uri(
    device_key: &DeviceKey,
    identity: &ClientIdentityMeta,
    host_offer: Option<RemoteHostOffer>,
    uri_str: &str,
) -> Result<MutualPairingOutcome, RemoteTransportError> {
    let uri = PairingUri::parse(uri_str)?;
    let now = now_ms();
    let hello_ms = allocate_monotonic_hello_ms(0, now);

    let effective_offer = if uri.mode == RemotePairingMode::Mutual {
        host_offer
    } else {
        None
    };

    let timeout_dur = if effective_offer.is_some() {
        MUTUAL_PAIRING_HANDSHAKE_TIMEOUT
    } else {
        Duration::from_millis(HANDSHAKE_TIMEOUT_MS)
    };

    let target = DialTarget {
        host_id: &uri.host_id,
        lan_addresses: &uri.lan_addresses,
        lan_wss_urls: &uri.lan_wss_urls,
        relay: uri.relay.as_ref(),
        preferred_relay_url: None,
        preference: NetworkPreference::Auto,
    };

    let params = HandshakeParams {
        device_key: device_key.clone(),
        host_public_key: uri.host_public_key,
        psk: Some(uri.psk),
        client_hello: identity.to_client_hello(hello_ms, effective_offer),
        timeout: timeout_dur,
    };

    let (_, _, host_hello, _, _) = race_dial_and_handshake(&target, &params).await?;
    let mutual_accepted = host_hello.mutual_accepted;
    let outbound_host =
        PairedHostRecord::from_pairing(&uri.host_public_key, &host_hello, now, hello_ms);

    Ok(MutualPairingOutcome {
        outbound_host,
        host_public_key: uri.host_public_key,
        host_hello,
        mutual_accepted,
    })
}

/// Persistent client actor managing one paired desktop host.
#[derive(Clone)]
pub struct RemoteHostClient {
    inner: Arc<ClientInner>,
}

impl RemoteHostClient {
    pub fn spawn(
        host_id: DeviceId,
        device_key: DeviceKey,
        identity: ClientIdentityMeta,
        store: Arc<PairedHostStore>,
        preference: NetworkPreference,
        events_tx: broadcast::Sender<ClientHostEvent>,
    ) -> Self {
        let (foreground_tx, foreground_rx) = watch::channel(true);
        let (dial_reset_tx, dial_reset_rx) = watch::channel(0u64);
        let (lan_probe_tx, lan_probe_rx) = watch::channel(0u64);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let inner = Arc::new(ClientInner {
            host_id,
            device_key,
            identity,
            store,
            preference: AtomicU8::new(preference as u8),
            state: Mutex::new(HostConnectionState::Disconnected),
            discovered_lan_addresses: Mutex::new(Vec::new()),
            last_winning_relay_url: Mutex::new(None),
            active: Mutex::new(None),
            waiters: Mutex::new(PendingWaiters::default()),
            next_req_id: AtomicU64::new(1),
            events_tx,
            foreground_tx,
            wake_notify: Arc::new(Notify::new()),
            dial_reset_tx,
            lan_probe_tx,
            shutdown_tx,
        });
        let client = Self { inner };
        client.spawn_connection_loop(foreground_rx, dial_reset_rx, lan_probe_rx, shutdown_rx);

        client
    }

    pub fn host_id(&self) -> &DeviceId {
        &self.inner.host_id
    }

    pub fn state(&self) -> HostConnectionState {
        self.inner.state.lock().clone()
    }

    fn network_preference(&self) -> NetworkPreference {
        NetworkPreference::from_u8(self.inner.preference.load(Ordering::Relaxed))
    }

    fn active_channel(&self, closed_msg: &str) -> Result<EncryptedChannel, RemoteTransportError> {
        self.inner
            .active
            .lock()
            .as_ref()
            .map(|entry| entry.channel.clone())
            .ok_or_else(|| RemoteTransportError::ChannelClosed(closed_msg.into()))
    }

    fn close_active_and_fail_waiters(&self, close_reason: &str, waiter_reason: &str) {
        if let Some(active) = self.inner.active.lock().take() {
            active.channel.close(1000, close_reason);
        }

        self.fail_all_waiters(waiter_reason);
    }

    fn set_active_channel(&self, channel: EncryptedChannel, path: RemoteConnectionPath) {
        *self.inner.active.lock() = Some(ActiveChannelHandle { channel, path });
        self.set_state(HostConnectionState::Online { path });
    }

    async fn apply_host_hello(&self, host_hello: RemoteHostHello) {
        if let Ok(Some(updated)) = self
            .inner
            .store
            .apply_host_hello_async(self.inner.host_id.clone(), host_hello, now_ms())
            .await
        {
            let _ = self.inner.events_tx.send(ClientHostEvent::HostUpdated {
                record: Box::new(updated),
            });
        }
    }

    async fn build_handshake_params(&self, host_public_key: [u8; 32]) -> Option<HandshakeParams> {
        let hello_ms = self
            .inner
            .store
            .allocate_hello_ms_async(self.inner.host_id.clone(), now_ms())
            .await
            .ok()?;

        Some(HandshakeParams {
            device_key: self.inner.device_key.clone(),
            host_public_key,
            psk: None,
            client_hello: self.inner.identity.to_client_hello(hello_ms, None),
            timeout: Duration::from_millis(HANDSHAKE_TIMEOUT_MS),
        })
    }

    pub fn set_network_preference(&self, pref: NetworkPreference) {
        let prev =
            NetworkPreference::from_u8(self.inner.preference.swap(pref as u8, Ordering::Relaxed));

        if prev == pref {
            return;
        }

        info!(host = %self.inner.host_id.as_str(), ?prev, ?pref, "network preference changed");

        if let Some(active) = self.inner.active.lock().as_ref() {
            let incompatible = matches!(
                (pref, active.path),
                (NetworkPreference::LanOnly, RemoteConnectionPath::Relay)
                    | (NetworkPreference::RelayOnly, RemoteConnectionPath::Lan)
            );

            if incompatible {
                active.channel.close(1000, "network preference changed");
            } else if pref == NetworkPreference::Auto && active.path == RemoteConnectionPath::Relay
            {
                bump_watch(&self.inner.lan_probe_tx);
            }
        }

        bump_watch(&self.inner.dial_reset_tx);
        self.inner.wake_notify.notify_one();
    }

    pub fn set_foreground(&self, foreground: bool) {
        if *self.inner.foreground_tx.borrow() == foreground {
            return;
        }

        info!(host = %self.inner.host_id.as_str(), foreground, "client foreground state changed");
        let _ = self.inner.foreground_tx.send(foreground);

        if !foreground {
            self.close_active_and_fail_waiters("backgrounded", "application entered background");
            self.set_state(HostConnectionState::Disconnected);
        } else {
            self.inner.wake_notify.notify_one();
        }
    }

    pub fn network_changed(&self) {
        debug!(host = %self.inner.host_id.as_str(), "network path changed");
        bump_watch(&self.inner.dial_reset_tx);
        bump_watch(&self.inner.lan_probe_tx);
        self.inner.wake_notify.notify_one();
    }

    /// Updates live LAN candidate addresses discovered via mDNS and triggers a Relay->LAN probe
    /// or reconnect wakeup when candidates change.
    pub fn update_discovered_lan_addresses(&self, addresses: Vec<String>) {
        let mut normalized = Vec::with_capacity(addresses.len());

        for addr in addresses {
            let trimmed = addr.trim();
            if !trimmed.is_empty() && !normalized.iter().any(|existing| existing == trimmed) {
                normalized.push(trimmed.to_string());
            }
        }

        let changed = {
            let mut slot = self.inner.discovered_lan_addresses.lock();

            if *slot == normalized {
                false
            } else {
                *slot = normalized;
                true
            }
        };

        if !changed {
            return;
        }

        debug!(
            host = %self.inner.host_id.as_str(),
            "updated mDNS-discovered LAN candidates"
        );

        let on_relay = self
            .inner
            .active
            .lock()
            .as_ref()
            .is_some_and(|handle| handle.path == RemoteConnectionPath::Relay);

        if on_relay {
            bump_watch(&self.inner.lan_probe_tx);
        } else if !matches!(self.state(), HostConnectionState::Online { .. }) {
            bump_watch(&self.inner.dial_reset_tx);
            self.inner.wake_notify.notify_one();
        }
    }

    fn effective_lan_addresses(&self, persisted: &[String]) -> Vec<String> {
        let discovered = self.inner.discovered_lan_addresses.lock().clone();
        let mut merged = Vec::with_capacity(discovered.len() + persisted.len());

        for addr in discovered.into_iter().chain(persisted.iter().cloned()) {
            let trimmed = addr.trim();
            if !trimmed.is_empty() && !merged.iter().any(|existing| existing == trimmed) {
                merged.push(trimmed.to_string());
            }
        }

        merged
    }

    pub fn retry_now(&self) {
        if !matches!(self.state(), HostConnectionState::Online { .. }) {
            info!(host = %self.inner.host_id.as_str(), "manual retry requested");
            bump_watch(&self.inner.dial_reset_tx);
            self.inner.wake_notify.notify_one();
        }
    }

    pub fn shutdown(&self) {
        let _ = self.inner.shutdown_tx.send(true);
        self.close_active_and_fail_waiters("shutdown", "client shut down");
        self.inner.wake_notify.notify_one();
    }

    /// Sends a typed RPC command and awaits its JSON response payload.
    pub async fn request(&self, command: RemoteCommand) -> Result<Value, RemoteTransportError> {
        let channel = self.active_channel("host is not connected")?;
        let seq = self.inner.next_req_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("remote-{seq}");
        let (tx, rx) = oneshot::channel();
        self.inner.waiters.lock().rpcs.insert(id.clone(), tx);

        let message = RemoteControlMessage::Request {
            id: id.clone(),
            command: Box::new(command),
        };

        if let Err(err) = channel.send_control_async(&message).await {
            self.inner.waiters.lock().rpcs.remove(&id);
            return Err(err);
        }

        await_rpc_timeout(rx, "request cancelled", || {
            self.inner.waiters.lock().rpcs.remove(&id);
        })
        .await?
    }

    async fn request_json<T: DeserializeOwned>(
        &self,
        command: RemoteCommand,
    ) -> Result<T, RemoteTransportError> {
        serde_json::from_value(self.request(command).await?)
            .map_err(|err| RemoteTransportError::Core(err.into()))
    }

    /// Uploads raw image bytes to the host using `BlobPutInit` + `BinaryChunk` framing.
    pub async fn upload_blob(
        &self,
        media_type: String,
        bytes: Vec<u8>,
    ) -> Result<BlobRef, RemoteTransportError> {
        let mut sha_hex = String::with_capacity(64);

        for byte in Sha256::digest(&bytes) {
            let _ = write!(&mut sha_hex, "{byte:02x}");
        }

        let byte_length = bytes.len() as u64;

        let init: RemoteBlobPutResult = self
            .request_json(RemoteCommand::BlobPutInit {
                media_type: media_type.clone(),
                byte_length,
                sha256: sha_hex.clone(),
            })
            .await?;

        match init {
            RemoteBlobPutResult::AlreadyPresent { blob } => Ok(blob),
            RemoteBlobPutResult::UploadReady { transfer_id } => {
                let channel = self.active_channel("host disconnected during upload")?;
                channel.send_binary_transfer(transfer_id, bytes).await?;

                Ok(BlobRef {
                    blob_id: BlobId::from(sha_hex),
                    media_type,
                    byte_length,
                })
            }
        }
    }

    /// Downloads a blob from the host via `BlobGet` + `BinaryChunk`.
    pub async fn download_blob(
        &self,
        blob_id: BlobId,
    ) -> Result<(Vec<u8>, RemoteBinaryTransferMeta), RemoteTransportError> {
        self.download_binary(RemoteCommand::BlobGet { blob_id })
            .await
    }

    /// Downloads an HTML render document from the host via `HtmlRenderGet` + `BinaryChunk`.
    pub async fn download_html_render(
        &self,
        render_id: HtmlRenderId,
    ) -> Result<(Vec<u8>, RemoteBinaryTransferMeta), RemoteTransportError> {
        self.download_binary(RemoteCommand::HtmlRenderGet { render_id })
            .await
    }

    async fn download_binary(
        &self,
        command: RemoteCommand,
    ) -> Result<(Vec<u8>, RemoteBinaryTransferMeta), RemoteTransportError> {
        let meta: RemoteBinaryTransferMeta = self.request_json(command).await?;

        let rx = {
            let mut waiters = self.inner.waiters.lock();

            if let Some(early) = waiters.early_binaries.remove(&meta.transfer_id) {
                return Ok((early, meta));
            }

            let (tx, rx) = oneshot::channel();
            waiters.binaries.insert(meta.transfer_id, tx);

            rx
        };

        let bytes = await_rpc_timeout(rx, "binary transfer cancelled", || {
            self.inner.waiters.lock().binaries.remove(&meta.transfer_id);
        })
        .await?;

        Ok((bytes, meta))
    }

    fn spawn_connection_loop(
        &self,
        mut foreground_rx: watch::Receiver<bool>,
        mut dial_reset_rx: watch::Receiver<u64>,
        mut lan_probe_rx: watch::Receiver<u64>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let weak = Arc::downgrade(&self.inner);
        let wake_notify = Arc::clone(&self.inner.wake_notify);

        tokio::spawn(async move {
            let mut retry_policy = ConnectionRetryPolicy::new();

            loop {
                if *shutdown_rx.borrow() {
                    break;
                }

                if !*foreground_rx.borrow() {
                    tokio::select! {
                        _ = wait_shutdown(&mut shutdown_rx) => break,
                        _ = foreground_rx.changed() => {}

                        _ = wake_notify.notified() => {}
                    }

                    continue;
                }

                let Some(inner) = weak.upgrade() else {
                    break;
                };

                let client = Self { inner };

                let Some(record) = client.inner.store.get(&client.inner.host_id) else {
                    break;
                };

                let Ok(host_pub) = record.host_public_key() else {
                    client.set_state(HostConnectionState::Unreachable {
                        message: "Invalid stored host public key".into(),
                    });
                    break;
                };

                client.set_state(retry_policy.dial_state());

                let Some(params) = client.build_handshake_params(host_pub).await else {
                    break;
                };

                let pref = client.network_preference();
                let _ = dial_reset_rx.borrow_and_update();
                let dial_started = Instant::now();

                info!(
                    host = %record.host_id.as_str(),
                    attempt = retry_policy.attempt(),
                    ?pref,
                    lan_endpoints = record.lan_addresses.len(),
                    has_relay = record.relay.is_some(),
                    "dialing remote host"
                );

                let preferred_relay = client.inner.last_winning_relay_url.lock().clone();
                let lan_addresses = client.effective_lan_addresses(&record.lan_addresses);

                let target = DialTarget {
                    host_id: &record.host_id,
                    lan_addresses: &lan_addresses,
                    lan_wss_urls: &record.lan_wss_urls,
                    relay: record.relay.as_ref(),
                    preferred_relay_url: preferred_relay.as_deref(),
                    preference: pref,
                };

                let dial_outcome = tokio::select! {
                    _ = wait_shutdown(&mut shutdown_rx) => break,

                    changed = foreground_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        if !*foreground_rx.borrow() {
                            debug!(host = %record.host_id.as_str(), "cancelled in-flight dial on background");
                        }

                        None
                    }

                    changed = dial_reset_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }

                        info!(
                            host = %record.host_id.as_str(),
                            elapsed_ms = dial_started.elapsed().as_millis() as u64,
                            "restarting in-flight dial after network or mode change"
                        );

                        retry_policy.reset_attempt();

                        None
                    }

                    res = race_dial_and_handshake(&target, &params) => Some(res),
                };

                let Some(dial_res) = dial_outcome else {
                    continue;
                };

                match dial_res {
                    Ok((ws, transport, host_hello, path, winning_relay_url)) => {
                        if let Some(ref url) = winning_relay_url {
                            *client.inner.last_winning_relay_url.lock() = Some(url.clone());
                        }

                        info!(
                            host = %record.host_id.as_str(),
                            ?path,
                            relay_url = winning_relay_url.as_deref().unwrap_or(""),
                            elapsed_ms = dial_started.elapsed().as_millis() as u64,
                            "connected to remote host"
                        );

                        retry_policy.on_connected();
                        client.apply_host_hello(host_hello).await;

                        let (channel, rx) = spawn_encrypted_channel(ws, transport);
                        drop(client);

                        Self::run_active_session(
                            &weak,
                            &mut lan_probe_rx,
                            channel,
                            rx,
                            path,
                            &mut shutdown_rx,
                        )
                        .await;
                    }
                    Err(err) => {
                        let elapsed_ms = dial_started.elapsed().as_millis() as u64;
                        let host = record.host_id.as_str();

                        let failure = match &err {
                            RemoteTransportError::DeviceRevoked => {
                                warn!(host, "remote host revoked this device");
                                DialFailureKind::DeviceRevoked
                            }
                            RemoteTransportError::VersionMismatch { host_major } => {
                                warn!(host, host_major, "remote protocol version mismatch");
                                DialFailureKind::VersionMismatch {
                                    host_major: *host_major,
                                }
                            }
                            RemoteTransportError::ClosedAfterPreface => {
                                DialFailureKind::ClosedAfterPreface
                            }
                            RemoteTransportError::HostOffline => DialFailureKind::HostOffline,
                            other => DialFailureKind::Unreachable {
                                message: other.to_string(),
                            },
                        };

                        let decision = retry_policy.record_failure(failure);
                        let delay = decision.retry_after_ms.map(Duration::from_millis);

                        match err {
                            RemoteTransportError::ClosedAfterPreface => {
                                warn!(
                                    host,
                                    consecutive_preface_drops = decision.consecutive_preface_drops,
                                    escalated_refused = matches!(
                                        decision.next_state,
                                        Some(HostConnectionState::Refused)
                                    ),
                                    elapsed_ms,
                                    "connection closed immediately after preface"
                                );
                            }
                            RemoteTransportError::HostOffline => {
                                warn!(
                                    host,
                                    elapsed_ms,
                                    retry_in_secs = delay.map_or(0, |d| d.as_secs()),
                                    "remote host offline on relay"
                                );
                            }
                            RemoteTransportError::DeviceRevoked
                            | RemoteTransportError::VersionMismatch { .. } => {}
                            other => {
                                warn!(
                                    host,
                                    error = %other,
                                    elapsed_ms,
                                    retry_in_secs = delay.map_or(0, |d| d.as_secs()),
                                    "remote dial failed"
                                );
                            }
                        }

                        if let Some(state) = decision.next_state {
                            client.set_state(state);
                        }

                        drop(client);
                        wait_for_retry(&wake_notify, delay, &mut shutdown_rx).await;
                    }
                }
            }
        });
    }

    async fn run_active_session(
        weak: &Weak<ClientInner>,
        lan_probe_rx: &mut watch::Receiver<u64>,
        mut channel: EncryptedChannel,
        mut rx: EncryptedChannelRx,
        mut path: RemoteConnectionPath,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) {
        if let Some(inner) = weak.upgrade() {
            Self { inner }.set_active_channel(channel.clone(), path);
        } else {
            channel.close(1000, "shutdown");
            return;
        }

        // Ignore network-change signals raised before this session connected so
        // an unreachable LAN probe does not run immediately after Relay wins.
        let _ = lan_probe_rx.borrow_and_update();

        let upgrade_timer = sleep(LAN_UPGRADE_INTERVAL);
        tokio::pin!(upgrade_timer);
        let mut upgrade_task: Option<UpgradeTask> = None;

        loop {
            tokio::select! {
                _ = wait_shutdown(shutdown_rx) => {
                    channel.close(1000, "shutdown");
                    break;
                }

                _ = &mut upgrade_timer, if path == RemoteConnectionPath::Relay && upgrade_task.is_none() => {
                    if !maybe_spawn_lan_upgrade(weak, upgrade_timer.as_mut(), &mut upgrade_task) {
                        channel.close(1000, "shutdown");
                        break;
                    }
                }

                changed = lan_probe_rx.changed(), if path == RemoteConnectionPath::Relay => {
                    if changed.is_ok()
                        && upgrade_task.is_none()
                        && !maybe_spawn_lan_upgrade(weak, upgrade_timer.as_mut(), &mut upgrade_task)
                    {
                        channel.close(1000, "shutdown");
                        break;
                    }
                }

                upgrade_res = async {
                    upgrade_task
                        .as_mut()
                        .expect("upgrade task guarded by select precondition")
                        .await
                }, if upgrade_task.is_some() => {
                    upgrade_task = None;

                    if let Ok(Some((new_ch, new_rx))) = upgrade_res {
                        let Some(inner) = weak.upgrade() else {
                            new_ch.close(1000, "shutdown");
                            channel.close(1000, "shutdown");
                            break;
                        };

                        let client = Self { inner };
                        info!(
                            host = %client.inner.host_id.as_str(),
                            "upgraded active session from Relay to LAN"
                        );

                        channel.close(1000, "upgraded to LAN");
                        channel = new_ch;
                        rx = new_rx;
                        path = RemoteConnectionPath::Lan;
                        client.set_active_channel(channel.clone(), path);
                    }
                }

                inbound = rx.recv() => {
                    let Some(inner) = weak.upgrade() else {
                        channel.close(1000, "shutdown");
                        break;
                    };

                    let client = Self { inner };

                    match inbound {
                        Some(ChannelInbound::Control(msg)) => {
                            client.handle_control_message(*msg).await;
                        }
                        Some(ChannelInbound::Binary { transfer_id, bytes }) => {
                            client.deliver_binary(transfer_id, bytes);
                        }
                        Some(
                            ChannelInbound::StreamData { .. }
                            | ChannelInbound::StreamWindowUpdate { .. }
                            | ChannelInbound::StreamClose { .. }
                            | ChannelInbound::StreamControl { .. },
                        ) => {}
                        Some(ChannelInbound::Closed(reason)) => {
                            info!(
                                host = %client.inner.host_id.as_str(),
                                ?path,
                                ?reason,
                                "active remote session closed"
                            );

                            if reason == ChannelCloseReason::DeviceRevoked {
                                client.set_state(HostConnectionState::Refused);
                            }

                            break;
                        }
                        None => {
                            info!(
                                host = %client.inner.host_id.as_str(),
                                ?path,
                                "active remote session stream ended"
                            );
                            break;
                        }
                    }
                }
            }
        }

        if let Some(task) = upgrade_task {
            task.abort();
        }

        if let Some(inner) = weak.upgrade() {
            let client = Self { inner };
            client.inner.active.lock().take();
            client.fail_all_waiters("connection closed");
        }
    }

    async fn try_lan_upgrade(&self) -> Option<(EncryptedChannel, EncryptedChannelRx)> {
        if self.network_preference() == NetworkPreference::RelayOnly {
            return None;
        }

        let record = self.inner.store.get(&self.inner.host_id)?;
        let lan_addresses = self.effective_lan_addresses(&record.lan_addresses);

        if lan_addresses.is_empty() && record.lan_wss_urls.is_empty() {
            return None;
        }

        let host_pub = record.host_public_key().ok()?;
        let params = self.build_handshake_params(host_pub).await?;

        let target = DialTarget {
            host_id: &record.host_id,
            lan_addresses: &lan_addresses,
            lan_wss_urls: &record.lan_wss_urls,
            relay: None,
            preferred_relay_url: None,
            preference: NetworkPreference::LanOnly,
        };

        let (ws, transport, host_hello, _, _) =
            race_dial_and_handshake(&target, &params).await.ok()?;
        self.apply_host_hello(host_hello).await;

        Some(spawn_encrypted_channel(ws, transport))
    }

    fn deliver_binary(&self, transfer_id: u64, bytes: Vec<u8>) {
        let waiter = {
            let mut waiters = self.inner.waiters.lock();

            if let Some(tx) = waiters.binaries.remove(&transfer_id) {
                Some((tx, bytes))
            } else {
                if waiters.early_binaries.len() < EARLY_BINARY_BUFFER_CAP {
                    waiters.early_binaries.insert(transfer_id, bytes);
                }
                None
            }
        };

        if let Some((tx, bytes)) = waiter {
            let _ = tx.send(bytes);
        }
    }

    async fn handle_control_message(&self, msg: RemoteControlMessage) {
        match msg {
            RemoteControlMessage::Response { id, result } => {
                if let Some(tx) = self.inner.waiters.lock().rpcs.remove(&id) {
                    let mapped = match result {
                        RemoteResponseResult::Ok { data } => Ok(data),
                        RemoteResponseResult::Err { error } => {
                            Err(RemoteTransportError::Rpc(error))
                        }
                    };

                    let _ = tx.send(mapped);
                }
            }
            RemoteControlMessage::Event { event } => {
                if let RemoteEvent::HostRenamed { ref host_name } = *event {
                    let _ = self
                        .inner
                        .store
                        .rename_async(self.inner.host_id.clone(), host_name.clone())
                        .await;
                }

                let _ = self.inner.events_tx.send(ClientHostEvent::RemoteEvent {
                    host_id: self.inner.host_id.clone(),
                    event,
                });
            }
            RemoteControlMessage::Request { .. } => {}
        }
    }

    fn set_state(&self, next: HostConnectionState) {
        let mut current = self.inner.state.lock();

        if *current != next {
            *current = next.clone();
            let _ = self.inner.events_tx.send(ClientHostEvent::StateChanged {
                host_id: self.inner.host_id.clone(),
                state: next,
            });
        }
    }

    fn fail_all_waiters(&self, reason: &str) {
        let (rpcs, binaries, early_binaries) = {
            let mut waiters = self.inner.waiters.lock();
            (
                mem::take(&mut waiters.rpcs),
                mem::take(&mut waiters.binaries),
                mem::take(&mut waiters.early_binaries),
            )
        };

        for (_, tx) in rpcs {
            let _ = tx.send(Err(RemoteTransportError::ChannelClosed(reason.to_string())));
        }

        drop(binaries);
        drop(early_binaries);
    }
}

fn maybe_spawn_lan_upgrade(
    weak: &Weak<ClientInner>,
    upgrade_timer: Pin<&mut Sleep>,
    upgrade_task: &mut Option<UpgradeTask>,
) -> bool {
    upgrade_timer.reset(TokioInstant::now() + LAN_UPGRADE_INTERVAL);

    let Some(inner) = weak.upgrade() else {
        return false;
    };

    let client = RemoteHostClient { inner };

    if client.network_preference() != NetworkPreference::RelayOnly {
        *upgrade_task = Some(tokio::spawn(async move { client.try_lan_upgrade().await }));
    }

    true
}

async fn await_rpc_timeout<T>(
    rx: oneshot::Receiver<T>,
    cancelled_msg: &str,
    on_timeout: impl FnOnce(),
) -> Result<T, RemoteTransportError> {
    match timeout(RPC_TIMEOUT, rx).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(RemoteTransportError::ChannelClosed(cancelled_msg.into())),
        Err(_) => {
            on_timeout();
            Err(RemoteTransportError::RequestTimeout)
        }
    }
}

async fn wait_for_retry(
    wake_notify: &Notify,
    delay: Option<Duration>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    match delay {
        Some(duration) => tokio::select! {
            _ = wait_shutdown(shutdown_rx) => {}

            _ = wake_notify.notified() => {}

            _ = sleep(duration) => {}
        },
        None => tokio::select! {
            _ = wait_shutdown(shutdown_rx) => {}

            _ = wake_notify.notified() => {}
        },
    }
}

enum CandidateResult {
    Lan(Result<HandshakenStream, RemoteTransportError>),
    Relay(Result<HandshakenStream, RemoteTransportError>),
}

/// Happy Eyeballs dialer: races all LAN endpoints immediately, then launches Relay candidates
/// with sticky-winner ordering and 250ms staggering (or immediately when an earlier relay fails).
async fn race_dial_and_handshake(
    target: &DialTarget<'_>,
    params: &HandshakeParams,
) -> Result<HandshakenStream, RemoteTransportError> {
    let has_lan_candidates = !target.lan_addresses.is_empty() || !target.lan_wss_urls.is_empty();
    let try_lan = target.preference != NetworkPreference::RelayOnly && has_lan_candidates;

    let relay_urls: Vec<String> = if target.preference != NetworkPreference::LanOnly {
        target
            .relay
            .map(|hint| ordered_relay_urls(hint, target.preferred_relay_url))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    if !try_lan && relay_urls.is_empty() {
        return Err(RemoteTransportError::Config(
            "No eligible LAN or Relay endpoints for current network mode".into(),
        ));
    }

    let mut join_set: JoinSet<CandidateResult> = JoinSet::new();

    if try_lan {
        for addr in target.lan_addresses {
            let ws_url = format!("ws://{addr}/v3");
            let params = params.clone();

            join_set.spawn(async move {
                CandidateResult::Lan(dial_lan_and_handshake(&ws_url, &params).await)
            });
        }

        for raw_wss in target.lan_wss_urls {
            let trimmed = raw_wss.trim();

            if trimmed.is_empty() {
                continue;
            }

            let ws_url = normalize_lan_wss_url(trimmed);
            let params = params.clone();

            join_set.spawn(async move {
                CandidateResult::Lan(dial_lan_and_handshake(&ws_url, &params).await)
            });
        }
    }

    let relay_access_key = target
        .relay
        .map(|r| r.access_key.clone())
        .unwrap_or_default();
    let mut next_relay_idx: usize = 0;
    let mut best_error: Option<RemoteTransportError> = None;

    let spawn_next_relay =
        |set: &mut JoinSet<CandidateResult>, idx: &mut usize, timer: Pin<&mut Sleep>| {
            let Some(relay_url) = relay_urls.get(*idx).cloned() else {
                return;
            };

            *idx += 1;
            let host_id = target.host_id.clone();
            let access_key = relay_access_key.clone();
            let params = params.clone();

            set.spawn(async move {
                CandidateResult::Relay(
                    dial_relay_and_handshake(&host_id, &relay_url, &access_key, &params).await,
                )
            });

            if *idx < relay_urls.len() {
                timer.reset(TokioInstant::now() + RELAY_STAGGER_DELAY);
            }
        };

    let relay_timer = sleep(LAN_HEAD_START);
    tokio::pin!(relay_timer);

    if !relay_urls.is_empty() && !try_lan {
        spawn_next_relay(&mut join_set, &mut next_relay_idx, relay_timer.as_mut());
    }

    loop {
        if join_set.is_empty() {
            if next_relay_idx < relay_urls.len() {
                spawn_next_relay(&mut join_set, &mut next_relay_idx, relay_timer.as_mut());
                continue;
            }

            return Err(best_error.unwrap_or_else(|| {
                RemoteTransportError::ChannelClosed("all connection attempts failed".into())
            }));
        }

        tokio::select! {
            _ = &mut relay_timer, if next_relay_idx < relay_urls.len() => {
                spawn_next_relay(&mut join_set, &mut next_relay_idx, relay_timer.as_mut());
            }

            finished = join_set.join_next() => match finished {
                Some(Ok(CandidateResult::Lan(Ok(winner)) | CandidateResult::Relay(Ok(winner)))) => {
                    join_set.abort_all();
                    return Ok(winner);
                }
                Some(Ok(CandidateResult::Relay(Err(err)))) => {
                    debug!(error = %err, "candidate relay connection failed");
                    best_error = Some(pick_higher_priority_error(best_error, err));

                    // Immediately fail over to the next relay candidate instead of waiting out the stagger delay.
                    spawn_next_relay(&mut join_set, &mut next_relay_idx, relay_timer.as_mut());
                }
                Some(Ok(CandidateResult::Lan(Err(err)))) => {
                    debug!(error = %err, "candidate LAN connection failed");
                    best_error = Some(pick_higher_priority_error(best_error, err));
                }
                Some(Err(_)) | None => {}
            },
        }
    }
}

async fn connect_ws_with_timeout<R>(
    request: R,
    dur: Duration,
    is_relay: bool,
    endpoint: &str,
    started: Instant,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, RemoteTransportError>
where
    R: IntoClientRequest + Unpin,
{
    let (ws, _) = timeout(dur, connect_async(request))
        .await
        .map_err(|_| {
            let elapsed_ms = started.elapsed().as_millis() as u64;

            if is_relay {
                warn!(relay_url = %endpoint, elapsed_ms, "relay WebSocket connect timed out");
            } else {
                debug!(endpoint = %endpoint, elapsed_ms, "LAN WebSocket connect timed out");
            }

            RemoteTransportError::HandshakeTimeout
        })?
        .map_err(|err| {
            let elapsed_ms = started.elapsed().as_millis() as u64;

            if is_relay {
                warn!(relay_url = %endpoint, error = %err, elapsed_ms, "relay WebSocket connect failed");
            } else {
                debug!(endpoint = %endpoint, error = %err, elapsed_ms, "LAN WebSocket connect failed");
            }

            RemoteTransportError::WebSocket(err.to_string())
        })?;

    Ok(ws)
}

async fn dial_lan_and_handshake(
    ws_url: &str,
    params: &HandshakeParams,
) -> Result<HandshakenStream, RemoteTransportError> {
    let started = Instant::now();
    let ws = connect_ws_with_timeout(ws_url, LAN_DIAL_TIMEOUT, false, ws_url, started).await?;
    let stream = params
        .run_handshake(ws, RemoteConnectionPath::Lan, None)
        .await?;

    debug!(
        endpoint = %ws_url,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "LAN handshake completed"
    );

    Ok(stream)
}

async fn dial_relay_and_handshake(
    host_id: &DeviceId,
    relay_url: &str,
    access_key: &str,
    params: &HandshakeParams,
) -> Result<HandshakenStream, RemoteTransportError> {
    let started = Instant::now();
    let ws_origin = to_ws_origin(relay_url)?;
    let url = format!("{ws_origin}/v3/client/{}", host_id.as_str());
    debug!(host = %host_id.as_str(), relay_url = %ws_origin, "connecting to relay");

    let mut request = url
        .into_client_request()
        .map_err(|err| RemoteTransportError::Config(err.to_string()))?;
    let auth = HeaderValue::from_str(&format!("Bearer {access_key}"))
        .map_err(|err| RemoteTransportError::Config(err.to_string()))?;
    request.headers_mut().insert("authorization", auth);

    let mut ws =
        connect_ws_with_timeout(request, RELAY_DIAL_TIMEOUT, true, &ws_origin, started).await?;

    debug!(
        host = %host_id.as_str(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "relay socket connected; awaiting host open frame"
    );

    // Wait for `{"t":"open"}` confirmation from the Relay before starting Noise.
    timeout(RELAY_OPEN_TIMEOUT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(frame) = serde_json::from_str::<RelayOpenFrame>(&text)
                        && frame.t == "open"
                    {
                        return Ok(());
                    }
                }
                Some(Ok(Message::Ping(data))) => {
                    let _ = ws.send(Message::Pong(data)).await;
                }
                Some(Ok(Message::Close(frame))) => {
                    if let Some(cf) = frame {
                        let code: u16 = cf.code.into();

                        debug!(
                            host = %host_id.as_str(),
                            code,
                            reason = %cf.reason,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "relay closed before open frame"
                        );

                        if classify_ws_close_code(code) == WsCloseKind::RelayQuotaExceeded {
                            return Err(RemoteTransportError::RelayQuotaExceeded);
                        }
                    }

                    return Err(RemoteTransportError::HostOffline);
                }
                Some(Err(err)) => return Err(RemoteTransportError::WebSocket(err.to_string())),
                None => return Err(RemoteTransportError::HostOffline),
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| {
        warn!(
            host = %host_id.as_str(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "timed out waiting for relay open frame"
        );
        RemoteTransportError::HostOffline
    })??;

    debug!(
        host = %host_id.as_str(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "relay open frame received; starting Noise handshake"
    );

    let stream = params
        .run_handshake(ws, RemoteConnectionPath::Relay, Some(relay_url.to_string()))
        .await?;

    debug!(
        host = %host_id.as_str(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "relay Noise handshake completed"
    );

    Ok(stream)
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&stopped| stopped).await;
}

fn bump_watch(tx: &watch::Sender<u64>) {
    tx.send_modify(|n| *n = n.wrapping_add(1));
}

fn transport_error_kind(err: &RemoteTransportError) -> DialErrorKind {
    match err {
        RemoteTransportError::VersionMismatch { .. } => DialErrorKind::VersionMismatch,
        RemoteTransportError::DeviceRevoked => DialErrorKind::DeviceRevoked,
        RemoteTransportError::ClosedAfterPreface => DialErrorKind::ClosedAfterPreface,
        RemoteTransportError::HostOffline => DialErrorKind::HostOffline,
        RemoteTransportError::RelayQuotaExceeded => DialErrorKind::RelayQuotaExceeded,
        RemoteTransportError::Config(_) => DialErrorKind::Config,
        RemoteTransportError::HandshakeTimeout | RemoteTransportError::RequestTimeout => {
            DialErrorKind::Timeout
        }
        _ => DialErrorKind::Transport,
    }
}

fn normalize_lan_wss_url(raw: &str) -> String {
    let base = to_ws_origin(raw).unwrap_or_else(|_| raw.trim().trim_end_matches('/').to_string());

    if base.ends_with("/v3") {
        base
    } else {
        format!("{base}/v3")
    }
}

fn pick_higher_priority_error(
    current: Option<RemoteTransportError>,
    candidate: RemoteTransportError,
) -> RemoteTransportError {
    match current {
        Some(existing)
            if dial_error_priority(transport_error_kind(&existing))
                >= dial_error_priority(transport_error_kind(&candidate)) =>
        {
            existing
        }
        _ => candidate,
    }
}
