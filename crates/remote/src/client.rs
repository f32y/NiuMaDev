//! Mobile/client connection manager: pairing, Happy Eyeballs racing, Relay->LAN upgrade, and RPCs.

use std::collections::HashMap;
use std::mem;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use nmd_protocol::chat::BlobRef;
use nmd_protocol::id::{BlobId, DeviceId, HtmlRenderId};
use nmd_protocol::remote::{
    REMOTE_PROTOCOL_MAJOR, RemoteBinaryTransferMeta, RemoteBlobPutResult, RemoteClientHello,
    RemoteCommand, RemoteConnectionPath, RemoteControlMessage, RemoteDevicePlatform, RemoteEvent,
    RemoteHostHello, RemoteRelayHint, RemoteResponseResult,
};
use nmd_remote_core::{DeviceKey, NoiseTransport, PairingUri};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio::sync::{Notify, broadcast, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::debug;

use crate::error::RemoteTransportError;
use crate::store::{PairedHostRecord, PairedHostStore};
use crate::utils::to_ws_origin;
use crate::ws_channel::{
    ChannelCloseReason, ChannelInbound, EncryptedChannel, EncryptedChannelRx,
    WS_CLOSE_HOST_OFFLINE, WS_CLOSE_RELAY_QUOTA, client_handshake, spawn_encrypted_channel,
};

const LAN_HEAD_START: Duration = Duration::from_millis(300);
const DIAL_TIMEOUT: Duration = Duration::from_secs(12);
const RELAY_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
const RPC_TIMEOUT: Duration = Duration::from_secs(20);
const LAN_UPGRADE_INTERVAL: Duration = Duration::from_secs(120);
const BACKOFF_SECS: &[u64] = &[1, 2, 4, 8, 15, 30];
const OFFLINE_BACKOFF_SECS: &[u64] = &[15, 20, 30];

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostConnectionState {
    Disconnected,
    Connecting,
    Reconnecting,
    Online { path: RemoteConnectionPath },
    Offline,
    Refused,
    VersionMismatch { host_major: u8 },
    Unreachable { message: String },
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

struct PendingWaiters {
    rpcs: HashMap<String, oneshot::Sender<Result<Value, RemoteTransportError>>>,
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
    active: Mutex<Option<ActiveChannelHandle>>,
    waiters: Mutex<PendingWaiters>,
    next_req_id: AtomicU64,
    events_tx: broadcast::Sender<ClientHostEvent>,
    foreground_tx: watch::Sender<bool>,
    wake_notify: Arc<Notify>,
    lan_probe_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Pairs with a desktop host using a `nmd://pair?v=3&...` URI over LAN / Relay Happy Eyeballs.
pub async fn pair_with_uri(
    device_key: &DeviceKey,
    identity: &ClientIdentityMeta,
    uri_str: &str,
) -> Result<PairedHostRecord, RemoteTransportError> {
    let uri = PairingUri::parse(uri_str)?;
    let now = now_ms();

    let hello = RemoteClientHello {
        device_name: identity.device_name.clone(),
        platform: identity.platform,
        app_version: identity.app_version.clone(),
        protocol_version: REMOTE_PROTOCOL_MAJOR,
        hello_ms: now.max(1),
    };

    let (_, _, host_hello, _) = race_dial_and_handshake(
        &uri.host_id,
        &uri.host_public_key,
        Some(&uri.psk),
        &uri.lan_addresses,
        uri.relay.as_ref(),
        NetworkPreference::Auto,
        device_key,
        &hello,
    )
    .await?;

    Ok(PairedHostRecord::from_pairing(
        &uri.host_public_key,
        &host_hello,
        now,
        hello.hello_ms,
    ))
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
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let inner = Arc::new(ClientInner {
            host_id,
            device_key,
            identity,
            store,
            preference: AtomicU8::new(preference as u8),
            state: Mutex::new(HostConnectionState::Disconnected),
            active: Mutex::new(None),
            waiters: Mutex::new(PendingWaiters {
                rpcs: HashMap::new(),
                binaries: HashMap::new(),
                early_binaries: HashMap::new(),
            }),
            next_req_id: AtomicU64::new(1),
            events_tx,
            foreground_tx,
            wake_notify: Arc::new(Notify::new()),
            lan_probe_notify: Arc::new(Notify::new()),
            shutdown_tx,
        });

        let client = Self { inner };

        client.spawn_connection_loop(foreground_rx, shutdown_rx);

        client
    }

    pub fn host_id(&self) -> &DeviceId {
        &self.inner.host_id
    }

    pub fn state(&self) -> HostConnectionState {
        self.inner.state.lock().clone()
    }

    pub fn set_network_preference(&self, pref: NetworkPreference) {
        self.inner.preference.store(pref as u8, Ordering::Relaxed);

        if let Some(active) = self.inner.active.lock().as_ref() {
            let incompatible = matches!(
                (pref, active.path),
                (NetworkPreference::LanOnly, RemoteConnectionPath::Relay)
                    | (NetworkPreference::RelayOnly, RemoteConnectionPath::Lan)
            );

            if incompatible {
                active.channel.close(1000, "network preference changed");
            }
        }

        self.inner.wake_notify.notify_one();
    }

    pub fn set_foreground(&self, foreground: bool) {
        let _ = self.inner.foreground_tx.send(foreground);

        if !foreground {
            if let Some(active) = self.inner.active.lock().take() {
                active.channel.close(1000, "backgrounded");
            }

            self.fail_all_waiters("application entered background");
            self.set_state(HostConnectionState::Disconnected);
        } else {
            self.inner.wake_notify.notify_one();
        }
    }

    pub fn network_changed(&self) {
        self.inner.wake_notify.notify_one();
        self.inner.lan_probe_notify.notify_one();
    }

    pub fn retry_now(&self) {
        if matches!(
            self.state(),
            HostConnectionState::Refused
                | HostConnectionState::Offline
                | HostConnectionState::Unreachable { .. }
                | HostConnectionState::Disconnected
        ) {
            self.inner.wake_notify.notify_one();
        }
    }

    pub fn shutdown(&self) {
        let _ = self.inner.shutdown_tx.send(true);

        if let Some(active) = self.inner.active.lock().take() {
            active.channel.close(1000, "shutdown");
        }

        self.fail_all_waiters("client shut down");
        self.inner.wake_notify.notify_one();
    }

    /// Sends a typed RPC command and awaits its JSON response payload.
    pub async fn request(&self, command: RemoteCommand) -> Result<Value, RemoteTransportError> {
        let channel = self
            .inner
            .active
            .lock()
            .as_ref()
            .map(|entry| entry.channel.clone())
            .ok_or_else(|| RemoteTransportError::ChannelClosed("host is not connected".into()))?;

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

        match timeout(RPC_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RemoteTransportError::ChannelClosed(
                "request cancelled".into(),
            )),
            Err(_) => {
                self.inner.waiters.lock().rpcs.remove(&id);

                Err(RemoteTransportError::RequestTimeout)
            }
        }
    }

    /// Uploads raw image bytes to the host using `BlobPutInit` + `BinaryChunk` framing.
    pub async fn upload_blob(
        &self,
        media_type: String,
        bytes: Vec<u8>,
    ) -> Result<BlobRef, RemoteTransportError> {
        let mut sha_hex = String::with_capacity(64);

        let digest = Sha256::digest(&bytes);

        for byte in digest {
            use std::fmt::Write;

            let _ = write!(&mut sha_hex, "{byte:02x}");
        }

        let byte_length = bytes.len() as u64;

        let init_val = self
            .request(RemoteCommand::BlobPutInit {
                media_type: media_type.clone(),
                byte_length,
                sha256: sha_hex.clone(),
            })
            .await?;

        let init: RemoteBlobPutResult = serde_json::from_value(init_val)
            .map_err(|err| RemoteTransportError::Core(err.into()))?;

        match init {
            RemoteBlobPutResult::AlreadyPresent { blob } => Ok(blob),
            RemoteBlobPutResult::UploadReady { transfer_id } => {
                let channel = self
                    .inner
                    .active
                    .lock()
                    .as_ref()
                    .map(|entry| entry.channel.clone())
                    .ok_or_else(|| {
                        RemoteTransportError::ChannelClosed(
                            "host disconnected during upload".into(),
                        )
                    })?;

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
        let meta_val = self.request(command).await?;

        let meta: RemoteBinaryTransferMeta = serde_json::from_value(meta_val)
            .map_err(|err| RemoteTransportError::Core(err.into()))?;

        let rx = {
            let mut waiters = self.inner.waiters.lock();

            if let Some(early) = waiters.early_binaries.remove(&meta.transfer_id) {
                return Ok((early, meta));
            }

            let (tx, rx) = oneshot::channel();

            waiters.binaries.insert(meta.transfer_id, tx);

            rx
        };

        match timeout(RPC_TIMEOUT, rx).await {
            Ok(Ok(bytes)) => Ok((bytes, meta)),
            Ok(Err(_)) => Err(RemoteTransportError::ChannelClosed(
                "binary transfer cancelled".into(),
            )),
            Err(_) => {
                self.inner.waiters.lock().binaries.remove(&meta.transfer_id);

                Err(RemoteTransportError::RequestTimeout)
            }
        }
    }

    fn spawn_connection_loop(
        &self,
        mut foreground_rx: watch::Receiver<bool>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let weak = Arc::downgrade(&self.inner);
        let wake_notify = Arc::clone(&self.inner.wake_notify);
        let lan_probe_notify = Arc::clone(&self.inner.lan_probe_notify);

        tokio::spawn(async move {
            let mut attempt: usize = 0;
            let mut consecutive_preface_drops: u32 = 0;

            loop {
                if *shutdown_rx.borrow() {
                    break;
                }

                if !*foreground_rx.borrow() {
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }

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

                client.set_state(if attempt == 0 {
                    HostConnectionState::Connecting
                } else {
                    HostConnectionState::Reconnecting
                });

                let Ok(hello_ms) = client
                    .inner
                    .store
                    .allocate_hello_ms_async(client.inner.host_id.clone(), now_ms())
                    .await
                else {
                    break;
                };

                let client_hello = RemoteClientHello {
                    device_name: client.inner.identity.device_name.clone(),
                    platform: client.inner.identity.platform,
                    app_version: client.inner.identity.app_version.clone(),
                    protocol_version: REMOTE_PROTOCOL_MAJOR,
                    hello_ms,
                };

                let pref =
                    NetworkPreference::from_u8(client.inner.preference.load(Ordering::Relaxed));

                let dial_res = race_dial_and_handshake(
                    &record.host_id,
                    &host_pub,
                    None,
                    &record.lan_addresses,
                    record.relay.as_ref(),
                    pref,
                    &client.inner.device_key,
                    &client_hello,
                )
                .await;

                match dial_res {
                    Ok((ws, transport, host_hello, path)) => {
                        attempt = 0;
                        consecutive_preface_drops = 0;

                        if let Ok(Some(updated)) = client
                            .inner
                            .store
                            .apply_host_hello_async(
                                client.inner.host_id.clone(),
                                host_hello,
                                now_ms(),
                            )
                            .await
                        {
                            let _ = client.inner.events_tx.send(ClientHostEvent::HostUpdated {
                                record: Box::new(updated),
                            });
                        }

                        let (channel, rx) = spawn_encrypted_channel(ws, transport);

                        drop(client);

                        Self::run_active_session(
                            &weak,
                            &lan_probe_notify,
                            channel,
                            rx,
                            path,
                            &mut shutdown_rx,
                        )
                        .await;
                    }
                    Err(RemoteTransportError::DeviceRevoked) => {
                        client.set_state(HostConnectionState::Refused);

                        drop(client);

                        wait_for_manual_retry(&wake_notify, &mut shutdown_rx).await;

                        attempt = 0;
                    }
                    Err(RemoteTransportError::VersionMismatch { host_major }) => {
                        client.set_state(HostConnectionState::VersionMismatch { host_major });

                        drop(client);

                        wait_for_manual_retry(&wake_notify, &mut shutdown_rx).await;

                        attempt = 0;
                    }
                    Err(RemoteTransportError::ClosedAfterPreface) => {
                        consecutive_preface_drops += 1;

                        if consecutive_preface_drops >= 2 {
                            client.set_state(HostConnectionState::Refused);

                            drop(client);

                            wait_for_manual_retry(&wake_notify, &mut shutdown_rx).await;

                            consecutive_preface_drops = 0;
                            attempt = 0;
                        } else {
                            drop(client);

                            let delay = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];

                            attempt = attempt.saturating_add(1);

                            sleep_or_wake(
                                &wake_notify,
                                Duration::from_secs(delay),
                                &mut shutdown_rx,
                            )
                            .await;
                        }
                    }
                    Err(RemoteTransportError::HostOffline) => {
                        consecutive_preface_drops = 0;

                        client.set_state(HostConnectionState::Offline);

                        drop(client);

                        let delay =
                            OFFLINE_BACKOFF_SECS[attempt.min(OFFLINE_BACKOFF_SECS.len() - 1)];

                        attempt = attempt.saturating_add(1);

                        sleep_or_wake(&wake_notify, Duration::from_secs(delay), &mut shutdown_rx)
                            .await;
                    }
                    Err(err) => {
                        consecutive_preface_drops = 0;

                        client.set_state(HostConnectionState::Unreachable {
                            message: err.to_string(),
                        });

                        drop(client);

                        let delay = BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)];

                        attempt = attempt.saturating_add(1);

                        sleep_or_wake(&wake_notify, Duration::from_secs(delay), &mut shutdown_rx)
                            .await;
                    }
                }
            }
        });
    }

    async fn run_active_session(
        weak: &Weak<ClientInner>,
        lan_probe_notify: &Notify,
        mut channel: EncryptedChannel,
        mut rx: EncryptedChannelRx,
        mut path: RemoteConnectionPath,
        shutdown_rx: &mut watch::Receiver<bool>,
    ) {
        if let Some(inner) = weak.upgrade() {
            let client = Self { inner };

            *client.inner.active.lock() = Some(ActiveChannelHandle {
                channel: channel.clone(),
                path,
            });

            client.set_state(HostConnectionState::Online { path });
        } else {
            channel.close(1000, "shutdown");

            return;
        }

        loop {
            let upgrade_wait = if path == RemoteConnectionPath::Relay {
                LAN_UPGRADE_INTERVAL
            } else {
                Duration::from_secs(3600)
            };

            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        channel.close(1000, "shutdown");

                        break;
                    }
                }

                _ = sleep(upgrade_wait), if path == RemoteConnectionPath::Relay => {
                    let Some(inner) = weak.upgrade() else {
                        channel.close(1000, "shutdown");

                        break;
                    };

                    let client = Self { inner };

                    if let Some((new_ch, new_rx)) = client.try_lan_upgrade().await {
                        channel.close(1000, "upgraded to LAN");

                        channel = new_ch;
                        rx = new_rx;
                        path = RemoteConnectionPath::Lan;

                        *client.inner.active.lock() = Some(ActiveChannelHandle {
                            channel: channel.clone(),
                            path,
                        });

                        client.set_state(HostConnectionState::Online { path });
                    }
                }

                _ = lan_probe_notify.notified(), if path == RemoteConnectionPath::Relay => {
                    let Some(inner) = weak.upgrade() else {
                        channel.close(1000, "shutdown");

                        break;
                    };

                    let client = Self { inner };

                    if let Some((new_ch, new_rx)) = client.try_lan_upgrade().await {
                        channel.close(1000, "upgraded to LAN");

                        channel = new_ch;
                        rx = new_rx;
                        path = RemoteConnectionPath::Lan;

                        *client.inner.active.lock() = Some(ActiveChannelHandle {
                            channel: channel.clone(),
                            path,
                        });

                        client.set_state(HostConnectionState::Online { path });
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
                            let waiter = {
                                let mut waiters = client.inner.waiters.lock();

                                if let Some(tx) = waiters.binaries.remove(&transfer_id) {
                                    Some((tx, bytes))
                                } else {
                                    if waiters.early_binaries.len() < 16 {
                                        waiters.early_binaries.insert(transfer_id, bytes);
                                    }

                                    None
                                }
                            };

                            if let Some((tx, bytes)) = waiter {
                                let _ = tx.send(bytes);
                            }
                        }
                        Some(ChannelInbound::Closed(reason)) => {
                            if reason == ChannelCloseReason::DeviceRevoked {
                                client.set_state(HostConnectionState::Refused);
                            }

                            break;
                        }
                        None => break,
                    }
                }
            }
        }

        if let Some(inner) = weak.upgrade() {
            let client = Self { inner };

            client.inner.active.lock().take();
            client.fail_all_waiters("connection closed");
        }
    }

    async fn try_lan_upgrade(&self) -> Option<(EncryptedChannel, EncryptedChannelRx)> {
        if NetworkPreference::from_u8(self.inner.preference.load(Ordering::Relaxed))
            == NetworkPreference::RelayOnly
        {
            return None;
        }

        let record = self.inner.store.get(&self.inner.host_id)?;

        if record.lan_addresses.is_empty() {
            return None;
        }

        let host_pub = record.host_public_key().ok()?;

        let hello_ms = self
            .inner
            .store
            .allocate_hello_ms_async(self.inner.host_id.clone(), now_ms())
            .await
            .ok()?;

        let hello = RemoteClientHello {
            device_name: self.inner.identity.device_name.clone(),
            platform: self.inner.identity.platform,
            app_version: self.inner.identity.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            hello_ms,
        };

        let (ws, transport, host_hello, _) = race_dial_and_handshake(
            &record.host_id,
            &host_pub,
            None,
            &record.lan_addresses,
            None,
            NetworkPreference::LanOnly,
            &self.inner.device_key,
            &hello,
        )
        .await
        .ok()?;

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

        Some(spawn_encrypted_channel(ws, transport))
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

async fn wait_for_manual_retry(wake_notify: &Notify, shutdown_rx: &mut watch::Receiver<bool>) {
    tokio::select! {
        _ = shutdown_rx.changed() => {}

        _ = wake_notify.notified() => {}
    }
}

async fn sleep_or_wake(
    wake_notify: &Notify,
    duration: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    tokio::select! {
        _ = shutdown_rx.changed() => {}

        _ = wake_notify.notified() => {}

        _ = sleep(duration) => {}
    }
}

type HandshakenStream = (
    WebSocketStream<MaybeTlsStream<TcpStream>>,
    NoiseTransport,
    RemoteHostHello,
    RemoteConnectionPath,
);

/// Happy Eyeballs dialer: races all LAN endpoints immediately, launching Relay after 300ms
/// (or immediately once all LAN attempts fail).
#[allow(clippy::too_many_arguments)]
async fn race_dial_and_handshake(
    host_id: &DeviceId,
    host_public_key: &[u8; 32],
    psk: Option<&[u8; 32]>,
    lan_addresses: &[String],
    relay: Option<&RemoteRelayHint>,
    preference: NetworkPreference,
    device_key: &DeviceKey,
    client_hello: &RemoteClientHello,
) -> Result<HandshakenStream, RemoteTransportError> {
    let try_lan = preference != NetworkPreference::RelayOnly && !lan_addresses.is_empty();
    let try_relay = preference != NetworkPreference::LanOnly && relay.is_some();

    if !try_lan && !try_relay {
        return Err(RemoteTransportError::Config(
            "No eligible LAN or Relay endpoints for current network mode".into(),
        ));
    }

    let mut join_set: JoinSet<Result<HandshakenStream, RemoteTransportError>> = JoinSet::new();

    if try_lan {
        for addr in lan_addresses {
            let ws_url = format!("ws://{addr}/v3");
            let dk = device_key.clone();
            let pub_key = *host_public_key;
            let psk_copy = psk.copied();
            let hello = client_hello.clone();

            join_set.spawn(async move {
                let (ws, _) = timeout(DIAL_TIMEOUT, connect_async(&ws_url))
                    .await
                    .map_err(|_| RemoteTransportError::HandshakeTimeout)?
                    .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

                let (ws, transport, host_hello) =
                    client_handshake(ws, &dk, &pub_key, psk_copy.as_ref(), &hello).await?;

                Ok((ws, transport, host_hello, RemoteConnectionPath::Lan))
            });
        }
    }

    let mut relay_launched = false;

    let relay_hint = relay.cloned();

    let mut best_error: Option<RemoteTransportError> = None;

    let spawn_relay = |set: &mut JoinSet<Result<HandshakenStream, RemoteTransportError>>| {
        if let Some(hint) = relay_hint.clone() {
            let hid = host_id.clone();
            let dk = device_key.clone();
            let pub_key = *host_public_key;
            let psk_copy = psk.copied();
            let hello = client_hello.clone();

            set.spawn(async move {
                dial_relay_and_handshake(&hid, &hint, &dk, &pub_key, psk_copy.as_ref(), &hello)
                    .await
            });
        }
    };

    if try_relay && !try_lan {
        spawn_relay(&mut join_set);

        relay_launched = true;
    }

    let relay_timer = sleep(LAN_HEAD_START);

    tokio::pin!(relay_timer);

    loop {
        if join_set.is_empty() {
            if try_relay && !relay_launched {
                spawn_relay(&mut join_set);

                relay_launched = true;

                continue;
            }

            return Err(best_error.unwrap_or_else(|| {
                RemoteTransportError::ChannelClosed("all connection attempts failed".into())
            }));
        }

        tokio::select! {
            _ = &mut relay_timer, if try_relay && !relay_launched => {
                spawn_relay(&mut join_set);

                relay_launched = true;
            }

            finished = join_set.join_next() => {
                match finished {
                    Some(Ok(Ok(winner))) => {
                        join_set.abort_all();

                        return Ok(winner);
                    }
                    Some(Ok(Err(err))) => {
                        debug!(error = %err, "candidate remote connection failed");

                        best_error = Some(pick_higher_priority_error(best_error, err));
                    }
                    Some(Err(_)) => {}
                    None => {}
                }
            }
        }
    }
}

async fn dial_relay_and_handshake(
    host_id: &DeviceId,
    relay: &RemoteRelayHint,
    device_key: &DeviceKey,
    host_public_key: &[u8; 32],
    psk: Option<&[u8; 32]>,
    client_hello: &RemoteClientHello,
) -> Result<HandshakenStream, RemoteTransportError> {
    let ws_origin = to_ws_origin(&relay.url)?;
    let url = format!("{ws_origin}/v3/client/{}", host_id.as_str());

    let mut request = url
        .into_client_request()
        .map_err(|err| RemoteTransportError::Config(err.to_string()))?;

    let auth = HeaderValue::from_str(&format!("Bearer {}", relay.access_key))
        .map_err(|err| RemoteTransportError::Config(err.to_string()))?;

    request.headers_mut().insert("authorization", auth);

    let (mut ws, _) = timeout(DIAL_TIMEOUT, connect_async(request))
        .await
        .map_err(|_| RemoteTransportError::HandshakeTimeout)?
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    // Wait for `{"t":"open"}` confirmation from Cloudflare HostRoom DO before starting Noise.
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

                        if code == WS_CLOSE_HOST_OFFLINE {
                            return Err(RemoteTransportError::HostOffline);
                        }

                        if code == WS_CLOSE_RELAY_QUOTA {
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
    .map_err(|_| RemoteTransportError::HostOffline)??;

    let (ws, transport, host_hello) =
        client_handshake(ws, device_key, host_public_key, psk, client_hello).await?;

    Ok((ws, transport, host_hello, RemoteConnectionPath::Relay))
}

fn error_priority(err: &RemoteTransportError) -> u8 {
    match err {
        RemoteTransportError::VersionMismatch { .. } => 7,
        RemoteTransportError::DeviceRevoked => 6,
        RemoteTransportError::ClosedAfterPreface => 5,
        RemoteTransportError::HostOffline => 4,
        RemoteTransportError::RelayQuotaExceeded => 3,
        RemoteTransportError::HandshakeTimeout => 2,
        _ => 1,
    }
}

fn pick_higher_priority_error(
    current: Option<RemoteTransportError>,
    candidate: RemoteTransportError,
) -> RemoteTransportError {
    match current {
        Some(existing) if error_priority(&existing) >= error_priority(&candidate) => existing,
        _ => candidate,
    }
}

fn now_ms() -> u64 {
    nmd_protocol::now_ms()
}
