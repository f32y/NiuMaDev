//! Single-owner Tokio actor managing persistent native QUIC (`nmd-relay-v4`) connections to
//! self-hosted VPS Relay servers with TLS 1.3 0-RTT Early Data and multi-host stream multiplexing.
//!
//! Multiple [`crate::RemoteHostClient`] instances targeting hosts behind the same VPS Relay share
//! one [`RelayQuicMuxPool`]:
//! - First connection to a relay establishes a persistent `quinn::Connection` and caches the
//!   TLS 1.3 session ticket inside the per-relay `rustls::ClientConfig`.
//! - Connecting to additional hosts or reconnecting after a host restart opens a fresh
//!   bidirectional stream on the existing `quinn::Connection` (0 transport handshake RTTs).
//! - Reconnecting after a transport drop uses `Connecting::into_0rtt()` so both
//!   [`RelayQuicOpenHeader`] and Noise `msg1` leave the client in the first 0-RTT UDP datagram.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nmd_base::id::DeviceId;
use nmd_remote_core::transport_policy::{
    MAX_WT_MESSAGE_BYTES, RELAY_DIAL_TIMEOUT_MS, RELAY_QUIC_MUX_ALPN, RelayQuicOpenHeader,
    RelayQuicStreamLane,
};
use rustls::client::{ClientSessionStore, Resumption};
use tokio::net::lookup_host;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use tracing::debug;
use url::Url;
use wtransport::quinn::crypto::rustls::QuicClientConfig as QuicRustlsClientConfig;
use wtransport::quinn::{
    self, ClientConfig as QuicClientConfig, Connection as QuicConnection, Endpoint as QuicEndpoint,
    RecvStream as QuicRecvStream, SendStream as QuicSendStream, TransportConfig,
    VarInt as QuicVarInt, ZeroRttAccepted,
};
use wtransport::tls::Sha256Digest;
use wtransport::tls::client::{ServerHashVerification, build_default_tls_config};

use crate::error::RemoteTransportError;
use crate::tls_session_store::PersistentTlsSessionStore;
use crate::utils::webpki_root_cert_store;
use crate::ws_channel::{QuicMuxBiStream, QuicMuxBulkStream};

const POOL_CMD_CAP: usize = 64;
const RELAY_QUIC_DIAL_TIMEOUT: Duration = Duration::from_millis(RELAY_DIAL_TIMEOUT_MS);
const QUIC_CTRL_STREAM_PRIORITY: i32 = 10;
const QUIC_BULK_STREAM_PRIORITY: i32 = 0;

/// Snapshot of [`RelayQuicMuxPool`] runtime counters for diagnostics and integration tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelayQuicMuxStats {
    pub connections_established: u64,
    pub zero_rtt_attempts: u64,
    pub zero_rtt_accepted: u64,
    pub reused_connection_streams: u64,
    pub streams_opened: u64,
}

#[derive(Default)]
struct MuxStatsCounters {
    connections_established: AtomicU64,
    zero_rtt_attempts: AtomicU64,
    zero_rtt_accepted: AtomicU64,
    reused_connection_streams: AtomicU64,
    streams_opened: AtomicU64,
}

impl MuxStatsCounters {
    fn snapshot(&self) -> RelayQuicMuxStats {
        RelayQuicMuxStats {
            connections_established: self.connections_established.load(Ordering::Relaxed),
            zero_rtt_attempts: self.zero_rtt_attempts.load(Ordering::Relaxed),
            zero_rtt_accepted: self.zero_rtt_accepted.load(Ordering::Relaxed),
            reused_connection_streams: self.reused_connection_streams.load(Ordering::Relaxed),
            streams_opened: self.streams_opened.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RelayPoolKey {
    normalized_url: String,
    cert_hashes_b64url: Vec<String>,
}

struct AcquiredConnection {
    conn: QuicConnection,
    reused: bool,
    zero_rtt_accepted: Option<Arc<watch::Receiver<Option<bool>>>>,
}

enum PoolCmd {
    Acquire {
        key: RelayPoolKey,
        reply: oneshot::Sender<Result<AcquiredConnection, RemoteTransportError>>,
    },
    DialFinished {
        key: RelayPoolKey,
        result: Result<AcquiredConnection, RemoteTransportError>,
    },
    DropConnections {
        reply: oneshot::Sender<()>,
    },
}

enum SlotState {
    Connecting {
        waiters: Vec<oneshot::Sender<Result<AcquiredConnection, RemoteTransportError>>>,
    },
    Connected(QuicConnection),
}

/// Opened bidirectional QUIC stream on a shared VPS Relay connection.
pub(crate) struct OpenedQuicMuxHostStream {
    pub(crate) stream: QuicMuxBiStream,
    pub(crate) conn: QuicConnection,
    pub(crate) reused_connection: bool,
    pub(crate) zero_rtt_watch: Option<Arc<watch::Receiver<Option<bool>>>>,
}

/// Cloneable handle to the single-owner Tokio actor managing persistent QUIC 0-RTT mux connections.
#[derive(Clone)]
pub struct RelayQuicMuxPool {
    cmd_tx: mpsc::Sender<PoolCmd>,
    counters: Arc<MuxStatsCounters>,
}

impl RelayQuicMuxPool {
    /// Spawns a new pool actor on the current Tokio runtime with an in-memory TLS session store.
    pub fn spawn() -> Self {
        Self::spawn_with_session_store(PersistentTlsSessionStore::in_memory())
    }

    /// Spawns a new pool actor backed by a shared [`PersistentTlsSessionStore`] so TLS 1.3
    /// tickets survive config rebuilds and `kx_hint`s persist encrypted across restarts.
    pub fn spawn_with_session_store(session_store: Arc<PersistentTlsSessionStore>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(POOL_CMD_CAP);
        let counters = Arc::new(MuxStatsCounters::default());

        let actor = RelayQuicMuxActor {
            cmd_tx: cmd_tx.clone(),
            counters: Arc::clone(&counters),
            session_store,
            v4_endpoint: None,
            v6_endpoint: None,
            tls_configs: HashMap::new(),
            slots: HashMap::new(),
        };

        tokio::spawn(actor.run(cmd_rx));

        Self { cmd_tx, counters }
    }

    /// Returns lock-free cumulative connection, 0-RTT, and stream reuse counters.
    pub fn stats(&self) -> RelayQuicMuxStats {
        self.counters.snapshot()
    }

    /// Closes active QUIC connections while preserving cached TLS 1.3 session tickets so the
    /// next dial to the same relay exercises QUIC 0-RTT resumption.
    pub async fn drop_active_connections(&self) {
        let (reply, rx) = oneshot::channel();

        if self
            .cmd_tx
            .send(PoolCmd::DropConnections { reply })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    /// Acquires (or reuses) a persistent `nmd-relay-v4` QUIC connection and opens a host stream
    /// with `[RelayQuicOpenHeader]` + `init_packet` written immediately (inside 0-RTT when warm).
    pub(crate) async fn open_host_stream(
        &self,
        relay_url: &str,
        cert_hashes_b64url: &[String],
        host_id: &DeviceId,
        access_key: &str,
        init_packet: &[u8],
    ) -> Result<OpenedQuicMuxHostStream, RemoteTransportError> {
        let key = RelayPoolKey {
            normalized_url: relay_url.trim().trim_end_matches('/').to_string(),
            cert_hashes_b64url: cert_hashes_b64url.to_vec(),
        };

        let acquired = self.acquire_connection(key).await?;
        let mut stream =
            open_and_write_host_frames(&acquired.conn, host_id, access_key, init_packet).await;

        // If a 0-RTT stream was rejected (e.g., server rotated ticket keys), retry once on the
        // completed 1-RTT connection.
        if let Err(ref err) = stream
            && err.is_zero_rtt_rejected()
        {
            if let Some(ref rx) = acquired.zero_rtt_accepted {
                let mut watch_rx = rx.as_ref().clone();
                let _ = watch_rx.wait_for(|v| v.is_some()).await;
            }

            stream =
                open_and_write_host_frames(&acquired.conn, host_id, access_key, init_packet).await;
        }

        let (ctrl_send, ctrl_recv, bulk) = stream.map_err(StreamOpenError::into_transport_error)?;
        self.counters.streams_opened.fetch_add(1, Ordering::Relaxed);

        if acquired.reused {
            self.counters
                .reused_connection_streams
                .fetch_add(1, Ordering::Relaxed);
        }

        Ok(OpenedQuicMuxHostStream {
            stream: QuicMuxBiStream::new(ctrl_send, ctrl_recv, bulk),
            conn: acquired.conn,
            reused_connection: acquired.reused,
            zero_rtt_watch: acquired.zero_rtt_accepted,
        })
    }

    async fn acquire_connection(
        &self,
        key: RelayPoolKey,
    ) -> Result<AcquiredConnection, RemoteTransportError> {
        let (reply, rx) = oneshot::channel();

        self.cmd_tx
            .send(PoolCmd::Acquire { key, reply })
            .await
            .map_err(|_| {
                RemoteTransportError::ChannelClosed("relay QUIC mux pool stopped".into())
            })?;

        rx.await.map_err(|_| {
            RemoteTransportError::ChannelClosed("relay QUIC mux pool dropped".into())
        })?
    }
}

struct RelayQuicMuxActor {
    cmd_tx: mpsc::Sender<PoolCmd>,
    counters: Arc<MuxStatsCounters>,
    session_store: Arc<PersistentTlsSessionStore>,
    v4_endpoint: Option<QuicEndpoint>,
    v6_endpoint: Option<QuicEndpoint>,
    tls_configs: HashMap<RelayPoolKey, QuicClientConfig>,
    slots: HashMap<RelayPoolKey, SlotState>,
}

impl RelayQuicMuxActor {
    async fn run(mut self, mut cmd_rx: mpsc::Receiver<PoolCmd>) {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                PoolCmd::Acquire { key, reply } => {
                    self.handle_acquire(key, reply);
                }
                PoolCmd::DialFinished { key, result } => {
                    self.handle_dial_finished(key, result);
                }
                PoolCmd::DropConnections { reply } => {
                    for (_, slot) in self.slots.drain() {
                        if let SlotState::Connected(conn) = slot {
                            conn.close(QuicVarInt::from_u32(1000), b"reset");
                        }
                    }

                    let _ = reply.send(());
                }
            }
        }

        if let Some(ep) = self.v4_endpoint.take() {
            ep.close(QuicVarInt::from_u32(1000), b"shutdown");
        }

        if let Some(ep) = self.v6_endpoint.take() {
            ep.close(QuicVarInt::from_u32(1000), b"shutdown");
        }
    }

    fn handle_acquire(
        &mut self,
        key: RelayPoolKey,
        reply: oneshot::Sender<Result<AcquiredConnection, RemoteTransportError>>,
    ) {
        if let Some(slot) = self.slots.get_mut(&key) {
            match slot {
                SlotState::Connected(conn) if conn.close_reason().is_none() => {
                    let _ = reply.send(Ok(AcquiredConnection {
                        conn: conn.clone(),
                        reused: true,
                        zero_rtt_accepted: None,
                    }));
                    return;
                }
                SlotState::Connecting { waiters } => {
                    waiters.push(reply);
                    return;
                }
                SlotState::Connected(_) => {
                    // Closed connection; replace below with a fresh dial reusing cached TLS tickets.
                }
            }
        }

        let client_cfg = match self.get_or_build_client_config(&key) {
            Ok(cfg) => cfg,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let parsed = match parse_relay_quic_target(&key.normalized_url) {
            Ok(target) => target,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let endpoint_v4 = match self.ensure_endpoint(false) {
            Ok(ep) => ep,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let endpoint_v6 = self.ensure_endpoint(true).ok();

        self.slots.insert(
            key.clone(),
            SlotState::Connecting {
                waiters: vec![reply],
            },
        );

        let cmd_tx = self.cmd_tx.clone();
        let counters = Arc::clone(&self.counters);

        tokio::spawn(async move {
            let result =
                dial_quic_connection(parsed, client_cfg, endpoint_v4, endpoint_v6, counters).await;

            let _ = cmd_tx.send(PoolCmd::DialFinished { key, result }).await;
        });
    }

    fn handle_dial_finished(
        &mut self,
        key: RelayPoolKey,
        result: Result<AcquiredConnection, RemoteTransportError>,
    ) {
        let waiters = match self.slots.remove(&key) {
            Some(SlotState::Connecting { waiters }) => waiters,
            Some(other) => {
                self.slots.insert(key, other);
                return;
            }
            None => return,
        };

        match result {
            Ok(acquired) => {
                self.slots
                    .insert(key, SlotState::Connected(acquired.conn.clone()));

                for (idx, waiter) in waiters.into_iter().enumerate() {
                    let _ = waiter.send(Ok(AcquiredConnection {
                        conn: acquired.conn.clone(),
                        reused: idx > 0,
                        zero_rtt_accepted: acquired.zero_rtt_accepted.clone(),
                    }));
                }
            }
            Err(err) => {
                let msg = err.to_string();

                for waiter in waiters {
                    let _ = waiter.send(Err(RemoteTransportError::WebSocket(msg.clone())));
                }
            }
        }
    }

    fn ensure_endpoint(&mut self, ipv6: bool) -> Result<QuicEndpoint, RemoteTransportError> {
        let slot = if ipv6 {
            &mut self.v6_endpoint
        } else {
            &mut self.v4_endpoint
        };

        if let Some(ep) = slot {
            return Ok(ep.clone());
        }

        let bind_addr = if ipv6 {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        } else {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        };

        let ep = QuicEndpoint::client(bind_addr)
            .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;
        *slot = Some(ep.clone());

        Ok(ep)
    }

    fn get_or_build_client_config(
        &mut self,
        key: &RelayPoolKey,
    ) -> Result<QuicClientConfig, RemoteTransportError> {
        if let Some(cfg) = self.tls_configs.get(key) {
            return Ok(cfg.clone());
        }

        let mut tls_config = if key.cert_hashes_b64url.is_empty() {
            build_default_tls_config(Arc::new(webpki_root_cert_store()), None)
        } else {
            let hashes: Vec<Sha256Digest> = key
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
                    "invalid QUIC relay certificate hash".into(),
                ));
            }

            let verifier = ServerHashVerification::new(hashes);
            build_default_tls_config(
                Arc::new(rustls::RootCertStore::empty()),
                Some(Arc::new(verifier)),
            )
        };

        // Negotiate native raw QUIC mux ALPN and enable TLS 1.3 0-RTT Early Data + shared store.
        tls_config.alpn_protocols = vec![RELAY_QUIC_MUX_ALPN.to_vec()];
        tls_config.enable_early_data = true;
        let session_store: Arc<dyn ClientSessionStore> = self.session_store.clone();
        tls_config.resumption = Resumption::store(session_store);

        let quic_crypto = QuicRustlsClientConfig::try_from(tls_config).map_err(|err| {
            RemoteTransportError::Config(format!("invalid QUIC TLS config: {err}"))
        })?;
        let mut quic_cfg = QuicClientConfig::new(Arc::new(quic_crypto));

        let mut transport = TransportConfig::default();
        transport.keep_alive_interval(Some(Duration::from_secs(15)));

        if let Ok(idle) = Duration::from_secs(60).try_into() {
            transport.max_idle_timeout(Some(idle));
        }

        quic_cfg.transport_config(Arc::new(transport));
        self.tls_configs.insert(key.clone(), quic_cfg.clone());

        Ok(quic_cfg)
    }
}

struct ParsedRelayQuicTarget {
    host: String,
    port: u16,
    server_name: String,
}

fn parse_relay_quic_target(raw_url: &str) -> Result<ParsedRelayQuicTarget, RemoteTransportError> {
    let parsed = Url::parse(raw_url)
        .map_err(|err| RemoteTransportError::Config(format!("invalid QUIC relay URL: {err}")))?;

    let host = parsed
        .host_str()
        .ok_or_else(|| RemoteTransportError::Config("QUIC relay URL missing host".into()))?
        .trim_matches(['[', ']'])
        .to_string();

    let port = parsed.port_or_known_default().unwrap_or(443);

    // For IP literals (such as loopback self-signed tests), rustls accepts IP ServerName or
    // "localhost"; passing the host string directly works for both DNS names and IP addresses.
    let server_name = host.clone();

    Ok(ParsedRelayQuicTarget {
        host,
        port,
        server_name,
    })
}

async fn dial_quic_connection(
    target: ParsedRelayQuicTarget,
    client_cfg: QuicClientConfig,
    endpoint_v4: QuicEndpoint,
    endpoint_v6: Option<QuicEndpoint>,
    counters: Arc<MuxStatsCounters>,
) -> Result<AcquiredConnection, RemoteTransportError> {
    let addrs: Vec<SocketAddr> = timeout(
        RELAY_QUIC_DIAL_TIMEOUT,
        lookup_host((target.host.as_str(), target.port)),
    )
    .await
    .map_err(|_| RemoteTransportError::HandshakeTimeout)?
    .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?
    .collect();

    let Some(remote_addr) = addrs
        .iter()
        .copied()
        .find(|addr| addr.is_ipv4() || endpoint_v6.is_some())
    else {
        return Err(RemoteTransportError::WebSocket(
            "failed to resolve QUIC relay address".into(),
        ));
    };

    let endpoint = if remote_addr.is_ipv6() {
        endpoint_v6.unwrap_or(endpoint_v4)
    } else {
        endpoint_v4
    };

    let connecting = endpoint
        .connect_with(client_cfg, remote_addr, &target.server_name)
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    match connecting.into_0rtt() {
        Ok((conn, zero_rtt)) => {
            counters
                .connections_established
                .fetch_add(1, Ordering::Relaxed);
            counters.zero_rtt_attempts.fetch_add(1, Ordering::Relaxed);

            let watch_rx = spawn_zero_rtt_observer(zero_rtt, Arc::clone(&counters));
            debug!(%remote_addr, "VPS Relay QUIC 0-RTT connection initiated");

            Ok(AcquiredConnection {
                conn,
                reused: false,
                zero_rtt_accepted: Some(watch_rx),
            })
        }
        Err(connecting) => {
            let conn = timeout(RELAY_QUIC_DIAL_TIMEOUT, connecting)
                .await
                .map_err(|_| RemoteTransportError::HandshakeTimeout)?
                .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

            counters
                .connections_established
                .fetch_add(1, Ordering::Relaxed);
            debug!(%remote_addr, "VPS Relay QUIC 1-RTT connection established");

            Ok(AcquiredConnection {
                conn,
                reused: false,
                zero_rtt_accepted: None,
            })
        }
    }
}

fn spawn_zero_rtt_observer(
    zero_rtt: ZeroRttAccepted,
    counters: Arc<MuxStatsCounters>,
) -> Arc<watch::Receiver<Option<bool>>> {
    let (tx, rx) = watch::channel(None);

    tokio::spawn(async move {
        let accepted = zero_rtt.await;

        if accepted {
            counters.zero_rtt_accepted.fetch_add(1, Ordering::Relaxed);
        }

        let _ = tx.send(Some(accepted));
    });

    Arc::new(rx)
}

pub(crate) enum StreamOpenError {
    ZeroRttRejected,
    Transport(RemoteTransportError),
}

impl StreamOpenError {
    fn is_zero_rtt_rejected(&self) -> bool {
        matches!(self, Self::ZeroRttRejected)
    }

    fn into_transport_error(self) -> RemoteTransportError {
        match self {
            Self::ZeroRttRejected => {
                RemoteTransportError::WebSocket("QUIC 0-RTT early data rejected".into())
            }
            Self::Transport(err) => err,
        }
    }
}

fn generate_quic_session_token() -> String {
    let mut raw = [0u8; 16];
    let _ = getrandom::fill(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

pub(crate) async fn open_and_write_host_frames(
    conn: &QuicConnection,
    host_id: &DeviceId,
    access_key: &str,
    init_packet: &[u8],
) -> Result<(QuicSendStream, QuicRecvStream, Option<QuicMuxBulkStream>), StreamOpenError> {
    let session_token = generate_quic_session_token();
    let authorization = format!("Bearer {access_key}");

    let (mut ctrl_send, ctrl_recv) = timeout(RELAY_QUIC_DIAL_TIMEOUT, conn.open_bi())
        .await
        .map_err(|_| StreamOpenError::Transport(RemoteTransportError::HandshakeTimeout))?
        .map_err(|err| {
            StreamOpenError::Transport(RemoteTransportError::WebSocket(err.to_string()))
        })?;
    let _ = ctrl_send.set_priority(QUIC_CTRL_STREAM_PRIORITY);

    let ctrl_header = RelayQuicOpenHeader {
        host_id: host_id.as_str().to_string(),
        authorization: authorization.clone(),
        lane: RelayQuicStreamLane::Control,
        session_token: Some(session_token.clone()),
    };

    let ctrl_header_bytes = serde_json::to_vec(&ctrl_header).map_err(|err| {
        StreamOpenError::Transport(RemoteTransportError::WebSocket(err.to_string()))
    })?;

    write_quic_mux_frame(&mut ctrl_send, &ctrl_header_bytes).await?;
    write_quic_mux_frame(&mut ctrl_send, init_packet).await?;

    // Open a sibling low-priority Bulk QUIC stream in the same 0-RTT flight so bulk StreamData
    // transfers never suffer stream-level HoL blocking or bufferbloat against Control RPCs/Pings.
    let bulk = match timeout(RELAY_QUIC_DIAL_TIMEOUT, conn.open_bi()).await {
        Ok(Ok((mut bulk_send, bulk_recv))) => {
            let _ = bulk_send.set_priority(QUIC_BULK_STREAM_PRIORITY);

            let bulk_header = RelayQuicOpenHeader {
                host_id: host_id.as_str().to_string(),
                authorization,
                lane: RelayQuicStreamLane::Bulk,
                session_token: Some(session_token),
            };

            let bulk_header_bytes = serde_json::to_vec(&bulk_header).map_err(|err| {
                StreamOpenError::Transport(RemoteTransportError::WebSocket(err.to_string()))
            })?;

            match write_quic_mux_frame(&mut bulk_send, &bulk_header_bytes).await {
                Ok(()) => Some(QuicMuxBulkStream::new(bulk_send, bulk_recv)),
                Err(StreamOpenError::ZeroRttRejected) => {
                    return Err(StreamOpenError::ZeroRttRejected);
                }
                Err(_) => None,
            }
        }
        _ => None,
    };

    Ok((ctrl_send, ctrl_recv, bulk))
}

async fn write_quic_mux_frame(
    send: &mut QuicSendStream,
    bytes: &[u8],
) -> Result<(), StreamOpenError> {
    if bytes.len() > MAX_WT_MESSAGE_BYTES {
        return Err(StreamOpenError::Transport(RemoteTransportError::WebSocket(
            format!("QUIC frame exceeds limit ({} bytes)", bytes.len()),
        )));
    }

    let len_le = (bytes.len() as u32).to_le_bytes();

    send.write_all(&len_le).await.map_err(|err| match err {
        quinn::WriteError::ZeroRttRejected => StreamOpenError::ZeroRttRejected,
        other => StreamOpenError::Transport(RemoteTransportError::WebSocket(other.to_string())),
    })?;

    send.write_all(bytes).await.map_err(|err| match err {
        quinn::WriteError::ZeroRttRejected => StreamOpenError::ZeroRttRejected,
        other => StreamOpenError::Transport(RemoteTransportError::WebSocket(other.to_string())),
    })
}
