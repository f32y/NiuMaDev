//! Optional dual-ALPN QUIC listener for self-hosted VPS Relay servers.
//!
//! Serves two protocols on the same UDP socket:
//! 1. `nmd-relay-v4` (native Raw QUIC): supports TLS 1.3 0-RTT Early Data and single-connection
//!    multi-host stream multiplexing (each bidirectional stream opens an independent host session
//!    via [`RelayQuicOpenHeader`] followed immediately by Noise `msg1` in the same 0-RTT flight).
//! 2. `h3` (W3C HTTP/3 WebTransport): serves browser/WebTransport clients at `/v4/client/{hostId}`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::{SinkExt, StreamExt};
use http::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, ORIGIN};
use nmd_remote_core::transport_policy::{
    RELAY_QUIC_MUX_ALPN, RelayQuicOpenHeader, RelayQuicStreamLane, WS_CLOSE_DEVICE_REVOKED,
    WS_CLOSE_HOST_OFFLINE, WS_CLOSE_NORMAL,
};
use nmd_remote_core::{LengthPrefixedFrameReader, TRANSPORT_LANE_BULK};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tracing::{debug, info, warn};
use wtransport::endpoint::{IncomingSessionFuture, SessionRequest};
use wtransport::quinn::crypto::rustls::{
    HandshakeData as QuicHandshakeData, QuicServerConfig as QuicRustlsServerConfig,
};
use wtransport::quinn::{
    self, Connection as QuicConnection, Endpoint as QuicEndpoint, Incoming as QuicIncoming,
    RecvStream as QuicRecvStream, SendStream as QuicSendStream, ServerConfig as QuicServerConfig,
    TransportConfig, VarInt as QuicVarInt,
};
use wtransport::tls::self_signed::time::{Duration as TimeDuration, OffsetDateTime};
use wtransport::tls::server::build_default_tls_config;
use wtransport::{Identity, RecvStream, SendStream, VarInt};

use crate::auth::{extract_client_ip, verify_relay_ticket};
use crate::state::{HostSocketAcquisition, UpgradedWs};
use crate::{AppContext, MAX_RELAY_FRAME_BYTES, parse_client_path};

const MAX_QUIC_OPEN_HEADER_BYTES: usize = 4096;
const QUIC_OPEN_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// TLS identity source for the VPS Relay QUIC/WebTransport endpoint.
#[derive(Clone, Debug)]
pub enum RelayWebTransportTls {
    /// Load PEM certificate chain and PKCS#8 private key files from disk.
    PemFiles {
        cert_path: PathBuf,
        key_path: PathBuf,
    },
    /// Generate an ephemeral 13-day ECDSA P-256 self-signed certificate (W3C cert-hash compliant).
    SelfSigned { subject_alt_names: Vec<String> },
}

/// Optional QUIC/WebTransport listener configuration for [`crate::RelayServer`].
#[derive(Clone, Debug)]
pub struct RelayWebTransportConfig {
    pub bind_addr: SocketAddr,
    pub tls: RelayWebTransportTls,
}

pub(crate) struct WebTransportRuntime {
    pub(crate) local_addr: SocketAddr,
    pub(crate) cert_sha256_b64url: Option<String>,
    endpoint: Option<QuicEndpoint>,
    task: Option<JoinHandle<()>>,
}

impl WebTransportRuntime {
    pub(crate) async fn bind(
        config: RelayWebTransportConfig,
        ctx: Arc<AppContext>,
    ) -> Result<Self, anyhow::Error> {
        let identity = match config.tls {
            RelayWebTransportTls::PemFiles {
                cert_path,
                key_path,
            } => Identity::load_pemfiles(&cert_path, &key_path).await?,
            RelayWebTransportTls::SelfSigned { subject_alt_names } => {
                let sans: Vec<String> = if subject_alt_names.is_empty() {
                    vec!["localhost".to_string(), "127.0.0.1".to_string()]
                } else {
                    subject_alt_names
                };

                let not_before = OffsetDateTime::now_utc() - TimeDuration::minutes(5);
                let not_after = OffsetDateTime::now_utc() + TimeDuration::days(13);

                Identity::self_signed_builder()
                    .subject_alt_names(sans)
                    .validity_period(not_before, not_after)
                    .build()?
            }
        };

        let cert_sha256_b64url = identity
            .certificate_chain()
            .as_slice()
            .first()
            .map(|cert| URL_SAFE_NO_PAD.encode(Sha256::digest(cert.der())));

        let mut tls_config = build_default_tls_config(identity);
        // Advertise native 0-RTT mux ALPN alongside HTTP/3 WebTransport on the same UDP socket.
        tls_config.alpn_protocols = vec![RELAY_QUIC_MUX_ALPN.to_vec(), b"h3".to_vec()];
        // QUIC requires max_early_data_size == u32::MAX to enable TLS 1.3 0-RTT Early Data.
        tls_config.max_early_data_size = u32::MAX;

        let quic_crypto = QuicRustlsServerConfig::try_from(tls_config)?;
        let mut quic_server_cfg = QuicServerConfig::with_crypto(Arc::new(quic_crypto));

        let mut transport = TransportConfig::default();
        transport.keep_alive_interval(Some(Duration::from_secs(15)));
        transport.max_idle_timeout(Some(Duration::from_secs(60).try_into()?));
        quic_server_cfg.transport_config(Arc::new(transport));

        let endpoint = QuicEndpoint::server(quic_server_cfg, config.bind_addr)?;
        let local_addr = endpoint.local_addr()?;
        let accept_endpoint = endpoint.clone();
        let mut shutdown_rx = ctx.shutdown_tx.subscribe();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;

                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    maybe_incoming = accept_endpoint.accept() => {
                        let Some(incoming) = maybe_incoming else {
                            break;
                        };

                        let session_ctx = Arc::clone(&ctx);
                        tokio::spawn(async move {
                            handle_quic_incoming(incoming, session_ctx).await;
                        });
                    }
                }
            }
        });

        info!(%local_addr, "NiuMaDev v4 VPS Relay QUIC/WebTransport listening");

        Ok(Self {
            local_addr,
            cert_sha256_b64url,
            endpoint: Some(endpoint),
            task: Some(task),
        })
    }

    pub(crate) async fn shutdown(mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }

        if let Some(endpoint) = self.endpoint.take() {
            endpoint.close(QuicVarInt::from_u32(1000), b"shutdown");
            let _ = timeout(Duration::from_millis(500), endpoint.wait_idle()).await;
        }
    }
}

impl Drop for WebTransportRuntime {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }

        if let Some(endpoint) = self.endpoint.take() {
            endpoint.close(QuicVarInt::from_u32(1000), b"shutdown");
        }
    }
}

async fn handle_quic_incoming(incoming: QuicIncoming, ctx: Arc<AppContext>) {
    let mut connecting = match incoming.accept() {
        Ok(c) => c,
        Err(err) => {
            debug!(error = %err, "QUIC incoming accept failed");
            return;
        }
    };

    // Inspect negotiated ALPN as soon as ClientHello finishes so native mux connections can
    // enter 0-RTT immediately while browser WebTransport (`h3`) enters wtransport untouched.
    let is_native_mux = connecting
        .handshake_data()
        .await
        .ok()
        .and_then(|data| data.downcast::<QuicHandshakeData>().ok())
        .and_then(|hd| hd.protocol)
        .is_some_and(|alpn| alpn.as_slice() == RELAY_QUIC_MUX_ALPN);

    if is_native_mux {
        let (conn, zero_rtt_accepted) = match connecting.into_0rtt() {
            Ok((conn, accepted)) => (conn, Some(accepted)),
            Err(connecting) => match connecting.await {
                Ok(conn) => (conn, None),
                Err(err) => {
                    debug!(error = %err, "QUIC native mux handshake failed");
                    return;
                }
            },
        };

        handle_native_quic_mux(conn, zero_rtt_accepted, ctx).await;
    } else {
        let request = match IncomingSessionFuture::with_quic_connecting(connecting).await {
            Ok(req) => req,
            Err(err) => {
                debug!(error = %err, "WebTransport incoming session failed");
                return;
            }
        };

        handle_wt_request(request, ctx).await;
    }
}

const QUIC_CTRL_STREAM_PRIORITY: i32 = 10;
const QUIC_BULK_STREAM_PRIORITY: i32 = 0;
const QUIC_BULK_WRITER_QUEUE_CAP: usize = 32;
const MAX_PENDING_BULK_PAIRS: usize = 64;

enum BulkStreamSlot {
    Ready(QuicSendStream, QuicRecvStream),
    Waiting(oneshot::Sender<(QuicSendStream, QuicRecvStream)>),
}

type BulkPairTable = Arc<Mutex<HashMap<String, BulkStreamSlot>>>;

struct BulkQuicLane {
    tx: mpsc::Sender<Vec<u8>>,
    recv: QuicRecvStream,
    reader: LengthPrefixedFrameReader,
    writer_task: JoinHandle<()>,
}

impl BulkQuicLane {
    fn spawn(send: QuicSendStream, recv: QuicRecvStream) -> Self {
        let _ = send.set_priority(QUIC_BULK_STREAM_PRIORITY);
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUIC_BULK_WRITER_QUEUE_CAP);

        let writer_task = tokio::spawn(async move {
            let mut send = send;

            while let Some(bytes) = rx.recv().await {
                if write_quic_frame(&mut send, &bytes).await.is_err() {
                    break;
                }
            }

            let _ = send.finish();
        });

        Self {
            tx,
            recv,
            reader: LengthPrefixedFrameReader::default(),
            writer_task,
        }
    }

    fn abort(mut self, code: u16) {
        self.writer_task.abort();
        let _ = self.recv.stop(QuicVarInt::from_u32(u32::from(code)));
    }
}

/// Runs a persistent native QUIC mux connection where each client-initiated bidirectional stream
/// routes to an independent paired host session without affecting sibling streams.
async fn handle_native_quic_mux(
    conn: QuicConnection,
    zero_rtt_accepted: Option<quinn::ZeroRttAccepted>,
    ctx: Arc<AppContext>,
) {
    let peer_addr = conn.remote_address();
    let bulk_pairs: BulkPairTable = Arc::new(Mutex::new(HashMap::new()));

    if let Some(accepted) = zero_rtt_accepted {
        tokio::spawn(async move {
            let ok = accepted.await;
            debug!(%peer_addr, zero_rtt_accepted = ok, "QUIC native mux 0-RTT finalized");
        });
    }

    let mut shutdown_rx = ctx.shutdown_tx.subscribe();

    loop {
        tokio::select! {
            biased;

            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    conn.close(QuicVarInt::from_u32(1001), b"server shutting down");
                    break;
                }
            }

            accepted = conn.accept_bi() => {
                match accepted {
                    Ok((send, recv)) => {
                        let stream_ctx = Arc::clone(&ctx);
                        let stream_shutdown = ctx.shutdown_tx.subscribe();
                        let pairs = Arc::clone(&bulk_pairs);

                        tokio::spawn(async move {
                            handle_native_quic_host_stream(
                                peer_addr,
                                send,
                                recv,
                                pairs,
                                stream_ctx,
                                stream_shutdown,
                            )
                            .await;
                        });
                    }
                    Err(err) => {
                        debug!(%peer_addr, error = %err, "QUIC native mux connection closed");
                        break;
                    }
                }
            }
        }
    }
}

fn reset_quic_stream(send: &mut QuicSendStream, recv: &mut QuicRecvStream, code: u16) {
    let var_code = QuicVarInt::from_u32(u32::from(code));
    let _ = send.reset(var_code);
    let _ = recv.stop(var_code);
}

async fn handle_native_quic_host_stream(
    peer_addr: SocketAddr,
    mut send: QuicSendStream,
    mut recv: QuicRecvStream,
    bulk_pairs: BulkPairTable,
    ctx: Arc<AppContext>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut header_reader = LengthPrefixedFrameReader::default();

    let raw_header = match timeout(
        QUIC_OPEN_HEADER_TIMEOUT,
        read_quic_frame(&mut recv, &mut header_reader),
    )
    .await
    {
        Ok(Ok(Some(bytes))) if bytes.len() <= MAX_QUIC_OPEN_HEADER_BYTES => bytes,
        _ => {
            reset_quic_stream(&mut send, &mut recv, 1009);
            return;
        }
    };

    let Ok(open_hdr) = serde_json::from_slice::<RelayQuicOpenHeader>(&raw_header) else {
        reset_quic_stream(&mut send, &mut recv, 1002);
        return;
    };

    let host_id = open_hdr.host_id.trim().to_string();

    if host_id.is_empty() {
        reset_quic_stream(&mut send, &mut recv, 1002);
        return;
    }

    let mut headers = HeaderMap::new();

    if let Ok(val) = HeaderValue::from_str(&open_hdr.authorization) {
        headers.insert(AUTHORIZATION, val);
    }

    let client_ip = extract_client_ip(peer_addr, &headers, &ctx.trusted_proxies);

    if ctx.rate_limiter.is_failed_auth_limited(client_ip) {
        reset_quic_stream(&mut send, &mut recv, WS_CLOSE_DEVICE_REVOKED);
        return;
    }

    let auth = ctx.load_auth();

    let Some(user) = auth.access_keys.authenticate_bearer(&headers) else {
        ctx.rate_limiter.record_failed_auth(client_ip);
        reset_quic_stream(&mut send, &mut recv, WS_CLOSE_DEVICE_REVOKED);
        return;
    };

    if !ctx.rate_limiter.allow_auth_burst(client_ip) {
        reset_quic_stream(&mut send, &mut recv, WS_CLOSE_DEVICE_REVOKED);
        return;
    }

    if !ctx.bindings.verify_owner(&host_id, &user) {
        reset_quic_stream(&mut send, &mut recv, WS_CLOSE_HOST_OFFLINE);
        return;
    }

    // Secondary Bulk lane pairs with its sibling Control stream by (user, host_id, session_token)
    // inside this single QUIC connection so bulk StreamData never stalls Control RPCs/Pings.
    if open_hdr.lane == RelayQuicStreamLane::Bulk {
        let Some(token) = open_hdr
            .session_token
            .filter(|t| !t.is_empty() && t.len() <= 128)
        else {
            reset_quic_stream(&mut send, &mut recv, 1002);
            return;
        };

        let _ = send.set_priority(QUIC_BULK_STREAM_PRIORITY);
        let pair_key = format!("{user}:{host_id}:{token}");

        let waiting_tx = {
            let mut table = bulk_pairs.lock();

            match table.remove(&pair_key) {
                Some(BulkStreamSlot::Waiting(tx)) => Some(tx),
                _ => {
                    if table.len() >= MAX_PENDING_BULK_PAIRS
                        && let Some(evict) = table.keys().next().cloned()
                    {
                        table.remove(&evict);
                    }

                    table.insert(pair_key, BulkStreamSlot::Ready(send, recv));

                    return;
                }
            }
        };

        if let Some(tx) = waiting_tx {
            let _ = tx.send((send, recv));
        }

        return;
    }

    let _ = send.set_priority(QUIC_CTRL_STREAM_PRIORITY);

    let pair_key = open_hdr
        .session_token
        .filter(|t| !t.is_empty() && t.len() <= 128)
        .map(|token| format!("{user}:{host_id}:{token}"));

    let (initial_bulk, pending_bulk_rx) = if let Some(ref key) = pair_key {
        let mut table = bulk_pairs.lock();

        match table.remove(key) {
            Some(BulkStreamSlot::Ready(b_send, b_recv)) => (Some((b_send, b_recv)), None),
            _ => {
                let (tx, rx) = oneshot::channel();

                if table.len() >= MAX_PENDING_BULK_PAIRS
                    && let Some(evict) = table.keys().next().cloned()
                {
                    table.remove(&evict);
                }

                table.insert(key.clone(), BulkStreamSlot::Waiting(tx));

                (None, Some(rx))
            }
        }
    } else {
        (None, None)
    };

    let Some(acquired) = ctx.hub.acquire_host_socket(&host_id) else {
        if let Some(ref key) = pair_key {
            bulk_pairs.lock().remove(key);
        }
        if let Some((mut b_send, mut b_recv)) = initial_bulk {
            reset_quic_stream(&mut b_send, &mut b_recv, WS_CLOSE_HOST_OFFLINE);
        }

        reset_quic_stream(&mut send, &mut recv, WS_CLOSE_HOST_OFFLINE);

        return;
    };

    let accept_timeout = ctx.accept_timeout;

    let Some(host_ws) =
        resolve_acquired_host_ws(acquired, &ctx, &host_id, accept_timeout, &mut shutdown_rx).await
    else {
        if let Some(ref key) = pair_key {
            bulk_pairs.lock().remove(key);
        }
        if let Some((mut b_send, mut b_recv)) = initial_bulk {
            reset_quic_stream(&mut b_send, &mut b_recv, WS_CLOSE_HOST_OFFLINE);
        }

        reset_quic_stream(&mut send, &mut recv, WS_CLOSE_HOST_OFFLINE);

        return;
    };

    bridge_quic_stream_and_ws(
        send,
        recv,
        initial_bulk,
        pending_bulk_rx,
        host_ws,
        &mut shutdown_rx,
    )
    .await;

    if let Some(key) = pair_key {
        bulk_pairs.lock().remove(&key);
    }
}

async fn bridge_quic_stream_and_ws(
    mut ctrl_send: QuicSendStream,
    mut ctrl_recv: QuicRecvStream,
    initial_bulk: Option<(QuicSendStream, QuicRecvStream)>,
    mut pending_bulk_rx: Option<oneshot::Receiver<(QuicSendStream, QuicRecvStream)>>,
    mut host_ws: UpgradedWs,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let mut ctrl_reader = LengthPrefixedFrameReader::default();
    let mut bulk = initial_bulk.map(|(s, r)| BulkQuicLane::spawn(s, r));

    loop {
        tokio::select! {
            biased;

            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = host_ws
                        .close(Some(CloseFrame {
                            code: CloseCode::Away,
                            reason: "server shutting down".into(),
                        }))
                        .await;

                    if let Some(b) = bulk.take() {
                        b.abort(1001);
                    }

                    reset_quic_stream(&mut ctrl_send, &mut ctrl_recv, 1001);

                    break;
                }
            }

            paired = async {
                pending_bulk_rx
                    .as_mut()
                    .expect("guarded by is_some()")
                    .await
            }, if pending_bulk_rx.is_some() => {
                pending_bulk_rx = None;
                if let Ok((b_send, b_recv)) = paired {
                    bulk = Some(BulkQuicLane::spawn(b_send, b_recv));
                }
            }

            ctrl_frame = read_quic_frame(&mut ctrl_recv, &mut ctrl_reader) => {
                match ctrl_frame {
                    Ok(Some(bytes)) => {
                        if host_ws.send(Message::Binary(bytes.into())).await.is_err() {
                            if let Some(b) = bulk.take() {
                                b.abort(WS_CLOSE_NORMAL);
                            }
                            reset_quic_stream(&mut ctrl_send, &mut ctrl_recv, WS_CLOSE_NORMAL);
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = host_ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "".into(),
                            }))
                            .await;

                        if let Some(b) = bulk.take() {
                            b.abort(WS_CLOSE_NORMAL);
                        }

                        break;
                    }
                    Err(err) => {
                        debug!(error = %err, "QUIC native mux control stream read ended");

                        let _ = host_ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "client stream closed".into(),
                            }))
                            .await;

                        if let Some(b) = bulk.take() {
                            b.abort(WS_CLOSE_NORMAL);
                        }

                        break;
                    }
                }
            }

            bulk_frame = async {
                let lane = bulk.as_mut().expect("guarded by is_some()");
                read_quic_frame(&mut lane.recv, &mut lane.reader).await
            }, if bulk.is_some() => {
                match bulk_frame {
                    Ok(Some(bytes)) => {
                        if host_ws.send(Message::Binary(bytes.into())).await.is_err() {
                            if let Some(b) = bulk.take() {
                                b.abort(WS_CLOSE_NORMAL);
                            }
                            reset_quic_stream(&mut ctrl_send, &mut ctrl_recv, WS_CLOSE_NORMAL);
                            break;
                        }
                    }
                    Ok(None) | Err(_) => {
                        if let Some(b) = bulk.take() {
                            b.abort(WS_CLOSE_NORMAL);
                        }
                    }
                }
            }

            ws_msg = host_ws.next() => {
                match ws_msg {
                    Some(Ok(Message::Binary(bytes))) => {
                        if bytes.len() > MAX_RELAY_FRAME_BYTES {
                            let _ = host_ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Size,
                                    reason: "message too large".into(),
                                }))
                                .await;

                            if let Some(b) = bulk.take() {
                                b.abort(1009);
                            }

                            reset_quic_stream(&mut ctrl_send, &mut ctrl_recv, 1009);

                            break;
                        }

                        // Route Bulk StreamData (0x01 lane tag) onto the dedicated low-priority
                        // QUIC Bulk stream so Control frames (0x00, priority 10) never queue behind
                        // saturated bulk downloads or suffer stream-level head-of-line blocking.
                        let is_bulk = bytes.first() == Some(&TRANSPORT_LANE_BULK);

                        if is_bulk && let Some(ref lane) = bulk {
                            if lane.tx.send(bytes.to_vec()).await.is_err() {
                                if let Some(b) = bulk.take() {
                                    b.abort(WS_CLOSE_NORMAL);
                                }
                                if write_quic_frame(&mut ctrl_send, &bytes).await.is_err() {
                                    let _ = host_ws
                                        .close(Some(CloseFrame {
                                            code: CloseCode::Normal,
                                            reason: "client closed".into(),
                                        }))
                                        .await;

                                    break;
                                }
                            }
                        } else if write_quic_frame(&mut ctrl_send, &bytes).await.is_err() {
                            let _ = host_ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Normal,
                                    reason: "client closed".into(),
                                }))
                                .await;

                            if let Some(b) = bulk.take() {
                                b.abort(WS_CLOSE_NORMAL);
                            }

                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if host_ws.send(Message::Pong(payload)).await.is_err() {
                            if let Some(b) = bulk.take() {
                                b.abort(WS_CLOSE_NORMAL);
                            }
                            reset_quic_stream(&mut ctrl_send, &mut ctrl_recv, WS_CLOSE_NORMAL);
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Frame(_)))
                    | Some(Ok(Message::Text(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        let code: u16 = frame
                            .as_ref()
                            .map(|cf| cf.code.into())
                            .unwrap_or(WS_CLOSE_NORMAL);

                        if let Some(b) = bulk.take() {
                            b.abort(code);
                        }

                        if code == WS_CLOSE_NORMAL {
                            let _ = ctrl_send.finish();
                        } else {
                            reset_quic_stream(&mut ctrl_send, &mut ctrl_recv, code);
                        }

                        break;
                    }
                    Some(Err(_)) | None => {
                        if let Some(b) = bulk.take() {
                            b.abort(WS_CLOSE_NORMAL);
                        }
                        let _ = ctrl_send.finish();
                        break;
                    }
                }
            }
        }
    }
}

async fn read_quic_frame(
    recv: &mut QuicRecvStream,
    reader: &mut LengthPrefixedFrameReader,
) -> Result<Option<Vec<u8>>, String> {
    loop {
        match recv.read(reader.next_read_slice()).await {
            Ok(Some(0)) => continue,
            Ok(Some(n)) => match reader.advance(n, MAX_RELAY_FRAME_BYTES) {
                Ok(Some(frame)) => return Ok(Some(frame)),
                Ok(None) => continue,
                Err(len) => return Err(format!("QUIC frame exceeds limit ({len} bytes)")),
            },
            Ok(None) => {
                return if reader.is_at_frame_boundary() {
                    Ok(None)
                } else {
                    Err("QUIC stream ended mid-frame".to_string())
                };
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

async fn write_quic_frame(send: &mut QuicSendStream, bytes: &[u8]) -> Result<(), String> {
    let len_le = (bytes.len() as u32).to_le_bytes();
    send.write_all(&len_le)
        .await
        .map_err(|err| err.to_string())?;
    send.write_all(bytes).await.map_err(|err| err.to_string())
}

async fn handle_wt_request(request: SessionRequest, ctx: Arc<AppContext>) {
    let peer_addr = request.remote_address();
    let full_path = request.path().to_string();

    let (path, query) = match full_path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (full_path.as_str(), None),
    };

    let Some(host_id) = parse_client_path(path).map(ToString::to_string) else {
        request.not_found().await;
        return;
    };

    let mut headers = HeaderMap::new();

    for (k, v) in request.headers() {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            headers.insert(name, val);
        }
    }

    if let Some(origin) = headers.get(ORIGIN).and_then(|v| v.to_str().ok())
        && !ctx.cors.is_allowed(origin)
    {
        request.forbidden().await;
        return;
    }

    let client_ip = extract_client_ip(peer_addr, &headers, &ctx.trusted_proxies);

    if ctx.rate_limiter.is_failed_auth_limited(client_ip) {
        request.forbidden().await;
        return;
    }

    let auth = ctx.load_auth();

    let user = if let Some(bearer_user) = auth.access_keys.authenticate_bearer(&headers) {
        Some(bearer_user)
    } else if let Some(ticket) = query.and_then(extract_ticket_query) {
        verify_relay_ticket(ticket, &auth.ticket_key, &auth.access_keys)
    } else {
        None
    };

    let Some(user) = user else {
        ctx.rate_limiter.record_failed_auth(client_ip);
        request.forbidden().await;
        return;
    };

    if !ctx.rate_limiter.allow_auth_burst(client_ip) {
        request.forbidden().await;
        return;
    }

    if !ctx.bindings.verify_owner(&host_id, &user) {
        if let Ok(conn) = request.accept().await {
            conn.close(
                VarInt::from_u32(u32::from(WS_CLOSE_HOST_OFFLINE)),
                b"host offline",
            );
        }

        return;
    }

    let Some(acquired) = ctx.hub.acquire_host_socket(&host_id) else {
        if let Ok(conn) = request.accept().await {
            conn.close(
                VarInt::from_u32(u32::from(WS_CLOSE_HOST_OFFLINE)),
                b"host offline",
            );
        }

        return;
    };

    let connection = match request.accept().await {
        Ok(conn) => conn,
        Err(err) => {
            if let HostSocketAcquisition::Pending(ref pending) = acquired {
                ctx.hub.remove_pending_client(&host_id, &pending.conn_id);
            }
            debug!(%host_id, error = %err, "WebTransport accept failed");
            return;
        }
    };

    let mut shutdown_rx = ctx.shutdown_tx.subscribe();
    let accept_timeout = ctx.accept_timeout;

    let (bidi_res, host_res) = tokio::join!(
        timeout(Duration::from_secs(10), connection.accept_bi()),
        resolve_acquired_host_ws(acquired, &ctx, &host_id, accept_timeout, &mut shutdown_rx),
    );

    let Ok(Ok((wt_send, wt_recv))) = bidi_res else {
        if let Some(mut host_ws) = host_res {
            let _ = host_ws
                .close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "client closed".into(),
                }))
                .await;
        }

        connection.close(VarInt::from_u32(1000), b"stream failed");

        return;
    };

    let Some(host_ws) = host_res else {
        connection.close(
            VarInt::from_u32(u32::from(WS_CLOSE_HOST_OFFLINE)),
            b"host unavailable",
        );
        return;
    };

    bridge_wt_and_ws(connection, wt_send, wt_recv, host_ws, &mut shutdown_rx).await;
}

pub(crate) async fn resolve_acquired_host_ws(
    acquired: HostSocketAcquisition,
    ctx: &AppContext,
    host_id: &str,
    accept_timeout: Duration,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Option<UpgradedWs> {
    match acquired {
        HostSocketAcquisition::Standby { host_rx, .. } => host_rx.await.ok(),
        HostSocketAcquisition::Pending(pending) => {
            let conn_id = pending.conn_id;
            let mut accept_rx = pending.accept_rx;
            let timer = sleep(accept_timeout);
            tokio::pin!(timer);

            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        ctx.hub.remove_pending_client(host_id, &conn_id);
                        return None;
                    }
                    ctx.hub.remove_pending_client(host_id, &conn_id);
                    None
                }

                _ = &mut timer => {
                    ctx.hub.remove_pending_client(host_id, &conn_id);
                    None
                }
                accepted = &mut accept_rx => accepted.ok(),
            }
        }
    }
}

async fn bridge_wt_and_ws(
    connection: wtransport::Connection,
    mut wt_send: SendStream,
    mut wt_recv: RecvStream,
    mut host_ws: UpgradedWs,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let mut wt_reader = LengthPrefixedFrameReader::default();

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    let _ = host_ws
                        .close(Some(CloseFrame {
                            code: CloseCode::Away,
                            reason: "server shutting down".into(),
                        }))
                        .await;

                    let _ = wt_send.finish().await;
                    connection.close(VarInt::from_u32(1001), b"server shutting down");

                    break;
                }
            }

            wt_frame = read_wt_frame(&mut wt_recv, &mut wt_reader) => {
                match wt_frame {
                    Ok(Some(bytes)) => {
                        if host_ws.send(Message::Binary(bytes.into())).await.is_err() {
                            connection.close(VarInt::from_u32(1000), b"host closed");
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = host_ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "".into(),
                            }))
                            .await;

                        break;
                    }
                    Err(err) => {
                        warn!(error = %err, "WebTransport relay client read error");

                        let _ = host_ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Error,
                                reason: "relay wt error".into(),
                            }))
                            .await;

                        connection.close(VarInt::from_u32(1009), b"bad frame");

                        break;
                    }
                }
            }

            ws_msg = host_ws.next() => {
                match ws_msg {
                    Some(Ok(Message::Binary(bytes))) => {
                        if bytes.len() > MAX_RELAY_FRAME_BYTES {
                            let _ = host_ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Size,
                                    reason: "message too large".into(),
                                }))
                                .await;

                            connection.close(VarInt::from_u32(1009), b"message too large");

                            break;
                        }

                        if write_wt_frame(&mut wt_send, &bytes).await.is_err() {
                            let _ = host_ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Normal,
                                    reason: "client closed".into(),
                                }))
                                .await;

                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if host_ws.send(Message::Pong(payload)).await.is_err() {
                            connection.close(VarInt::from_u32(1000), b"host closed");
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Frame(_)))
                    | Some(Ok(Message::Text(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        let code: u16 = frame
                            .as_ref()
                            .map(|cf| cf.code.into())
                            .unwrap_or(1000);
                        let reason = frame
                            .as_ref()
                            .map(|cf| cf.reason.as_str())
                            .unwrap_or("");
                        let _ = wt_send.finish().await;
                        connection.close(VarInt::from_u32(u32::from(code)), reason.as_bytes());

                        break;
                    }
                    Some(Err(_)) | None => {
                        let _ = wt_send.finish().await;
                        connection.close(VarInt::from_u32(1000), b"host closed");
                        break;
                    }
                }
            }
        }
    }
}

async fn read_wt_frame(
    recv: &mut RecvStream,
    reader: &mut LengthPrefixedFrameReader,
) -> Result<Option<Vec<u8>>, String> {
    loop {
        match recv.read(reader.next_read_slice()).await {
            Ok(Some(0)) => continue,
            Ok(Some(n)) => match reader.advance(n, MAX_RELAY_FRAME_BYTES) {
                Ok(Some(frame)) => return Ok(Some(frame)),
                Ok(None) => continue,
                Err(len) => return Err(format!("WebTransport frame exceeds limit ({len} bytes)")),
            },
            Ok(None) => {
                return if reader.is_at_frame_boundary() {
                    Ok(None)
                } else {
                    Err("WebTransport stream ended mid-frame".to_string())
                };
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

async fn write_wt_frame(send: &mut SendStream, bytes: &[u8]) -> Result<(), String> {
    let len_le = (bytes.len() as u32).to_le_bytes();
    send.write_all(&len_le)
        .await
        .map_err(|err| err.to_string())?;
    send.write_all(bytes).await.map_err(|err| err.to_string())
}

fn extract_ticket_query(query: &str) -> Option<&str> {
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("ticket=")
            && !val.is_empty()
        {
            return Some(val);
        }
    }

    None
}
