//! Single-owner Tokio actor managing persistent WebSocket multiplexed connections (`/v4/client/mux`)
//! to self-hosted VPS Relay servers.
//!
//! Serves as the TCP/WSS counterpart to [`crate::RelayQuicMuxPool`] on networks where UDP/QUIC is
//! blocked:
//! - First host dial piggybacks its `WsMuxFrame::Open` (with Noise `msg1`) in the `X-NMD-Mux-Open`
//!   HTTP Upgrade header so cold connect preserves 2-RTT latency.
//! - Subsequent hosts or reconnects behind the same VPS Relay reuse the existing WebSocket with
//!   zero TCP/TLS/WS handshake overhead (1 RTT end-to-end).
//! - Relays that do not implement `/v4/client/mux` (such as Cloudflare Workers returning 404/400)
//!   are cached as unsupported so callers immediately fall back to `/v4/client/{hostId}`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::{SinkExt, StreamExt};
use nmd_base::id::DeviceId;
use nmd_remote_core::transport_policy::{
    RELAY_DIAL_TIMEOUT_MS, WS_CLOSE_NORMAL, WS_MUX_OPEN_HEADER, WsMuxFrame,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_tungstenite::connect_async_tls_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::debug;

use crate::error::RemoteTransportError;
use crate::utils::{shared_tls_connector, to_ws_origin};
use crate::ws_channel::{RemoteWsStream, WsMuxChannel, WsMuxInMsg, WsMuxOutMsg};

const POOL_CMD_CAP: usize = 64;
const MUX_OUTBOUND_CAP: usize = 256;
const MUX_CHANNEL_INBOUND_CAP: usize = 128;
const RELAY_WS_DIAL_TIMEOUT: Duration = Duration::from_millis(RELAY_DIAL_TIMEOUT_MS);

/// Snapshot of [`RelayWsMuxPool`] runtime counters for diagnostics and integration tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelayWsMuxStats {
    pub connections_established: u64,
    pub reused_connection_channels: u64,
    pub channels_opened: u64,
}

#[derive(Default)]
struct WsMuxCounters {
    connections_established: AtomicU64,
    reused_connection_channels: AtomicU64,
    channels_opened: AtomicU64,
}

impl WsMuxCounters {
    fn snapshot(&self) -> RelayWsMuxStats {
        RelayWsMuxStats {
            connections_established: self.connections_established.load(Ordering::Relaxed),
            reused_connection_channels: self.reused_connection_channels.load(Ordering::Relaxed),
            channels_opened: self.channels_opened.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WsMuxPoolKey {
    ws_origin: String,
    access_key: String,
}

pub(crate) enum WsMuxOpenError {
    /// Relay returned HTTP 400/404/405 for `/v4/client/mux`; caller should fall back to `/v4/client/{hostId}`.
    Unsupported,
    Transport(RemoteTransportError),
}

struct PendingOpenRequest {
    host_id: DeviceId,
    init_packet: Vec<u8>,
    reply: oneshot::Sender<Result<WsMuxChannel, WsMuxOpenError>>,
}

struct ActiveMuxConnection {
    cmd_tx: mpsc::Sender<MuxConnCmd>,
    next_channel_id: u32,
}

enum MuxConnCmd {
    OpenChannel {
        channel_id: u32,
        host_id: String,
        init_packet: Vec<u8>,
        in_tx: mpsc::Sender<WsMuxInMsg>,
        already_piggybacked: bool,
    },
    Outbound(WsMuxOutMsg),
    Shutdown,
}

enum SlotState {
    Connecting { waiters: Vec<PendingOpenRequest> },
    Connected(ActiveMuxConnection),
}

enum PoolCmd {
    Open {
        key: WsMuxPoolKey,
        req: PendingOpenRequest,
    },
    DialFinished {
        key: WsMuxPoolKey,
        result: Result<DialedMuxConn, WsMuxOpenError>,
    },
    ConnectionClosed {
        key: WsMuxPoolKey,
    },
    DropConnections {
        reply: oneshot::Sender<()>,
    },
}

struct DialedMuxConn {
    conn: ActiveMuxConnection,
    first_channel: WsMuxChannel,
    first_reply: oneshot::Sender<Result<WsMuxChannel, WsMuxOpenError>>,
}

/// Cloneable handle to the single-owner Tokio actor managing persistent `/v4/client/mux` sockets.
#[derive(Clone)]
pub struct RelayWsMuxPool {
    cmd_tx: mpsc::Sender<PoolCmd>,
    counters: Arc<WsMuxCounters>,
}

impl RelayWsMuxPool {
    pub fn spawn() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(POOL_CMD_CAP);
        let counters = Arc::new(WsMuxCounters::default());

        let actor = RelayWsMuxActor {
            cmd_tx: cmd_tx.clone(),
            counters: Arc::clone(&counters),
            slots: HashMap::new(),
            unsupported_origins: HashSet::new(),
        };

        tokio::spawn(actor.run(cmd_rx));

        Self { cmd_tx, counters }
    }

    pub fn stats(&self) -> RelayWsMuxStats {
        self.counters.snapshot()
    }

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

    pub(crate) async fn open_host_channel(
        &self,
        relay_url: &str,
        host_id: &DeviceId,
        access_key: &str,
        init_packet: Vec<u8>,
    ) -> Result<WsMuxChannel, WsMuxOpenError> {
        let ws_origin = to_ws_origin(relay_url).map_err(WsMuxOpenError::Transport)?;
        let key = WsMuxPoolKey {
            ws_origin,
            access_key: access_key.to_string(),
        };

        let (reply, rx) = oneshot::channel();

        self.cmd_tx
            .send(PoolCmd::Open {
                key,
                req: PendingOpenRequest {
                    host_id: host_id.clone(),
                    init_packet,
                    reply,
                },
            })
            .await
            .map_err(|_| {
                WsMuxOpenError::Transport(RemoteTransportError::ChannelClosed(
                    "relay WS mux pool stopped".into(),
                ))
            })?;

        rx.await.map_err(|_| {
            WsMuxOpenError::Transport(RemoteTransportError::ChannelClosed(
                "relay WS mux pool dropped".into(),
            ))
        })?
    }
}

struct RelayWsMuxActor {
    cmd_tx: mpsc::Sender<PoolCmd>,
    counters: Arc<WsMuxCounters>,
    slots: HashMap<WsMuxPoolKey, SlotState>,
    unsupported_origins: HashSet<String>,
}

impl RelayWsMuxActor {
    async fn run(mut self, mut cmd_rx: mpsc::Receiver<PoolCmd>) {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                PoolCmd::Open { key, req } => self.handle_open(key, req),
                PoolCmd::DialFinished { key, result } => self.handle_dial_finished(key, result),
                PoolCmd::ConnectionClosed { key } => {
                    if matches!(self.slots.get(&key), Some(SlotState::Connected(_))) {
                        self.slots.remove(&key);
                    }
                }
                PoolCmd::DropConnections { reply } => {
                    for (_, slot) in self.slots.drain() {
                        if let SlotState::Connected(active) = slot {
                            let _ = active.cmd_tx.try_send(MuxConnCmd::Shutdown);
                        }
                    }

                    let _ = reply.send(());
                }
            }
        }
    }

    fn handle_open(&mut self, key: WsMuxPoolKey, req: PendingOpenRequest) {
        if self.unsupported_origins.contains(&key.ws_origin) {
            let _ = req.reply.send(Err(WsMuxOpenError::Unsupported));
            return;
        }

        let req = if let Some(slot) = self.slots.get_mut(&key) {
            match slot {
                SlotState::Connected(active) if !active.cmd_tx.is_closed() => {
                    match open_channel_on_active(active, req.host_id, req.init_packet) {
                        Ok(ch) => {
                            self.counters
                                .channels_opened
                                .fetch_add(1, Ordering::Relaxed);
                            self.counters
                                .reused_connection_channels
                                .fetch_add(1, Ordering::Relaxed);
                            let _ = req.reply.send(Ok(ch));

                            return;
                        }
                        Err((host_id, init_packet)) => PendingOpenRequest {
                            host_id,
                            init_packet,
                            reply: req.reply,
                        },
                    }
                }
                SlotState::Connecting { waiters } => {
                    waiters.push(req);
                    return;
                }
                SlotState::Connected(_) => req,
            }
        } else {
            req
        };

        self.slots
            .insert(key.clone(), SlotState::Connecting { waiters: vec![] });

        let cmd_tx = self.cmd_tx.clone();
        let counters = Arc::clone(&self.counters);

        tokio::spawn(async move {
            let result = dial_mux_ws(key.clone(), req, cmd_tx.clone(), counters).await;
            let _ = cmd_tx.send(PoolCmd::DialFinished { key, result }).await;
        });
    }

    fn handle_dial_finished(
        &mut self,
        key: WsMuxPoolKey,
        result: Result<DialedMuxConn, WsMuxOpenError>,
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
            Ok(mut dialed) => {
                let _ = dialed.first_reply.send(Ok(dialed.first_channel));

                for waiter in waiters {
                    match open_channel_on_active(
                        &mut dialed.conn,
                        waiter.host_id,
                        waiter.init_packet,
                    ) {
                        Ok(ch) => {
                            self.counters
                                .channels_opened
                                .fetch_add(1, Ordering::Relaxed);
                            self.counters
                                .reused_connection_channels
                                .fetch_add(1, Ordering::Relaxed);
                            let _ = waiter.reply.send(Ok(ch));
                        }
                        Err(_) => {
                            let _ = waiter.reply.send(Err(WsMuxOpenError::Transport(
                                RemoteTransportError::ChannelClosed("relay WS mux closed".into()),
                            )));
                        }
                    }
                }

                self.slots.insert(key, SlotState::Connected(dialed.conn));
            }
            Err(WsMuxOpenError::Unsupported) => {
                self.unsupported_origins.insert(key.ws_origin);
                for waiter in waiters {
                    let _ = waiter.reply.send(Err(WsMuxOpenError::Unsupported));
                }
            }
            Err(WsMuxOpenError::Transport(err)) => {
                let msg = err.to_string();

                for waiter in waiters {
                    let _ = waiter.reply.send(Err(WsMuxOpenError::Transport(
                        RemoteTransportError::WebSocket(msg.clone()),
                    )));
                }
            }
        }
    }
}

fn open_channel_on_active(
    active: &mut ActiveMuxConnection,
    host_id: DeviceId,
    init_packet: Vec<u8>,
) -> Result<WsMuxChannel, (DeviceId, Vec<u8>)> {
    let channel_id = active.next_channel_id;
    active.next_channel_id = active.next_channel_id.wrapping_add(1).max(1);

    let (in_tx, in_rx) = mpsc::channel::<WsMuxInMsg>(MUX_CHANNEL_INBOUND_CAP);
    let (out_tx, mut out_rx) = mpsc::channel::<WsMuxOutMsg>(MUX_OUTBOUND_CAP);

    if let Err(err) = active.cmd_tx.try_send(MuxConnCmd::OpenChannel {
        channel_id,
        host_id: host_id.as_str().to_string(),
        init_packet,
        in_tx,
        already_piggybacked: false,
    }) {
        let init_packet = match err.into_inner() {
            MuxConnCmd::OpenChannel { init_packet, .. } => init_packet,
            _ => Vec::new(),
        };

        return Err((host_id, init_packet));
    }

    let mux_cmd_tx = active.cmd_tx.clone();

    tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if mux_cmd_tx.send(MuxConnCmd::Outbound(msg)).await.is_err() {
                break;
            }
        }
    });

    Ok(WsMuxChannel::new(channel_id, out_tx, in_rx))
}

async fn dial_mux_ws(
    key: WsMuxPoolKey,
    first_req: PendingOpenRequest,
    pool_cmd_tx: mpsc::Sender<PoolCmd>,
    counters: Arc<WsMuxCounters>,
) -> Result<DialedMuxConn, WsMuxOpenError> {
    let url = format!("{}/v4/client/mux", key.ws_origin);
    let mut request = url
        .into_client_request()
        .map_err(|err| WsMuxOpenError::Transport(RemoteTransportError::Config(err.to_string())))?;

    let auth_val = HeaderValue::from_str(&format!("Bearer {}", key.access_key))
        .map_err(|err| WsMuxOpenError::Transport(RemoteTransportError::Config(err.to_string())))?;
    request.headers_mut().insert("Authorization", auth_val);

    // Piggyback channel 1's Open(host_id, init_packet) into the Upgrade header so cold mux
    // connects match the 2-RTT latency of `/v4/client/{hostId}`.
    let first_channel_id = 1u32;

    let open_frame = WsMuxFrame::Open {
        channel_id: first_channel_id,
        host_id: first_req.host_id.as_str().to_string(),
        init_packet: first_req.init_packet.clone(),
    };
    let encoded_open = URL_SAFE_NO_PAD.encode(open_frame.encode());

    if let Ok(hdr_val) = HeaderValue::from_str(&encoded_open) {
        request.headers_mut().insert(WS_MUX_OPEN_HEADER, hdr_val);
    }

    let ws_stream = match timeout(
        RELAY_WS_DIAL_TIMEOUT,
        connect_async_tls_with_config(request, None, true, Some(shared_tls_connector())),
    )
    .await
    {
        Ok(Ok((ws, _resp))) => ws,
        Ok(Err(WsError::Http(resp))) if matches!(resp.status().as_u16(), 400 | 404 | 405) => {
            debug!(origin = %key.ws_origin, status = %resp.status(), "relay does not support /v4/client/mux");
            let _ = first_req.reply.send(Err(WsMuxOpenError::Unsupported));
            return Err(WsMuxOpenError::Unsupported);
        }
        Ok(Err(err)) => {
            let msg = err.to_string();

            let _ = first_req.reply.send(Err(WsMuxOpenError::Transport(
                RemoteTransportError::WebSocket(msg.clone()),
            )));

            return Err(WsMuxOpenError::Transport(RemoteTransportError::WebSocket(
                msg,
            )));
        }
        Err(_) => {
            let _ = first_req.reply.send(Err(WsMuxOpenError::Transport(
                RemoteTransportError::HandshakeTimeout,
            )));

            return Err(WsMuxOpenError::Transport(
                RemoteTransportError::HandshakeTimeout,
            ));
        }
    };

    counters
        .connections_established
        .fetch_add(1, Ordering::Relaxed);
    counters.channels_opened.fetch_add(1, Ordering::Relaxed);

    let (conn_cmd_tx, conn_cmd_rx) = mpsc::channel::<MuxConnCmd>(MUX_OUTBOUND_CAP);
    let (in_tx, in_rx) = mpsc::channel::<WsMuxInMsg>(MUX_CHANNEL_INBOUND_CAP);
    let (out_tx, mut out_rx) = mpsc::channel::<WsMuxOutMsg>(MUX_OUTBOUND_CAP);

    let _ = conn_cmd_tx.try_send(MuxConnCmd::OpenChannel {
        channel_id: first_channel_id,
        host_id: first_req.host_id.as_str().to_string(),
        init_packet: Vec::new(),
        in_tx,
        already_piggybacked: true,
    });

    let forward_tx = conn_cmd_tx.clone();

    tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if forward_tx.send(MuxConnCmd::Outbound(msg)).await.is_err() {
                break;
            }
        }
    });

    let key_for_task = key.clone();

    tokio::spawn(async move {
        run_mux_ws_connection(ws_stream, conn_cmd_rx).await;
        let _ = pool_cmd_tx
            .send(PoolCmd::ConnectionClosed { key: key_for_task })
            .await;
    });

    Ok(DialedMuxConn {
        conn: ActiveMuxConnection {
            cmd_tx: conn_cmd_tx,
            next_channel_id: 2,
        },
        first_channel: WsMuxChannel::new(first_channel_id, out_tx, in_rx),
        first_reply: first_req.reply,
    })
}

async fn run_mux_ws_connection(mut ws: RemoteWsStream, mut cmd_rx: mpsc::Receiver<MuxConnCmd>) {
    let mut channels: HashMap<u32, mpsc::Sender<WsMuxInMsg>> = HashMap::new();

    loop {
        tokio::select! {
            biased;

            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(MuxConnCmd::OpenChannel {
                        channel_id,
                        host_id,
                        init_packet,
                        in_tx,
                        already_piggybacked,
                    }) => {
                        channels.insert(channel_id, in_tx);

                        if !already_piggybacked {
                            let encoded = WsMuxFrame::Open {
                                channel_id,
                                host_id,
                                init_packet,
                            }
                            .encode();

                            if ws.send(Message::Binary(encoded.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(MuxConnCmd::Outbound(WsMuxOutMsg::Data {
                        channel_id,
                        payload,
                    })) => {
                        let encoded = WsMuxFrame::Data {
                            channel_id,
                            payload,
                        }
                        .encode();

                        if ws.send(Message::Binary(encoded.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(MuxConnCmd::Outbound(WsMuxOutMsg::Close {
                        channel_id,
                        code,
                        reason,
                    })) => {
                        channels.remove(&channel_id);

                        let encoded = WsMuxFrame::Close {
                            channel_id,
                            code,
                            reason,
                        }
                        .encode();

                        if ws.send(Message::Binary(encoded.into())).await.is_err() {
                            break;
                        }
                    }
                    Some(MuxConnCmd::Shutdown) | None => {
                        let _ = ws.close(None).await;
                        break;
                    }
                }
            }

            inbound = ws.next() => {
                match inbound {
                    Some(Ok(Message::Binary(bytes))) => {
                        let Ok(frame) = WsMuxFrame::decode(&bytes) else {
                            break;
                        };

                        match frame {
                            WsMuxFrame::Data {
                                channel_id,
                                payload,
                            } => {
                                if let Some(tx) = channels.get(&channel_id)
                                    && tx.send(WsMuxInMsg::Binary(payload)).await.is_err()
                                {
                                    channels.remove(&channel_id);

                                    let close = WsMuxFrame::Close {
                                        channel_id,
                                        code: WS_CLOSE_NORMAL,
                                        reason: String::new(),
                                    }
                                    .encode();
                                    let _ = ws.send(Message::Binary(close.into())).await;
                                }
                            }
                            WsMuxFrame::Close {
                                channel_id,
                                code,
                                reason,
                            } => {
                                if let Some(tx) = channels.remove(&channel_id) {
                                    let _ = tx.send(WsMuxInMsg::Closed { code, reason }).await;
                                }
                            }
                            WsMuxFrame::Open { .. } => {}
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if ws.send(Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_)))
                    | Some(Ok(Message::Frame(_)))
                    | Some(Ok(Message::Text(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                }
            }
        }
    }

    channels.clear();
}
