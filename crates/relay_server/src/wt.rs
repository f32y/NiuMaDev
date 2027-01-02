//! Optional HTTP/3 WebTransport (QUIC) listener for self-hosted VPS Relay servers.
//!
//! Accepts client sessions at `/v4/client/{hostId}` (authenticated via `Authorization: Bearer` or
//! `?ticket=<hmac-ticket>`) and bridges 4-byte little-endian length-prefixed binary frames to the
//! host's warm standby or on-demand WebSocket data channel.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::{SinkExt, StreamExt};
use http::header::{HeaderMap, HeaderName, HeaderValue, ORIGIN};
use nmd_remote_core::transport_policy::WS_CLOSE_HOST_OFFLINE;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tracing::{debug, info, warn};
use wtransport::endpoint::{IncomingSession, endpoint_side};
use wtransport::error::StreamReadExactError;
use wtransport::tls::self_signed::time::{Duration as TimeDuration, OffsetDateTime};
use wtransport::{Endpoint, Identity, RecvStream, SendStream, ServerConfig, VarInt};

use crate::auth::{extract_client_ip, verify_relay_ticket};
use crate::state::{HostSocketAcquisition, UpgradedWs};
use crate::{AppContext, MAX_RELAY_FRAME_BYTES, parse_client_path};

/// TLS identity source for the VPS Relay WebTransport endpoint.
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

/// Optional WebTransport/QUIC listener configuration for [`crate::RelayServer`].
#[derive(Clone, Debug)]
pub struct RelayWebTransportConfig {
    pub bind_addr: SocketAddr,
    pub tls: RelayWebTransportTls,
}

pub(crate) struct WebTransportRuntime {
    pub(crate) local_addr: SocketAddr,
    pub(crate) cert_sha256_b64url: Option<String>,
    endpoint: Option<Arc<Endpoint<endpoint_side::Server>>>,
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

        let server_cfg = ServerConfig::builder()
            .with_bind_address(config.bind_addr)
            .with_identity(identity)
            .keep_alive_interval(Some(Duration::from_secs(15)))
            .max_idle_timeout(Some(Duration::from_secs(60)))
            .expect("valid WebTransport idle timeout")
            .build();

        let endpoint = Arc::new(Endpoint::server(server_cfg)?);
        let local_addr = endpoint.local_addr()?;
        let accept_endpoint = Arc::clone(&endpoint);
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

                    incoming = accept_endpoint.accept() => {
                        let session_ctx = Arc::clone(&ctx);
                        tokio::spawn(async move {
                            handle_wt_session(incoming, session_ctx).await;
                        });
                    }
                }
            }
        });

        info!(%local_addr, "NiuMaDev v4 VPS Relay WebTransport listening");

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
            endpoint.close(VarInt::from_u32(1000), b"shutdown");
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
            endpoint.close(VarInt::from_u32(1000), b"shutdown");
        }
    }
}

async fn handle_wt_session(incoming: IncomingSession, ctx: Arc<AppContext>) {
    let request = match incoming.await {
        Ok(req) => req,
        Err(err) => {
            debug!(error = %err, "WebTransport incoming session failed");
            return;
        }
    };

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

async fn resolve_acquired_host_ws(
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

            wt_frame = read_wt_frame(&mut wt_recv) => {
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
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) | Some(Ok(Message::Text(_))) => {}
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

async fn read_wt_frame(recv: &mut RecvStream) -> Result<Option<Vec<u8>>, String> {
    let mut len_buf = [0u8; 4];

    if let Err(err) = recv.read_exact(&mut len_buf).await {
        return match err {
            StreamReadExactError::FinishedEarly(0) => Ok(None),
            other => Err(other.to_string()),
        };
    }

    let len = u32::from_le_bytes(len_buf) as usize;

    if len > MAX_RELAY_FRAME_BYTES {
        return Err(format!("WebTransport frame exceeds limit ({len} bytes)"));
    }

    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload)
        .await
        .map_err(|err| err.to_string())?;

    Ok(Some(payload))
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
