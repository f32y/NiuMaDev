//! Mobile/client connection manager: pairing, Happy Eyeballs racing, Relay->LAN upgrade, and RPCs.

pub use nmd_remote_core::sync::ClientConnectionState as HostConnectionState;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::future::pending;
use std::io::{Read as _, Result as IoResult};
use std::path::{Path, PathBuf};
use std::pin::Pin;
#[cfg(feature = "host")]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use std::{mem, process};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::{SinkExt, StreamExt};
use gpui_tokio::run_blocking;
use nmd_base::id::{BlobId, DeviceId, HtmlRenderId, WorkspaceId};
use nmd_base::now_ms;
use nmd_protocol::chat::BlobRef;
use nmd_remote_core::protocol::{
    RELAY_HANDSHAKE_HEADER, RELAY_MAX_PIGGYBACK_BYTES, REMOTE_CAP_DUPLEX_V1, REMOTE_CAP_FS_V1,
    REMOTE_CAP_GIT_V1, REMOTE_CAP_MUTUAL_V1, REMOTE_CAP_MUX_V1, REMOTE_CAP_WORKBENCH_V1,
    REMOTE_PROTOCOL_MAJOR, RemoteBinaryTransferMeta, RemoteBlobPutResult, RemoteCatalogCursor,
    RemoteClientHello, RemoteCommand, RemoteConnectionPath, RemoteControlMessage,
    RemoteDevicePlatform, RemoteDirectPairOutcome, RemoteEvent, RemoteFileTransferDirection,
    RemoteFileTransferOpenResult, RemoteHostHello, RemoteHostOffer, RemoteInitialChatAttach,
    RemotePairingMode, RemoteRelayHint, RemoteResponseResult, RemoteResumeCursor,
};
use nmd_remote_core::sync::connection::{
    ConnectionRetryPolicy, DialFailureKind, ordered_relay_urls,
};
use nmd_remote_core::transport_policy::{
    DialErrorKind, EARLY_BINARY_BUFFER_CAP, HANDSHAKE_TIMEOUT_MS, LAN_DIAL_TIMEOUT_MS,
    LAN_HEAD_START_MS, RELAY_DIAL_TIMEOUT_MS, RELAY_OPEN_TIMEOUT_MS, RELAY_STAGGER_DELAY_MS,
    RELAY_TO_LAN_UPGRADE_INTERVAL_MS, RPC_TIMEOUT_MS, WS_CLOSE_PAIRING_FAILED, WsCloseKind,
    allocate_monotonic_hello_ms, classify_ws_close_code, dial_error_priority,
};
use nmd_remote_core::{
    ClientHandshakeMachine, DeviceKey, MAX_BINARY_TRANSFER_BYTES, NoiseHandshake, NoiseTransport,
    PREFACE_LEN, PairingUri, Preface, PrefaceType, STREAM_CLOSE_CANCELLED, STREAM_CLOSE_OK,
    StreamFlowController, build_noise_prologue, derive_device_id, encode_init_packet,
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::fs::{File as TokioFile, remove_file as remove_file_async};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant as TokioInstant, Sleep, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_tls_with_config};
use tracing::{debug, info, warn};
use wtransport::endpoint::ConnectOptions;
use wtransport::tls::Sha256Digest;
use wtransport::{ClientConfig as WtClientConfig, Endpoint as WtEndpoint};

use crate::error::RemoteTransportError;
#[cfg(feature = "host")]
use crate::host_service::{RemoteHostService, RpcSessionState};
use crate::relay_mux::{RelayQuicMuxPool, open_and_write_host_frames};
use crate::relay_ws_mux::{RelayWsMuxPool, WsMuxOpenError};
use crate::store::{PairedHostRecord, PairedHostStore};
use crate::tls_session_store::PersistentTlsSessionStore;
use crate::utils::{shared_tls_connector, to_ws_origin};
use crate::ws_channel::{
    ChannelCloseReason, ChannelInbound, EncryptedChannel, EncryptedChannelRx, QuicMuxBiStream,
    RawTransportSocket, WebTransportBiStream, client_finish_or_send_handshake,
    client_socket_handshake_with_timeout, spawn_encrypted_client_socket,
};

const LAN_HEAD_START: Duration = Duration::from_millis(LAN_HEAD_START_MS);
const RELAY_STAGGER_DELAY: Duration = Duration::from_millis(RELAY_STAGGER_DELAY_MS);
const LAN_DIAL_TIMEOUT: Duration = Duration::from_millis(LAN_DIAL_TIMEOUT_MS);
const RELAY_DIAL_TIMEOUT: Duration = Duration::from_millis(RELAY_DIAL_TIMEOUT_MS);
const RELAY_OPEN_TIMEOUT: Duration = Duration::from_millis(RELAY_OPEN_TIMEOUT_MS);
const RPC_TIMEOUT: Duration = Duration::from_millis(RPC_TIMEOUT_MS);
const LAN_UPGRADE_INTERVAL: Duration = Duration::from_millis(RELAY_TO_LAN_UPGRADE_INTERVAL_MS);
const FILE_STREAM_CHUNK_BYTES: usize = 32 * 1024;
const CLIENT_RESUME_MAX_AGE: Duration = Duration::from_secs(44);

static CLIENT_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Summary returned when a multiplexed file download or upload completes with verified SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTransferSummary {
    pub relative_path: String,
    pub byte_length: u64,
    pub sha256: String,
}

enum ClientStreamPacket {
    Data(Vec<u8>),
    WindowUpdate(u32),
    Close { code: u16, reason: String },
    Control,
}

type RpcWaiter = oneshot::Sender<Result<Value, RemoteTransportError>>;

type UpgradeTask = JoinHandle<Option<(EncryptedChannel, EncryptedChannelRx)>>;

type HandshakenStream = (
    RawTransportSocket,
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
        duplex_enabled: bool,
    ) -> RemoteClientHello {
        let mut capabilities = vec![
            REMOTE_CAP_MUX_V1.to_string(),
            REMOTE_CAP_MUTUAL_V1.to_string(),
            REMOTE_CAP_FS_V1.to_string(),
            REMOTE_CAP_GIT_V1.to_string(),
            REMOTE_CAP_WORKBENCH_V1.to_string(),
        ];

        if duplex_enabled {
            capabilities.push(REMOTE_CAP_DUPLEX_V1.to_string());
        }

        RemoteClientHello {
            device_name: self.device_name.clone(),
            platform: self.platform,
            app_version: self.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            hello_ms,
            capabilities,
            host_offer,
            catalog_cursor: None,
            resume: None,
            initial_attach: None,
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
    SessionResumed {
        host_id: DeviceId,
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
    #[serde(default)]
    hs: bool,
}

#[derive(Clone, Debug)]
struct ActiveResumeState {
    session_id: String,
    last_acked_seq: u64,
    disconnected_at: Option<Instant>,
}

/// Optional direct VPS Relay WebTransport endpoint override (primarily for loopback/custom setups).
#[derive(Clone, Debug)]
pub struct RelayWebTransportEndpoint {
    pub url: String,
    pub cert_hashes_b64url: Vec<String>,
}

struct ActiveChannelHandle {
    channel: EncryptedChannel,
    path: RemoteConnectionPath,
}

#[derive(Default)]
struct PendingWaiters {
    rpcs: HashMap<String, RpcWaiter>,
    streams: HashMap<u32, mpsc::UnboundedSender<ClientStreamPacket>>,
    early_streams: HashMap<u32, Vec<ClientStreamPacket>>,
}

#[derive(Default)]
struct ClientHandshakeState {
    relay_wt_endpoint: Option<RelayWebTransportEndpoint>,
    relay_quic_mux_pool: Option<RelayQuicMuxPool>,
    relay_ws_mux_pool: Option<RelayWsMuxPool>,
    session_resume: Option<ActiveResumeState>,
    catalog_cursor: Option<RemoteCatalogCursor>,
    initial_attach: Option<RemoteInitialChatAttach>,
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
    handshake_state: Mutex<ClientHandshakeState>,
    active: Mutex<Option<ActiveChannelHandle>>,
    waiters: Mutex<PendingWaiters>,
    next_req_id: AtomicU64,
    events_tx: broadcast::Sender<ClientHostEvent>,
    foreground_tx: watch::Sender<bool>,
    wake_notify: Arc<Notify>,
    dial_reset_tx: watch::Sender<u64>,
    lan_probe_tx: watch::Sender<u64>,
    shutdown_tx: watch::Sender<bool>,
    #[cfg(feature = "host")]
    duplex_host: Mutex<Option<RemoteHostService>>,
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
        sock: RawTransportSocket,
        path: RemoteConnectionPath,
        relay_url: Option<String>,
    ) -> Result<HandshakenStream, RemoteTransportError> {
        let (sock, transport, host_hello) = client_socket_handshake_with_timeout(
            sock,
            &self.device_key,
            &self.host_public_key,
            self.psk.as_ref(),
            &self.client_hello,
            self.timeout,
        )
        .await?;

        Ok((sock, transport, host_hello, path, relay_url))
    }
}

struct DialTarget<'a> {
    host_id: &'a DeviceId,
    lan_addresses: &'a [String],
    lan_wss_urls: &'a [String],
    relay: Option<&'a RemoteRelayHint>,
    preferred_relay_url: Option<&'a str>,
    relay_wt: Option<&'a RelayWebTransportEndpoint>,
    relay_quic_mux: Option<&'a RelayQuicMuxPool>,
    relay_ws_mux: Option<&'a RelayWsMuxPool>,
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

    let target = DialTarget {
        host_id: &uri.host_id,
        lan_addresses: &uri.lan_addresses,
        lan_wss_urls: &uri.lan_wss_urls,
        relay: uri.relay.as_ref(),
        preferred_relay_url: None,
        relay_wt: None,
        relay_quic_mux: None,
        relay_ws_mux: None,
        preference: NetworkPreference::Auto,
    };

    let params = HandshakeParams {
        device_key: device_key.clone(),
        host_public_key: uri.host_public_key,
        psk: Some(uri.psk),
        client_hello: identity.to_client_hello(hello_ms, effective_offer, false),
        timeout: Duration::from_millis(HANDSHAKE_TIMEOUT_MS),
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

/// Reachability endpoints for one-click direct mutual pairing with a discovered online computer.
#[derive(Clone, Debug)]
pub struct DirectPairTarget {
    pub host_id: DeviceId,
    pub lan_addresses: Vec<String>,
    pub relay: Option<RemoteRelayHint>,
}

/// Performs a zero-link `Noise_XX` direct mutual pairing handshake against an online computer
/// discovered via Relay `GET /v4/hosts` or LAN mDNS.
pub async fn pair_direct_mutual(
    device_key: &DeviceKey,
    identity: &ClientIdentityMeta,
    host_offer: RemoteHostOffer,
    target: &DirectPairTarget,
) -> Result<MutualPairingOutcome, RemoteTransportError> {
    let mut ws = dial_direct_pair_socket(target).await?;
    let handshake_step_timeout = Duration::from_millis(HANDSHAKE_TIMEOUT_MS);

    // 1. Noise_XX 3-message handshake (1.5 RTT) with v4 7-byte header prepended to msg1.
    let offer = Preface::direct_pairing_offer();
    let offer_bytes = offer.encode();
    let prologue = build_noise_prologue(PrefaceType::DirectPairing, &offer_bytes)?;

    let mut handshake = NoiseHandshake::initiator_xx(device_key, &prologue)?;

    let msg1 = handshake.write_message(&[])?;
    let init_packet = encode_init_packet(offer, &msg1);
    ws.send(Message::Binary(init_packet.into()))
        .await
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    let msg2 = read_direct_pair_binary(&mut ws, handshake_step_timeout, true).await?;

    if msg2.len() == PREFACE_LEN
        && let Ok(rejected) = Preface::decode(&msg2)
        && rejected.ty == PrefaceType::Rejected
    {
        return Err(RemoteTransportError::VersionMismatch {
            host_major: rejected.major,
        });
    }

    let _ = handshake.read_message(&msg2)?;

    let host_pub = handshake.remote_static_public()?;
    let derived_host_id = derive_device_id(&host_pub);

    if derived_host_id != target.host_id {
        let _ = ws.close(None).await;
        return Err(RemoteTransportError::PairingRejected(
            "remote computer identity did not match expected host ID".into(),
        ));
    }

    let now = now_ms();
    let hello_ms = allocate_monotonic_hello_ms(0, now);
    let client_hello = identity.to_client_hello(hello_ms, Some(host_offer), false);
    let hello_json = serde_json::to_vec(&client_hello)
        .map_err(|err| RemoteTransportError::Config(err.to_string()))?;

    let msg3 = handshake.write_message(&hello_json)?;
    ws.send(Message::Binary(msg3.into()))
        .await
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    let mut transport = handshake.into_transport()?;

    // 3. Await the encrypted pairing outcome from the remote computer.
    let outcome_ct = read_direct_pair_binary(&mut ws, handshake_step_timeout, true).await?;
    let outcome_raw = transport.decrypt(&outcome_ct)?;

    let outcome: RemoteDirectPairOutcome = serde_json::from_slice(&outcome_raw).map_err(|err| {
        RemoteTransportError::ChannelClosed(format!("invalid pairing reply: {err}"))
    })?;

    let _ = ws.close(None).await;

    if !outcome.accepted {
        return Err(RemoteTransportError::PairingRejected(
            outcome
                .reason
                .unwrap_or_else(|| "pairing rejected by remote computer".to_string()),
        ));
    }

    let Some(host_hello) = outcome.host_hello else {
        return Err(RemoteTransportError::ChannelClosed(
            "remote computer accepted pairing without host metadata".into(),
        ));
    };

    if host_hello.host_id != target.host_id {
        return Err(RemoteTransportError::PairingRejected(
            "remote host metadata ID mismatch".into(),
        ));
    }

    let mutual_accepted = host_hello.mutual_accepted;
    let outbound_host = PairedHostRecord::from_pairing(&host_pub, &host_hello, now, hello_ms);

    Ok(MutualPairingOutcome {
        outbound_host,
        host_public_key: host_pub,
        host_hello,
        mutual_accepted,
    })
}

async fn dial_direct_pair_socket(
    target: &DirectPairTarget,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, RemoteTransportError> {
    let mut last_err = None;

    // Dial sequentially (LAN first, then Relay) so at most one DirectPairing handshake reaches
    // the remote host's single-flight approval modal.
    for addr in &target.lan_addresses {
        let ws_url = format!("ws://{addr}/v4");
        let started = Instant::now();

        match connect_ws_with_timeout(&ws_url, LAN_DIAL_TIMEOUT, false, &ws_url, started).await {
            Ok(ws) => return Ok(ws),
            Err(err) => last_err = Some(err),
        }
    }

    if let Some(relay) = target.relay.as_ref() {
        for relay_url in ordered_relay_urls(relay, None) {
            match dial_relay_raw_ws(&target.host_id, &relay_url, &relay.access_key, None).await {
                Ok((ws, _)) => return Ok(ws),
                Err(err) => last_err = Some(err),
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        RemoteTransportError::Config("no LAN or Relay address available for direct pairing".into())
    }))
}

async fn read_direct_pair_binary(
    ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    wait: Duration,
    after_preface: bool,
) -> Result<Vec<u8>, RemoteTransportError> {
    timeout(wait, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Binary(bytes))) => return Ok(bytes.to_vec()),
                Some(Ok(Message::Ping(payload))) => {
                    let _ = ws.send(Message::Pong(payload)).await;
                }
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Text(_))) => {}
                Some(Ok(Message::Close(frame))) => {
                    if let Some(cf) = frame {
                        let code: u16 = cf.code.into();
                        let reason = cf.reason.to_string();

                        if code == WS_CLOSE_PAIRING_FAILED {
                            return Err(RemoteTransportError::PairingRejected(
                                if reason.is_empty() {
                                    "pairing rejected".to_string()
                                } else {
                                    reason
                                },
                            ));
                        }

                        if classify_ws_close_code(code) == WsCloseKind::HostOffline {
                            return Err(RemoteTransportError::HostOffline);
                        }
                    }

                    return Err(if after_preface {
                        RemoteTransportError::ClosedAfterPreface
                    } else {
                        RemoteTransportError::ChannelClosed(
                            "connection closed during direct pairing".into(),
                        )
                    });
                }
                Some(Err(err)) => return Err(RemoteTransportError::WebSocket(err.to_string())),
                None => {
                    return Err(if after_preface {
                        RemoteTransportError::ClosedAfterPreface
                    } else {
                        RemoteTransportError::ChannelClosed(
                            "connection closed during direct pairing".into(),
                        )
                    });
                }
                Some(Ok(Message::Frame(_))) => {}
            }
        }
    })
    .await
    .map_err(|_| RemoteTransportError::HandshakeTimeout)?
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
            handshake_state: Mutex::new(ClientHandshakeState::default()),
            active: Mutex::new(None),
            waiters: Mutex::new(PendingWaiters::default()),
            next_req_id: AtomicU64::new(1),
            events_tx,
            foreground_tx,
            wake_notify: Arc::new(Notify::new()),
            dial_reset_tx,
            lan_probe_tx,
            shutdown_tx,
            #[cfg(feature = "host")]
            duplex_host: Mutex::new(None),
        });
        let client = Self { inner };
        client.spawn_connection_loop(foreground_rx, dial_reset_rx, lan_probe_rx, shutdown_rx);

        client
    }

    pub fn host_id(&self) -> &DeviceId {
        &self.inner.host_id
    }

    /// Sets the cached catalog cursor sent in `RemoteClientHello` for incremental reconnect deltas.
    pub fn set_catalog_cursor(&self, cursor: Option<RemoteCatalogCursor>) {
        self.inner.handshake_state.lock().catalog_cursor = cursor;
    }

    /// Sets an optional read-only chat attach intent piggybacked in `RemoteClientHello` (`msg1`).
    pub fn set_initial_attach(&self, attach: Option<RemoteInitialChatAttach>) {
        self.inner.handshake_state.lock().initial_attach = attach;
    }

    /// Configures an explicit VPS Relay WebTransport endpoint (e.g., custom port or self-signed hash).
    pub fn set_relay_webtransport_endpoint(&self, endpoint: Option<RelayWebTransportEndpoint>) {
        self.inner.handshake_state.lock().relay_wt_endpoint = endpoint;
    }

    /// Attaches a shared [`RelayQuicMuxPool`] so multiple remote hosts behind the same VPS Relay
    /// reuse one persistent `nmd-relay-v4` QUIC connection with TLS 1.3 0-RTT Early Data.
    pub fn set_relay_quic_mux_pool(&self, pool: Option<RelayQuicMuxPool>) {
        self.inner.handshake_state.lock().relay_quic_mux_pool = pool;
    }

    /// Attaches a shared [`RelayWsMuxPool`] so multiple remote hosts behind the same VPS Relay
    /// multiplex over one persistent `/v4/client/mux` WebSocket when UDP/QUIC is unavailable.
    pub fn set_relay_ws_mux_pool(&self, pool: Option<RelayWsMuxPool>) {
        self.inner.handshake_state.lock().relay_ws_mux_pool = pool;
    }

    /// Returns the currently tracked host session ID and last acknowledged event sequence number.
    pub fn resume_cursor(&self) -> Option<RemoteResumeCursor> {
        self.inner
            .handshake_state
            .lock()
            .session_resume
            .as_ref()
            .map(|r| RemoteResumeCursor {
                session_id: r.session_id.clone(),
                last_acked_seq: r.last_acked_seq,
            })
    }

    /// Binds a local [`RemoteHostService`] so this outbound client channel negotiates `duplex.v1`
    /// and serves symmetric reverse RPCs sent by the remote peer over the same Noise connection.
    #[cfg(feature = "host")]
    pub fn set_duplex_host(&self, host: Option<RemoteHostService>) {
        *self.inner.duplex_host.lock() = host;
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

    async fn apply_host_hello(&self, host_hello: RemoteHostHello) -> bool {
        let resumed = host_hello.resumed;

        {
            let mut hs_state = self.inner.handshake_state.lock();

            if resumed {
                if let Some(state) = hs_state.session_resume.as_mut() {
                    if let Some(sid) = host_hello.session_id.as_ref() {
                        state.session_id = sid.clone();
                    }
                    state.disconnected_at = None;
                } else if let Some(sid) = host_hello.session_id.clone() {
                    hs_state.session_resume = Some(ActiveResumeState {
                        session_id: sid,
                        last_acked_seq: 0,
                        disconnected_at: None,
                    });
                }
            } else {
                hs_state.session_resume =
                    host_hello
                        .session_id
                        .clone()
                        .map(|session_id| ActiveResumeState {
                            session_id,
                            last_acked_seq: 0,
                            disconnected_at: None,
                        });
            }
        }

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

        resumed
    }

    async fn build_handshake_params(
        &self,
        host_public_key: [u8; 32],
        allow_resume: bool,
    ) -> Option<HandshakeParams> {
        let hello_ms = self
            .inner
            .store
            .allocate_hello_ms_async(self.inner.host_id.clone(), now_ms())
            .await
            .ok()?;

        #[cfg(feature = "host")]
        let duplex_enabled = self.inner.duplex_host.lock().is_some();
        #[cfg(not(feature = "host"))]
        let duplex_enabled = false;

        let mut client_hello = self
            .inner
            .identity
            .to_client_hello(hello_ms, None, duplex_enabled);

        {
            let hs_state = self.inner.handshake_state.lock();
            client_hello.catalog_cursor = hs_state.catalog_cursor.clone();
            client_hello.initial_attach = hs_state.initial_attach.clone();

            if allow_resume
                && let Some(state) = hs_state.session_resume.as_ref()
                && state
                    .disconnected_at
                    .is_some_and(|at| at.elapsed() <= CLIENT_RESUME_MAX_AGE)
            {
                client_hello.resume = Some(RemoteResumeCursor {
                    session_id: state.session_id.clone(),
                    last_acked_seq: state.last_acked_seq,
                });
            }
        }

        Some(HandshakeParams {
            device_key: self.inner.device_key.clone(),
            host_public_key,
            psk: None,
            client_hello,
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
            channel.trigger_liveness_probe();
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

    /// Uploads raw image bytes to the host using `BlobPutInit` + a flow-controlled multiplexed stream.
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
            RemoteBlobPutResult::UploadReady {
                stream_id,
                window_bytes,
            } => {
                let channel = self.active_channel("host disconnected during upload")?;
                let mut rx = self.register_stream_receiver(stream_id);
                let mut flow = StreamFlowController::new(window_bytes, window_bytes / 4);
                let mut offset = 0usize;

                while offset < bytes.len() {
                    let desired = (bytes.len() - offset).min(FILE_STREAM_CHUNK_BYTES);
                    let granted = flow.take_send_budget(desired);

                    if granted == 0 {
                        let pkt = timeout(RPC_TIMEOUT, rx.recv())
                            .await
                            .map_err(|_| {
                                self.inner.waiters.lock().streams.remove(&stream_id);
                                RemoteTransportError::RequestTimeout
                            })?
                            .ok_or_else(|| {
                                self.inner.waiters.lock().streams.remove(&stream_id);
                                RemoteTransportError::ChannelClosed(
                                    "blob upload stream closed unexpectedly".into(),
                                )
                            })?;

                        match pkt {
                            ClientStreamPacket::WindowUpdate(credit) => {
                                flow.apply_remote_credit(credit)?;
                            }
                            ClientStreamPacket::Close { code, reason } => {
                                self.inner.waiters.lock().streams.remove(&stream_id);

                                let msg = if reason.is_empty() {
                                    format!("blob upload aborted (code {code})")
                                } else {
                                    reason
                                };

                                return Err(RemoteTransportError::ChannelClosed(msg));
                            }
                            ClientStreamPacket::Data(_) | ClientStreamPacket::Control => {}
                        }

                        continue;
                    }

                    let chunk = bytes[offset..offset + granted].to_vec();

                    if let Err(err) = channel.send_stream_data(stream_id, chunk).await {
                        self.inner.waiters.lock().streams.remove(&stream_id);
                        return Err(err);
                    }

                    offset += granted;
                }

                if let Err(err) = channel
                    .send_stream_close(stream_id, STREAM_CLOSE_OK, sha_hex.clone())
                    .await
                {
                    self.inner.waiters.lock().streams.remove(&stream_id);
                    return Err(err);
                }

                // Await host SHA-256 verification and persistence confirmation before returning.
                let ack = loop {
                    let pkt = timeout(RPC_TIMEOUT, rx.recv())
                        .await
                        .map_err(|_| {
                            self.inner.waiters.lock().streams.remove(&stream_id);
                            RemoteTransportError::RequestTimeout
                        })?
                        .ok_or_else(|| {
                            self.inner.waiters.lock().streams.remove(&stream_id);
                            RemoteTransportError::ChannelClosed(
                                "blob upload closed before host confirmation".into(),
                            )
                        })?;

                    match pkt {
                        ClientStreamPacket::Close { code, reason } => break (code, reason),
                        ClientStreamPacket::WindowUpdate(_)
                        | ClientStreamPacket::Data(_)
                        | ClientStreamPacket::Control => {}
                    }
                };

                self.inner.waiters.lock().streams.remove(&stream_id);

                if ack.0 != STREAM_CLOSE_OK {
                    let msg = if ack.1.is_empty() {
                        format!("blob upload rejected (code {})", ack.0)
                    } else {
                        ack.1
                    };

                    return Err(RemoteTransportError::ChannelClosed(msg));
                }

                Ok(BlobRef {
                    blob_id: BlobId::from(sha_hex),
                    media_type,
                    byte_length,
                })
            }
        }
    }

    /// Downloads a blob from the host via `BlobGet` over a multiplexed stream.
    pub async fn download_blob(
        &self,
        blob_id: BlobId,
    ) -> Result<(Vec<u8>, RemoteBinaryTransferMeta), RemoteTransportError> {
        self.download_binary(RemoteCommand::BlobGet { blob_id })
            .await
    }

    /// Downloads an HTML render document from the host via `HtmlRenderGet` over a multiplexed stream.
    pub async fn download_html_render(
        &self,
        render_id: HtmlRenderId,
    ) -> Result<(Vec<u8>, RemoteBinaryTransferMeta), RemoteTransportError> {
        self.download_binary(RemoteCommand::HtmlRenderGet { render_id })
            .await
    }

    /// Streams a remote workspace file directly to `dest_path` over a multiplexed stream with
    /// credit flow control, optional cancellation, and SHA-256 verification.
    pub async fn download_workspace_file(
        &self,
        workspace_id: WorkspaceId,
        relative_path: String,
        dest_path: PathBuf,
        mut cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Result<FileTransferSummary, RemoteTransportError> {
        let open: RemoteFileTransferOpenResult = self
            .request_json(RemoteCommand::FileTransferOpen {
                workspace_id,
                relative_path,
                direction: RemoteFileTransferDirection::Download,
                byte_length: None,
                expected_sha256: None,
            })
            .await?;

        let stream_id = open.stream_id;
        let channel = self.active_channel("host disconnected before download start")?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.inner.waiters.lock().streams.insert(stream_id, tx);

        let temp_path = make_sibling_temp_path(&dest_path, "nmd-dl");

        let std_file = match create_temp_file_with_parents(&temp_path).await {
            Ok(f) => f,
            Err(err) => {
                self.inner.waiters.lock().streams.remove(&stream_id);
                let _ = channel
                    .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "local file error")
                    .await;
                return Err(err);
            }
        };

        if let Err(err) = channel
            .send_stream_control(stream_id, b"start".to_vec())
            .await
        {
            self.inner.waiters.lock().streams.remove(&stream_id);
            let _ = remove_file_async(&temp_path).await;
            return Err(err);
        }

        let mut file = Some(TokioFile::from_std(std_file));
        let mut flow = StreamFlowController::new(open.window_bytes, open.window_bytes / 4);
        let mut hasher = Sha256::new();
        let mut received: u64 = 0;

        let outcome: Result<String, RemoteTransportError> = loop {
            if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                let _ = channel
                    .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "cancelled")
                    .await;
                break Err(RemoteTransportError::ChannelClosed(
                    "file download cancelled".into(),
                ));
            }

            let next_pkt = tokio::select! {
                biased;

                _ = wait_cancel(&mut cancel_rx), if cancel_rx.is_some() => {
                    let _ = channel
                        .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "cancelled")
                        .await;
                    break Err(RemoteTransportError::ChannelClosed("file download cancelled".into()));
                }

                pkt = rx.recv() => pkt,
            };

            match next_pkt {
                Some(ClientStreamPacket::Data(bytes)) => {
                    received = received.saturating_add(bytes.len() as u64);

                    if received > open.byte_length {
                        let _ = channel
                            .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "size overflow")
                            .await;
                        break Err(RemoteTransportError::ChannelClosed(
                            "download exceeded declared byte length".into(),
                        ));
                    }

                    if flow.record_received(bytes.len()).is_err() {
                        let _ = channel
                            .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "window overflow")
                            .await;
                        break Err(RemoteTransportError::ChannelClosed(
                            "download exceeded stream credit window".into(),
                        ));
                    }

                    hasher.update(&bytes);

                    if let Some(ref mut f) = file
                        && let Err(err) = f.write_all(&bytes).await
                    {
                        let _ = channel
                            .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "write failed")
                            .await;
                        break Err(RemoteTransportError::Io(err));
                    }

                    if let Some(refill) = flow.release_consumed(bytes.len())
                        && let Err(err) = channel.send_stream_window_update(stream_id, refill).await
                    {
                        break Err(err);
                    }
                }
                Some(ClientStreamPacket::Close { code, reason }) => {
                    if code != STREAM_CLOSE_OK {
                        break Err(RemoteTransportError::ChannelClosed(format!(
                            "remote download failed ({code}): {reason}"
                        )));
                    }

                    if let Some(ref mut f) = file
                        && let Err(err) = f.flush().await
                    {
                        break Err(RemoteTransportError::Io(err));
                    }

                    if received != open.byte_length {
                        break Err(RemoteTransportError::ChannelClosed(format!(
                            "download truncated: got {received} of {} bytes",
                            open.byte_length
                        )));
                    }

                    let actual_sha = format_sha256_hex(&hasher.finalize());
                    let remote_sha = reason.trim();

                    if !remote_sha.is_empty() && !actual_sha.eq_ignore_ascii_case(remote_sha) {
                        break Err(RemoteTransportError::ChannelClosed(
                            "download SHA-256 verification failed".into(),
                        ));
                    }

                    break Ok(actual_sha);
                }
                Some(ClientStreamPacket::WindowUpdate(_) | ClientStreamPacket::Control) => {}
                None => {
                    break Err(RemoteTransportError::ChannelClosed(
                        "connection closed during file download".into(),
                    ));
                }
            }
        };

        self.inner.waiters.lock().streams.remove(&stream_id);
        drop(file.take());

        let sha256 = match outcome {
            Ok(hash) => hash,
            Err(err) => {
                let _ = remove_file_async(&temp_path).await;
                return Err(err);
            }
        };

        let temp_move = temp_path.clone();
        let dest_move = dest_path.clone();

        run_blocking(move || {
            if let Err(err) = fs::rename(&temp_move, &dest_move) {
                let _ = fs::remove_file(&dest_move);
                fs::rename(&temp_move, &dest_move).map_err(|_| err)
            } else {
                Ok(())
            }
        })
        .await
        .map_err(|err| RemoteTransportError::Storage(err.to_string()))??;

        Ok(FileTransferSummary {
            relative_path: open.relative_path,
            byte_length: open.byte_length,
            sha256,
        })
    }

    /// Streams a local file at `src_path` to a remote workspace over a multiplexed stream with
    /// credit flow control, optional cancellation, and end-to-end SHA-256 verification.
    pub async fn upload_workspace_file(
        &self,
        workspace_id: WorkspaceId,
        relative_path: String,
        src_path: PathBuf,
        mut cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Result<FileTransferSummary, RemoteTransportError> {
        let hash_path = src_path.clone();
        let (byte_length, sha256) = run_blocking(move || hash_local_file_streaming(&hash_path))
            .await
            .map_err(|err| RemoteTransportError::Storage(err.to_string()))??;

        let open: RemoteFileTransferOpenResult = self
            .request_json(RemoteCommand::FileTransferOpen {
                workspace_id,
                relative_path,
                direction: RemoteFileTransferDirection::Upload,
                byte_length: Some(byte_length),
                expected_sha256: Some(sha256.clone()),
            })
            .await?;

        let stream_id = open.stream_id;
        let channel = self.active_channel("host disconnected before upload start")?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        self.inner.waiters.lock().streams.insert(stream_id, tx);

        let mut file = match TokioFile::open(&src_path).await {
            Ok(f) => f,
            Err(err) => {
                self.inner.waiters.lock().streams.remove(&stream_id);
                let _ = channel
                    .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "source unreadable")
                    .await;
                return Err(RemoteTransportError::Io(err));
            }
        };

        let mut flow = StreamFlowController::new(open.window_bytes, open.window_bytes / 4);
        let mut buf = vec![0u8; FILE_STREAM_CHUNK_BYTES];

        let send_result: Result<(), RemoteTransportError> = loop {
            if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                let _ = channel
                    .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "cancelled")
                    .await;
                break Err(RemoteTransportError::ChannelClosed(
                    "file upload cancelled".into(),
                ));
            }

            let read_len = match file.read(&mut buf).await {
                Ok(0) => break Ok(()),
                Ok(n) => n,
                Err(err) => {
                    let _ = channel
                        .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "read failed")
                        .await;
                    break Err(RemoteTransportError::Io(err));
                }
            };

            let mut offset = 0usize;

            while offset < read_len {
                let granted = flow.take_send_budget(read_len - offset);

                if granted == 0 {
                    let next_pkt = tokio::select! {
                        biased;

                        _ = wait_cancel(&mut cancel_rx), if cancel_rx.is_some() => {
                            let _ = channel
                                .send_stream_close(stream_id, STREAM_CLOSE_CANCELLED, "cancelled")
                                .await;
                            self.inner.waiters.lock().streams.remove(&stream_id);
                            return Err(RemoteTransportError::ChannelClosed("file upload cancelled".into()));
                        }

                        pkt = rx.recv() => pkt,
                    };

                    match next_pkt {
                        Some(ClientStreamPacket::WindowUpdate(credit)) => {
                            if let Err(err) = flow.apply_remote_credit(credit) {
                                self.inner.waiters.lock().streams.remove(&stream_id);
                                return Err(RemoteTransportError::Core(err));
                            }
                        }
                        Some(ClientStreamPacket::Close { code, reason }) => {
                            self.inner.waiters.lock().streams.remove(&stream_id);
                            return Err(RemoteTransportError::ChannelClosed(format!(
                                "host aborted upload ({code}): {reason}"
                            )));
                        }
                        Some(ClientStreamPacket::Data(_) | ClientStreamPacket::Control) => {}
                        None => {
                            self.inner.waiters.lock().streams.remove(&stream_id);
                            return Err(RemoteTransportError::ChannelClosed(
                                "connection closed during file upload".into(),
                            ));
                        }
                    }

                    continue;
                }

                if let Err(err) = channel
                    .send_stream_data(stream_id, buf[offset..offset + granted].to_vec())
                    .await
                {
                    self.inner.waiters.lock().streams.remove(&stream_id);
                    return Err(err);
                }

                offset += granted;
            }
        };

        if let Err(err) = send_result {
            self.inner.waiters.lock().streams.remove(&stream_id);
            return Err(err);
        }

        if let Err(err) = channel
            .send_stream_close(stream_id, STREAM_CLOSE_OK, sha256.clone())
            .await
        {
            self.inner.waiters.lock().streams.remove(&stream_id);
            return Err(err);
        }

        // Wait for host commit confirmation via StreamClose.
        let confirm = loop {
            match rx.recv().await {
                Some(ClientStreamPacket::Close { code, reason }) => {
                    if code == STREAM_CLOSE_OK {
                        break Ok(reason);
                    }
                    break Err(RemoteTransportError::ChannelClosed(format!(
                        "host rejected upload ({code}): {reason}"
                    )));
                }
                Some(_) => {}
                None => {
                    break Err(RemoteTransportError::ChannelClosed(
                        "connection closed awaiting upload confirmation".into(),
                    ));
                }
            }
        };

        self.inner.waiters.lock().streams.remove(&stream_id);
        let _confirmed_hash = confirm?;

        Ok(FileTransferSummary {
            relative_path: open.relative_path,
            byte_length,
            sha256,
        })
    }

    fn register_stream_receiver(
        &self,
        stream_id: u32,
    ) -> mpsc::UnboundedReceiver<ClientStreamPacket> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut waiters = self.inner.waiters.lock();

        if let Some(buffered) = waiters.early_streams.remove(&stream_id) {
            let mut closed = false;

            for packet in buffered {
                if matches!(packet, ClientStreamPacket::Close { .. }) {
                    closed = true;
                }
                let _ = tx.send(packet);
            }

            if closed {
                return rx;
            }
        }

        waiters.streams.insert(stream_id, tx);

        rx
    }

    async fn download_binary(
        &self,
        command: RemoteCommand,
    ) -> Result<(Vec<u8>, RemoteBinaryTransferMeta), RemoteTransportError> {
        let meta: RemoteBinaryTransferMeta = self.request_json(command).await?;
        let stream_id = meta.stream_id;
        let mut rx = self.register_stream_receiver(stream_id);
        let channel = self.active_channel("host disconnected during binary download")?;
        let mut flow = StreamFlowController::new(meta.window_bytes, meta.window_bytes / 4);
        let mut bytes = Vec::with_capacity((meta.byte_length as usize).min(256 * 1024));

        loop {
            let pkt = timeout(RPC_TIMEOUT, rx.recv())
                .await
                .map_err(|_| {
                    self.inner.waiters.lock().streams.remove(&stream_id);
                    RemoteTransportError::RequestTimeout
                })?
                .ok_or_else(|| {
                    self.inner.waiters.lock().streams.remove(&stream_id);
                    RemoteTransportError::ChannelClosed("binary download stream closed".into())
                })?;

            match pkt {
                ClientStreamPacket::Data(chunk) => {
                    if bytes.len().saturating_add(chunk.len()) > MAX_BINARY_TRANSFER_BYTES {
                        self.inner.waiters.lock().streams.remove(&stream_id);
                        return Err(RemoteTransportError::ChannelClosed(
                            "binary download exceeded 16 MiB limit".into(),
                        ));
                    }

                    flow.record_received(chunk.len())?;
                    bytes.extend_from_slice(&chunk);

                    if let Some(refill) = flow.release_consumed(chunk.len()) {
                        let _ = channel.send_stream_window_update(stream_id, refill).await;
                    }
                }
                ClientStreamPacket::Close { code, reason } => {
                    self.inner.waiters.lock().streams.remove(&stream_id);

                    if code != STREAM_CLOSE_OK {
                        let msg = if reason.is_empty() {
                            format!("binary download failed (code {code})")
                        } else {
                            reason
                        };

                        return Err(RemoteTransportError::ChannelClosed(msg));
                    }

                    return Ok((bytes, meta));
                }
                ClientStreamPacket::WindowUpdate(_) | ClientStreamPacket::Control => {}
            }
        }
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

                let Some(params) = client.build_handshake_params(host_pub, true).await else {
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

                let (relay_wt, mut relay_quic_mux, relay_ws_mux) = {
                    let hs = client.inner.handshake_state.lock();
                    (
                        hs.relay_wt_endpoint.clone(),
                        hs.relay_quic_mux_pool.clone(),
                        hs.relay_ws_mux_pool.clone(),
                    )
                };

                if relay_wt.is_some() && relay_quic_mux.is_none() {
                    let tls_store = PersistentTlsSessionStore::with_paired_store(Arc::clone(
                        &client.inner.store,
                    ));
                    let spawned = RelayQuicMuxPool::spawn_with_session_store(tls_store);
                    let mut hs = client.inner.handshake_state.lock();
                    let pool = hs.relay_quic_mux_pool.get_or_insert(spawned);
                    relay_quic_mux = Some(pool.clone());
                }

                let lan_addresses = client.effective_lan_addresses(&record.lan_addresses);

                let target = DialTarget {
                    host_id: &record.host_id,
                    lan_addresses: &lan_addresses,
                    lan_wss_urls: &record.lan_wss_urls,
                    relay: record.relay.as_ref(),
                    preferred_relay_url: preferred_relay.as_deref(),
                    relay_wt: relay_wt.as_ref(),
                    relay_quic_mux: relay_quic_mux.as_ref(),
                    relay_ws_mux: relay_ws_mux.as_ref(),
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
                    Ok((sock, transport, host_hello, path, winning_relay_url)) => {
                        if let Some(ref url) = winning_relay_url {
                            *client.inner.last_winning_relay_url.lock() = Some(url.clone());
                        }

                        info!(
                            host = %record.host_id.as_str(),
                            ?path,
                            resumed = host_hello.resumed,
                            relay_url = winning_relay_url.as_deref().unwrap_or(""),
                            elapsed_ms = dial_started.elapsed().as_millis() as u64,
                            "connected to remote host"
                        );

                        retry_policy.on_connected();
                        let resumed = client.apply_host_hello(host_hello).await;

                        let (channel, rx) = spawn_encrypted_client_socket(sock, transport);
                        let resumed_host_id = resumed.then(|| client.inner.host_id.clone());
                        let events_tx = client.inner.events_tx.clone();
                        drop(client);

                        if let Some(host_id) = resumed_host_id {
                            let _ = events_tx.send(ClientHostEvent::SessionResumed { host_id });
                        }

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
        #[cfg(feature = "host")]
        let mut reverse_session: Option<RpcSessionState> = None;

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
                        Some(ChannelInbound::Control(msg)) => match *msg {
                            RemoteControlMessage::Request { id, command } => {
                                #[cfg(feature = "host")]
                                {
                                    let host_opt = client.inner.duplex_host.lock().clone();

                                    if let Some(duplex_host) = host_opt {
                                        let session = reverse_session.get_or_insert_with(|| {
                                            RpcSessionState::new_with_channel(
                                                Arc::new(AtomicU32::new(0)),
                                                path,
                                                channel.clone(),
                                            )
                                        });

                                        duplex_host
                                            .dispatch_duplex_request(
                                                &client.inner.host_id,
                                                &channel,
                                                id,
                                                *command,
                                                session,
                                            )
                                            .await;
                                    }
                                }

                                #[cfg(not(feature = "host"))]
                                {
                                    let _ = (id, command);
                                }
                            }
                            other => {
                                client.handle_control_message(other).await;
                            }
                        },
                        Some(ChannelInbound::StreamData { stream, bytes }) => {
                            client.deliver_stream_packet(stream, ClientStreamPacket::Data(bytes), false);
                        }
                        Some(ChannelInbound::StreamWindowUpdate {
                            stream,
                            credit_bytes,
                        }) => {
                            client.deliver_stream_packet(
                                stream,
                                ClientStreamPacket::WindowUpdate(credit_bytes),
                                false,
                            );
                        }
                        Some(ChannelInbound::StreamClose {
                            stream,
                            code,
                            reason,
                        }) => {
                            client.deliver_stream_packet(
                                stream,
                                ClientStreamPacket::Close { code, reason },
                                true,
                            );
                        }
                        Some(ChannelInbound::StreamControl { stream, .. }) => {
                            client.deliver_stream_packet(
                                stream,
                                ClientStreamPacket::Control,
                                false,
                            );
                        }
                        Some(ChannelInbound::Closed(reason)) => {
                            info!(
                                host = %client.inner.host_id.as_str(),
                                ?path,
                                ?reason,
                                "active remote session closed"
                            );

                            if reason == ChannelCloseReason::DeviceRevoked {
                                client.inner.handshake_state.lock().session_resume = None;
                                client.set_state(HostConnectionState::Refused);
                            } else if let Some(state) =
                                client.inner.handshake_state.lock().session_resume.as_mut()
                            {
                                state.disconnected_at = Some(Instant::now());
                            }

                            break;
                        }
                        None => {
                            info!(
                                host = %client.inner.host_id.as_str(),
                                ?path,
                                "active remote session stream ended"
                            );

                            if let Some(state) =
                                client.inner.handshake_state.lock().session_resume.as_mut()
                            {
                                state.disconnected_at = Some(Instant::now());
                            }

                            break;
                        }
                    }
                }
            }
        }

        #[cfg(feature = "host")]
        if let Some(session) = reverse_session {
            session.abort_all();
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
        let params = self.build_handshake_params(host_pub, false).await?;

        let target = DialTarget {
            host_id: &record.host_id,
            lan_addresses: &lan_addresses,
            lan_wss_urls: &record.lan_wss_urls,
            relay: None,
            preferred_relay_url: None,
            relay_wt: None,
            relay_quic_mux: None,
            relay_ws_mux: None,
            preference: NetworkPreference::LanOnly,
        };

        let (sock, transport, host_hello, _, _) =
            race_dial_and_handshake(&target, &params).await.ok()?;
        let _ = self.apply_host_hello(host_hello).await;

        Some(spawn_encrypted_client_socket(sock, transport))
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
            RemoteControlMessage::Event { seq, event } => {
                {
                    let mut hs_state = self.inner.handshake_state.lock();

                    if let Some(event_seq) = seq
                        && let Some(state) = hs_state.session_resume.as_mut()
                        && event_seq > state.last_acked_seq
                    {
                        state.last_acked_seq = event_seq;
                    }

                    match *event {
                        RemoteEvent::HostReady { ref info } => {
                            if let Some(cursor) = info.catalog_cursor.clone() {
                                hs_state.catalog_cursor = Some(cursor);
                            }
                        }
                        RemoteEvent::HostDelta { ref delta } => {
                            hs_state.catalog_cursor = Some(delta.catalog_cursor.clone());
                        }
                        _ => {}
                    }
                }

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

    fn deliver_stream_packet(&self, stream: u32, packet: ClientStreamPacket, remove: bool) {
        let sender = {
            let mut waiters = self.inner.waiters.lock();

            if remove {
                if let Some(tx) = waiters.streams.remove(&stream) {
                    Some(tx)
                } else {
                    if waiters.early_streams.contains_key(&stream)
                        || waiters.early_streams.len() < EARLY_BINARY_BUFFER_CAP
                    {
                        waiters
                            .early_streams
                            .entry(stream)
                            .or_default()
                            .push(packet);
                    }

                    return;
                }
            } else if let Some(tx) = waiters.streams.get(&stream).cloned() {
                Some(tx)
            } else {
                if waiters.early_streams.contains_key(&stream)
                    || waiters.early_streams.len() < EARLY_BINARY_BUFFER_CAP
                {
                    waiters
                        .early_streams
                        .entry(stream)
                        .or_default()
                        .push(packet);
                }

                return;
            }
        };

        if let Some(tx) = sender {
            let _ = tx.send(packet);
        }
    }

    fn fail_all_waiters(&self, reason: &str) {
        let (rpcs, streams, early_streams) = {
            let mut waiters = self.inner.waiters.lock();

            (
                mem::take(&mut waiters.rpcs),
                mem::take(&mut waiters.streams),
                mem::take(&mut waiters.early_streams),
            )
        };

        for (_, tx) in rpcs {
            let _ = tx.send(Err(RemoteTransportError::ChannelClosed(reason.to_string())));
        }

        drop(streams);
        drop(early_streams);
    }
}

fn format_sha256_hex(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);

    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }

    out
}

fn hash_local_file_streaming(path: &Path) -> IoResult<(u64, String)> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; FILE_STREAM_CHUNK_BYTES];
    let mut total: u64 = 0;

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }

        total = total.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }

    Ok((total, format_sha256_hex(&hasher.finalize())))
}

fn make_sibling_temp_path(target: &Path, tag: &str) -> PathBuf {
    let counter = CLIENT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = target.as_os_str().to_os_string();
    name.push(format!(".{tag}.{}.{counter}", process::id()));
    PathBuf::from(name)
}

async fn create_temp_file_with_parents(path: &Path) -> Result<fs::File, RemoteTransportError> {
    let owned = path.to_path_buf();

    run_blocking(move || {
        if let Some(parent) = owned.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        OpenOptions::new().write(true).create_new(true).open(&owned)
    })
    .await
    .map_err(|err| RemoteTransportError::Storage(err.to_string()))?
    .map_err(RemoteTransportError::Io)
}

async fn wait_cancel(rx: &mut Option<watch::Receiver<bool>>) {
    match rx {
        Some(rx) => {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    pending::<()>().await;
                }
            }
        }
        None => pending::<()>().await,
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

    let relay_wt_candidate = if target.preference != NetworkPreference::LanOnly {
        target.relay_wt.cloned()
    } else {
        None
    };

    if !try_lan && relay_urls.is_empty() && relay_wt_candidate.is_none() {
        return Err(RemoteTransportError::Config(
            "No eligible LAN or Relay endpoints for current network mode".into(),
        ));
    }

    let mut join_set: JoinSet<CandidateResult> = JoinSet::new();

    if try_lan {
        for addr in target.lan_addresses {
            let ws_url = format!("ws://{addr}/v4");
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
    let mut relay_wt_spawned = false;
    let mut next_relay_idx: usize = 0;
    let mut best_error: Option<RemoteTransportError> = None;

    let spawn_next_relay = |set: &mut JoinSet<CandidateResult>,
                            idx: &mut usize,
                            wt_spawned: &mut bool,
                            timer: Pin<&mut Sleep>| {
        if !*wt_spawned && let Some(wt_cfg) = relay_wt_candidate.clone() {
            *wt_spawned = true;
            let host_id = target.host_id.clone();
            let access_key = relay_access_key.clone();
            let params = params.clone();
            let mux_pool = target.relay_quic_mux.cloned();

            set.spawn(async move {
                CandidateResult::Relay(
                    dial_relay_quic_or_wt_and_handshake(
                        &host_id,
                        &wt_cfg,
                        mux_pool.as_ref(),
                        &access_key,
                        &params,
                    )
                    .await,
                )
            });
        }

        let Some(relay_url) = relay_urls.get(*idx).cloned() else {
            return;
        };

        *idx += 1;
        let host_id = target.host_id.clone();
        let access_key = relay_access_key.clone();
        let params = params.clone();
        let ws_mux_pool = target.relay_ws_mux.cloned();

        set.spawn(async move {
            CandidateResult::Relay(
                dial_relay_and_handshake(
                    &host_id,
                    &relay_url,
                    ws_mux_pool.as_ref(),
                    &access_key,
                    &params,
                )
                .await,
            )
        });

        if *idx < relay_urls.len() {
            timer.reset(TokioInstant::now() + RELAY_STAGGER_DELAY);
        }
    };

    let relay_timer = sleep(LAN_HEAD_START);
    tokio::pin!(relay_timer);

    if (!relay_urls.is_empty() || relay_wt_candidate.is_some()) && !try_lan {
        spawn_next_relay(
            &mut join_set,
            &mut next_relay_idx,
            &mut relay_wt_spawned,
            relay_timer.as_mut(),
        );
    }

    loop {
        if join_set.is_empty() {
            if next_relay_idx < relay_urls.len()
                || (!relay_wt_spawned && relay_wt_candidate.is_some())
            {
                spawn_next_relay(
                    &mut join_set,
                    &mut next_relay_idx,
                    &mut relay_wt_spawned,
                    relay_timer.as_mut(),
                );

                continue;
            }

            return Err(best_error.unwrap_or_else(|| {
                RemoteTransportError::ChannelClosed("all connection attempts failed".into())
            }));
        }

        tokio::select! {
            _ = &mut relay_timer, if next_relay_idx < relay_urls.len() || (!relay_wt_spawned && relay_wt_candidate.is_some()) => {
                spawn_next_relay(
                    &mut join_set,
                    &mut next_relay_idx,
                    &mut relay_wt_spawned,
                    relay_timer.as_mut(),
                );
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
                    spawn_next_relay(
                        &mut join_set,
                        &mut next_relay_idx,
                        &mut relay_wt_spawned,
                        relay_timer.as_mut(),
                    );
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
    let (ws, _) = timeout(
        dur,
        connect_async_tls_with_config(request, None, true, Some(shared_tls_connector())),
    )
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
        .run_handshake(
            RawTransportSocket::Ws(Box::new(ws)),
            RemoteConnectionPath::Lan,
            None,
        )
        .await?;

    debug!(
        endpoint = %ws_url,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "LAN handshake completed"
    );

    Ok(stream)
}

async fn dial_relay_raw_ws(
    host_id: &DeviceId,
    relay_url: &str,
    access_key: &str,
    piggyback_init: Option<&[u8]>,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, bool), RemoteTransportError> {
    let started = Instant::now();
    let ws_origin = to_ws_origin(relay_url)?;
    let url = format!("{ws_origin}/v4/client/{}", host_id.as_str());
    debug!(host = %host_id.as_str(), relay_url = %ws_origin, "connecting to relay");

    let mut request = url
        .into_client_request()
        .map_err(|err| RemoteTransportError::Config(err.to_string()))?;
    let auth = HeaderValue::from_str(&format!("Bearer {access_key}"))
        .map_err(|err| RemoteTransportError::Config(err.to_string()))?;
    request.headers_mut().insert("authorization", auth);

    if let Some(init_bytes) = piggyback_init
        && !init_bytes.is_empty()
        && init_bytes.len() <= RELAY_MAX_PIGGYBACK_BYTES
        && let Ok(val) = HeaderValue::from_str(&URL_SAFE_NO_PAD.encode(init_bytes))
    {
        request.headers_mut().insert(RELAY_HANDSHAKE_HEADER, val);
    }

    let mut ws =
        connect_ws_with_timeout(request, RELAY_DIAL_TIMEOUT, true, &ws_origin, started).await?;

    debug!(
        host = %host_id.as_str(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "relay socket connected; awaiting host open frame"
    );

    // Wait for `{"t":"open","hs":...}` confirmation from the Relay.
    let handshake_forwarded = timeout(RELAY_OPEN_TIMEOUT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(frame) = serde_json::from_str::<RelayOpenFrame>(&text)
                        && frame.t == "open"
                    {
                        return Ok(frame.hs);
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

    Ok((ws, handshake_forwarded))
}

async fn dial_relay_and_handshake(
    host_id: &DeviceId,
    relay_url: &str,
    ws_mux_pool: Option<&RelayWsMuxPool>,
    access_key: &str,
    params: &HandshakeParams,
) -> Result<HandshakenStream, RemoteTransportError> {
    let started = Instant::now();

    if let Some(pool) = ws_mux_pool {
        let mut machine = ClientHandshakeMachine::new(
            params.device_key.clone(),
            params.host_public_key,
            params.psk,
        );

        let init_packet = machine
            .build_init_packet(&params.client_hello)
            .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

        match pool
            .open_host_channel(relay_url, host_id, access_key, init_packet.clone())
            .await
        {
            Ok(mux_ch) => {
                match client_finish_or_send_handshake(
                    RawTransportSocket::WsMux(mux_ch),
                    machine,
                    init_packet,
                    true,
                    params.timeout,
                )
                .await
                {
                    Ok((sock, transport, host_hello)) => {
                        debug!(
                            host = %host_id.as_str(),
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "relay WS mux Noise handshake completed"
                        );

                        return Ok((
                            sock,
                            transport,
                            host_hello,
                            RemoteConnectionPath::Relay,
                            Some(relay_url.to_string()),
                        ));
                    }
                    Err(err)
                        if matches!(
                            err,
                            RemoteTransportError::HostOffline | RemoteTransportError::DeviceRevoked
                        ) =>
                    {
                        return Err(err);
                    }
                    Err(err) => {
                        debug!(
                            host = %host_id.as_str(),
                            error = %err,
                            "relay WS mux handshake failed; falling back to single-host WS"
                        );
                    }
                }
            }
            Err(WsMuxOpenError::Unsupported) => {
                debug!(
                    host = %host_id.as_str(),
                    relay_url,
                    "relay WS mux unsupported; using single-host WS"
                );
            }
            Err(WsMuxOpenError::Transport(err)) => {
                debug!(
                    host = %host_id.as_str(),
                    error = %err,
                    "relay WS mux open failed; falling back to single-host WS"
                );
            }
        }
    }

    let mut machine = ClientHandshakeMachine::new(
        params.device_key.clone(),
        params.host_public_key,
        params.psk,
    );

    let init_packet = machine
        .build_init_packet(&params.client_hello)
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    let (ws, handshake_forwarded) =
        dial_relay_raw_ws(host_id, relay_url, access_key, Some(&init_packet)).await?;

    debug!(
        host = %host_id.as_str(),
        handshake_forwarded,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "relay open frame received; completing Noise handshake"
    );

    let (sock, transport, host_hello) = client_finish_or_send_handshake(
        RawTransportSocket::Ws(Box::new(ws)),
        machine,
        init_packet,
        handshake_forwarded,
        params.timeout,
    )
    .await?;

    debug!(
        host = %host_id.as_str(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "relay Noise handshake completed"
    );

    Ok((
        sock,
        transport,
        host_hello,
        RemoteConnectionPath::Relay,
        Some(relay_url.to_string()),
    ))
}

async fn dial_relay_quic_or_wt_and_handshake(
    host_id: &DeviceId,
    wt_endpoint: &RelayWebTransportEndpoint,
    mux_pool: Option<&RelayQuicMuxPool>,
    access_key: &str,
    params: &HandshakeParams,
) -> Result<HandshakenStream, RemoteTransportError> {
    if let Some(pool) = mux_pool {
        match dial_relay_quic_mux_and_handshake(host_id, wt_endpoint, pool, access_key, params)
            .await
        {
            Ok(stream) => return Ok(stream),
            Err(err)
                if matches!(
                    err,
                    RemoteTransportError::HostOffline | RemoteTransportError::DeviceRevoked
                ) =>
            {
                return Err(err);
            }
            Err(err) => {
                debug!(
                    host = %host_id.as_str(),
                    error = %err,
                    "native QUIC mux dial failed; falling back to h3 WebTransport"
                );
            }
        }
    }

    dial_relay_wt_and_handshake(host_id, wt_endpoint, access_key, params).await
}

async fn dial_relay_quic_mux_and_handshake(
    host_id: &DeviceId,
    wt_endpoint: &RelayWebTransportEndpoint,
    pool: &RelayQuicMuxPool,
    access_key: &str,
    params: &HandshakeParams,
) -> Result<HandshakenStream, RemoteTransportError> {
    let started = Instant::now();

    let mut machine = ClientHandshakeMachine::new(
        params.device_key.clone(),
        params.host_public_key,
        params.psk,
    );

    let init_packet = machine
        .build_init_packet(&params.client_hello)
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    let opened = pool
        .open_host_stream(
            &wt_endpoint.url,
            &wt_endpoint.cert_hashes_b64url,
            host_id,
            access_key,
            &init_packet,
        )
        .await?;

    let finish_res = client_finish_or_send_handshake(
        RawTransportSocket::QuicMux(Box::new(opened.stream)),
        machine,
        init_packet.clone(),
        true,
        params.timeout,
    )
    .await;

    let (sock, transport, host_hello) = match finish_res {
        Ok(done) => done,
        Err(first_err) => {
            // If 0-RTT early data was rejected by the relay after we already wrote the stream,
            // retry once over the now-established 1-RTT connection.
            let was_zero_rtt_rejected = if let Some(ref rx) = opened.zero_rtt_watch {
                let mut watch_rx = rx.as_ref().clone();
                matches!(
                    watch_rx.wait_for(|v| v.is_some()).await.ok().as_deref(),
                    Some(Some(false))
                )
            } else {
                false
            };

            if !was_zero_rtt_rejected {
                return Err(first_err);
            }

            let mut retry_machine = ClientHandshakeMachine::new(
                params.device_key.clone(),
                params.host_public_key,
                params.psk,
            );

            let retry_init = retry_machine
                .build_init_packet(&params.client_hello)
                .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

            let (ctrl_send, ctrl_recv, bulk) =
                open_and_write_host_frames(&opened.conn, host_id, access_key, &retry_init)
                    .await
                    .map_err(|_| first_err)?;

            client_finish_or_send_handshake(
                RawTransportSocket::QuicMux(Box::new(QuicMuxBiStream::new(
                    ctrl_send, ctrl_recv, bulk,
                ))),
                retry_machine,
                retry_init,
                true,
                params.timeout,
            )
            .await?
        }
    };

    debug!(
        host = %host_id.as_str(),
        reused_connection = opened.reused_connection,
        zero_rtt_candidate = opened.zero_rtt_watch.is_some(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "relay native QUIC mux handshake completed"
    );

    Ok((
        sock,
        transport,
        host_hello,
        RemoteConnectionPath::Relay,
        Some(wt_endpoint.url.clone()),
    ))
}

async fn dial_relay_wt_and_handshake(
    host_id: &DeviceId,
    wt_endpoint: &RelayWebTransportEndpoint,
    access_key: &str,
    params: &HandshakeParams,
) -> Result<HandshakenStream, RemoteTransportError> {
    let started = Instant::now();
    let base = wt_endpoint.url.trim().trim_end_matches('/');
    let url = format!("{base}/v4/client/{}", host_id.as_str());

    let wt_config = if wt_endpoint.cert_hashes_b64url.is_empty() {
        WtClientConfig::builder()
            .with_bind_default()
            .with_native_certs()
            .build()
    } else {
        let hashes: Vec<Sha256Digest> = wt_endpoint
            .cert_hashes_b64url
            .iter()
            .filter_map(|raw| {
                let decoded = URL_SAFE_NO_PAD.decode(raw.trim()).ok()?;
                let arr: [u8; 32] = decoded.try_into().ok()?;
                Some(Sha256Digest::new(arr))
            })
            .collect();

        if hashes.is_empty() {
            return Err(RemoteTransportError::Config(
                "invalid WebTransport relay certificate hash".into(),
            ));
        }

        WtClientConfig::builder()
            .with_bind_default()
            .with_server_certificate_hashes(hashes)
            .build()
    };

    let endpoint = WtEndpoint::client(wt_config)
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    let connect_opts = ConnectOptions::builder(&url)
        .add_header("authorization", format!("Bearer {access_key}"))
        .build();

    let connection = timeout(RELAY_DIAL_TIMEOUT, endpoint.connect(connect_opts))
        .await
        .map_err(|_| RemoteTransportError::HandshakeTimeout)?
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    let (send, recv) = timeout(RELAY_DIAL_TIMEOUT, async {
        let opening = connection
            .open_bi()
            .await
            .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

        opening
            .await
            .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))
    })
    .await
    .map_err(|_| RemoteTransportError::HandshakeTimeout)??;

    let stream = params
        .run_handshake(
            RawTransportSocket::Wt(WebTransportBiStream {
                connection,
                send,
                recv,
            }),
            RemoteConnectionPath::Relay,
            Some(wt_endpoint.url.clone()),
        )
        .await?;

    debug!(
        host = %host_id.as_str(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "relay WebTransport QUIC handshake completed"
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

    if base.ends_with("/v4") {
        base
    } else {
        format!("{base}/v4")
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
