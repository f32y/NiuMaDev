//! Noise-encrypted multiplexed WebSocket and WebTransport channel shared by host and client.

pub use nmd_remote_core::transport_policy::{
    WS_CLOSE_DEVICE_REVOKED, WS_CLOSE_HOST_OFFLINE, WS_CLOSE_KEEPALIVE_TIMEOUT,
    WS_CLOSE_PAIRING_FAILED, WS_CLOSE_RELAY_QUOTA, WS_CLOSE_VERSION_MISMATCH,
};

use std::sync::Arc;
#[cfg(any(feature = "client", feature = "host"))]
use std::time::{Duration, Instant};

use futures::SinkExt;
#[cfg(any(feature = "client", feature = "host"))]
use futures::StreamExt;
use nmd_remote_core::STREAM_CLOSE_OK;
use nmd_remote_core::protocol::RemoteControlMessage;
#[cfg(feature = "client")]
use nmd_remote_core::protocol::{RemoteClientHello, RemoteHostHello};
#[cfg(any(feature = "client", feature = "host"))]
use nmd_remote_core::transport_policy::MAX_WT_MESSAGE_BYTES;
#[cfg(any(feature = "client", feature = "host"))]
use nmd_remote_core::transport_policy::{
    HANDSHAKE_TIMEOUT_MS, KEEPALIVE_IDLE_MS, KEEPALIVE_PONG_TIMEOUT_MS,
};
use nmd_remote_core::transport_policy::{WsCloseKind, classify_ws_close_code};
#[cfg(feature = "client")]
use nmd_remote_core::{ClientHandshakeMachine, DeviceKey, HandshakeError};
#[cfg(any(feature = "client", feature = "host"))]
use nmd_remote_core::{
    DecodedTransportPacket, EncryptedFrameCodec, FrameType, LengthPrefixedFrameReader,
    NoiseTransport, StreamClosePayload, TRANSPORT_LANE_BULK, encode_stream_window_update,
};
#[cfg(feature = "host")]
use nmd_remote_core::{Preface, PrefaceType, build_noise_prologue, decode_init_packet};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
#[cfg(any(feature = "client", feature = "host"))]
use tokio::time::{sleep, timeout};
#[cfg(any(feature = "client", feature = "host"))]
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
#[cfg(any(feature = "client", feature = "host"))]
use tracing::warn;
#[cfg(feature = "client")]
use wtransport::quinn::{
    ReadError as QuicReadError, RecvStream as QuicRecvStream, SendStream as QuicSendStream,
    VarInt as QuicVarInt,
};
#[cfg(any(feature = "client", feature = "host"))]
use wtransport::{
    Connection as WtConnection, RecvStream as WtRecvStream, SendStream as WtSendStream, VarInt,
};

use crate::error::RemoteTransportError;
#[cfg(feature = "host")]
use crate::lan_wt::IncomingWebTransportStream;

#[cfg(any(feature = "client", feature = "host"))]
const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(HANDSHAKE_TIMEOUT_MS);

#[cfg(any(feature = "client", feature = "host"))]
const KEEPALIVE_IDLE: Duration = Duration::from_millis(KEEPALIVE_IDLE_MS);

#[cfg(any(feature = "client", feature = "host"))]
const KEEPALIVE_PONG_TIMEOUT: Duration = Duration::from_millis(KEEPALIVE_PONG_TIMEOUT_MS);

#[cfg(any(feature = "client", feature = "host"))]
const OUTBOUND_HIGH_QUEUE_CAP: usize = 256;

#[cfg(any(feature = "client", feature = "host"))]
const OUTBOUND_MEDIUM_QUEUE_CAP: usize = 256;

#[cfg(any(feature = "client", feature = "host"))]
const OUTBOUND_BULK_QUEUE_CAP: usize = 128;

#[cfg(any(feature = "client", feature = "host"))]
const INBOUND_QUEUE_CAP: usize = 256;

/// Control responses larger than 16 KiB downgrade to the medium-priority queue so small interactive
/// commands, permission responses, and keepalive pings never wait behind bulk snapshots or diffs.
#[cfg(any(feature = "client", feature = "host"))]
const LARGE_CONTROL_RESPONSE_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelCloseReason {
    Normal,
    DeviceRevoked,
    HostOffline,
    RelayQuotaExceeded,
    KeepaliveTimeout,
    ProtocolError(String),
    Transport(String),
}

#[derive(Debug)]
pub enum ChannelInbound {
    Control(Box<RemoteControlMessage>),
    StreamData {
        stream: u32,
        bytes: Vec<u8>,
    },
    StreamWindowUpdate {
        stream: u32,
        credit_bytes: u32,
    },
    StreamClose {
        stream: u32,
        code: u16,
        reason: String,
    },
    StreamControl {
        stream: u32,
        bytes: Vec<u8>,
    },
    Closed(ChannelCloseReason),
}

#[cfg_attr(not(any(feature = "client", feature = "host")), allow(dead_code))]
enum HighOutboundPacket {
    Control(Arc<[u8]>),
    PingProbe,
    Close(u16, String),
}

#[cfg_attr(not(any(feature = "client", feature = "host")), allow(dead_code))]
enum MediumOutboundPacket {
    /// Large non-urgent control responses (> 16 KiB) yielded to high-priority control & keepalive.
    ControlJson(Arc<[u8]>),
    Control {
        stream: u32,
        bytes: Vec<u8>,
    },
    WindowUpdate {
        stream: u32,
        credit_bytes: u32,
    },
    Close {
        stream: u32,
        code: u16,
        reason: String,
    },
}

#[cfg_attr(not(any(feature = "client", feature = "host")), allow(dead_code))]
enum BulkOutboundPacket {
    StreamData {
        stream: u32,
        bytes: Vec<u8>,
    },
    /// Normal stream EOF (`STREAM_CLOSE_OK`) shares the bulk queue with `StreamData` so it stays
    /// strictly ordered behind trailing data chunks.
    StreamClose {
        stream: u32,
        code: u16,
        reason: String,
    },
}

/// Handle to a running encrypted transport channel with 3-tier priority scheduling:
///
/// 1. High priority: stream-0 control RPC/events, legacy stream-0 binary transfers (FIFO with
///    control), and close frames.
/// 2. Medium priority: multiplexed stream control, credit window updates, and stream close.
/// 3. Bulk priority: multiplexed `stream > 0` data chunks (never starves control or keepalive).
#[derive(Clone)]
pub struct EncryptedChannel {
    high_tx: mpsc::Sender<HighOutboundPacket>,
    medium_tx: mpsc::Sender<MediumOutboundPacket>,
    bulk_tx: mpsc::Sender<BulkOutboundPacket>,
}

pub struct EncryptedChannelRx {
    in_rx: mpsc::Receiver<ChannelInbound>,
}

impl EncryptedChannel {
    pub fn send_control(&self, message: &RemoteControlMessage) -> Result<(), RemoteTransportError> {
        let json =
            serde_json::to_vec(message).map_err(|err| RemoteTransportError::Core(err.into()))?;
        self.send_control_preencoded(Arc::from(json))
    }

    pub fn send_control_preencoded(&self, json: Arc<[u8]>) -> Result<(), RemoteTransportError> {
        self.high_tx
            .try_send(HighOutboundPacket::Control(json))
            .map_err(|_| {
                RemoteTransportError::ChannelClosed("outbound queue full or closed".into())
            })
    }

    pub async fn send_control_async(
        &self,
        message: &RemoteControlMessage,
    ) -> Result<(), RemoteTransportError> {
        let json =
            serde_json::to_vec(message).map_err(|err| RemoteTransportError::Core(err.into()))?;
        self.high_tx
            .send(HighOutboundPacket::Control(Arc::from(json)))
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()))
    }

    /// Sends an RPC response, routing large payloads (> 16 KiB) through the medium-priority queue
    /// so small interactive commands and keepalive pings preempt heavy snapshots/diffs.
    pub async fn send_response_async(
        &self,
        message: &RemoteControlMessage,
    ) -> Result<(), RemoteTransportError> {
        let json =
            serde_json::to_vec(message).map_err(|err| RemoteTransportError::Core(err.into()))?;
        let shared: Arc<[u8]> = Arc::from(json);

        if shared.len() > LARGE_CONTROL_RESPONSE_BYTES {
            self.medium_tx
                .send(MediumOutboundPacket::ControlJson(shared))
                .await
                .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()))
        } else {
            self.high_tx
                .send(HighOutboundPacket::Control(shared))
                .await
                .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()))
        }
    }

    pub async fn send_stream_data(
        &self,
        stream: u32,
        bytes: Vec<u8>,
    ) -> Result<(), RemoteTransportError> {
        self.bulk_tx
            .send(BulkOutboundPacket::StreamData { stream, bytes })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()))
    }

    pub async fn send_stream_control(
        &self,
        stream: u32,
        bytes: Vec<u8>,
    ) -> Result<(), RemoteTransportError> {
        self.medium_tx
            .send(MediumOutboundPacket::Control { stream, bytes })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()))
    }

    pub async fn send_stream_window_update(
        &self,
        stream: u32,
        credit_bytes: u32,
    ) -> Result<(), RemoteTransportError> {
        self.medium_tx
            .send(MediumOutboundPacket::WindowUpdate {
                stream,
                credit_bytes,
            })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()))
    }

    pub async fn send_stream_close(
        &self,
        stream: u32,
        code: u16,
        reason: impl Into<String>,
    ) -> Result<(), RemoteTransportError> {
        let reason = reason.into();

        if code == STREAM_CLOSE_OK {
            return self
                .bulk_tx
                .send(BulkOutboundPacket::StreamClose {
                    stream,
                    code,
                    reason,
                })
                .await
                .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()));
        }

        self.medium_tx
            .send(MediumOutboundPacket::Close {
                stream,
                code,
                reason,
            })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()))
    }

    /// Triggers an immediate encrypted keepalive ping when an RPC suspects a stalled socket.
    pub fn trigger_liveness_probe(&self) {
        let _ = self.high_tx.try_send(HighOutboundPacket::PingProbe);
    }

    pub fn close(&self, code: u16, reason: impl Into<String>) {
        let _ = self
            .high_tx
            .try_send(HighOutboundPacket::Close(code, reason.into()));
    }
}

impl EncryptedChannelRx {
    pub async fn recv(&mut self) -> Option<ChannelInbound> {
        self.in_rx.recv().await
    }
}

#[cfg(any(feature = "client", feature = "host"))]
enum RawChannelEvent {
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Close(ChannelCloseReason),
    Text,
    Ignore,
    Error(String),
    Eof,
}

#[cfg(any(feature = "client", feature = "host"))]
fn map_ws_next(next: Option<Result<Message, WsError>>) -> RawChannelEvent {
    match next {
        Some(Ok(Message::Binary(bytes))) => RawChannelEvent::Binary(bytes.to_vec()),
        Some(Ok(Message::Ping(data))) => RawChannelEvent::Ping(data.to_vec()),
        Some(Ok(Message::Pong(_))) => RawChannelEvent::Pong,
        Some(Ok(Message::Close(frame))) => {
            RawChannelEvent::Close(classify_close_frame(frame.as_ref()))
        }
        Some(Ok(Message::Text(_))) => RawChannelEvent::Text,
        Some(Ok(Message::Frame(_))) => RawChannelEvent::Ignore,
        Some(Err(err)) => RawChannelEvent::Error(err.to_string()),
        None => RawChannelEvent::Eof,
    }
}

pub type RemoteWsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Client-side bidirectional WebTransport stream over QUIC (used for VPS Relay WebTransport).
#[cfg(any(feature = "client", feature = "host"))]
pub struct WebTransportBiStream {
    pub connection: WtConnection,
    pub send: WtSendStream,
    pub recv: WtRecvStream,
}

/// Dedicated low-priority QUIC bulk stream paired with a [`QuicMuxBiStream`] control stream.
#[cfg(feature = "client")]
pub struct QuicMuxBulkStream {
    pub send: QuicSendStream,
    pub recv: QuicRecvStream,
    pub reader: LengthPrefixedFrameReader,
}

#[cfg(feature = "client")]
impl QuicMuxBulkStream {
    pub fn new(send: QuicSendStream, recv: QuicRecvStream) -> Self {
        Self {
            send,
            recv,
            reader: LengthPrefixedFrameReader::default(),
        }
    }
}

/// Client-side bidirectional stream pair over a shared native `nmd-relay-v4` QUIC mux connection.
#[cfg(feature = "client")]
pub struct QuicMuxBiStream {
    pub ctrl_send: QuicSendStream,
    pub ctrl_recv: QuicRecvStream,
    pub bulk: Option<QuicMuxBulkStream>,
}

#[cfg(feature = "client")]
impl QuicMuxBiStream {
    pub fn new(
        ctrl_send: QuicSendStream,
        ctrl_recv: QuicRecvStream,
        bulk: Option<QuicMuxBulkStream>,
    ) -> Self {
        Self {
            ctrl_send,
            ctrl_recv,
            bulk,
        }
    }
}

/// Outbound frame delivered from a [`WsMuxChannel`] into its shared `/v4/client/mux` WebSocket.
#[cfg(feature = "client")]
pub(crate) enum WsMuxOutMsg {
    Data {
        channel_id: u32,
        payload: Vec<u8>,
    },
    Close {
        channel_id: u32,
        code: u16,
        reason: String,
    },
}

/// Inbound frame delivered from a shared `/v4/client/mux` WebSocket into one [`WsMuxChannel`].
#[cfg(feature = "client")]
pub(crate) enum WsMuxInMsg {
    Binary(Vec<u8>),
    Closed { code: u16, reason: String },
}

/// Virtual bidirectional host channel multiplexed over a shared VPS Relay `/v4/client/mux` WS.
#[cfg(feature = "client")]
pub struct WsMuxChannel {
    channel_id: u32,
    out_tx: mpsc::Sender<WsMuxOutMsg>,
    in_rx: mpsc::Receiver<WsMuxInMsg>,
    closed: bool,
}

#[cfg(feature = "client")]
impl WsMuxChannel {
    pub(crate) fn new(
        channel_id: u32,
        out_tx: mpsc::Sender<WsMuxOutMsg>,
        in_rx: mpsc::Receiver<WsMuxInMsg>,
    ) -> Self {
        Self {
            channel_id,
            out_tx,
            in_rx,
            closed: false,
        }
    }
}

/// Unified binary message socket supporting LAN/Relay WebSockets, WebTransport, WS mux, and QUIC mux.
#[cfg(any(feature = "client", feature = "host"))]
pub enum RawTransportSocket {
    Ws(Box<RemoteWsStream>),
    Wt(WebTransportBiStream),
    #[cfg(feature = "client")]
    QuicMux(Box<QuicMuxBiStream>),
    #[cfg(feature = "client")]
    WsMux(WsMuxChannel),
    #[cfg(feature = "host")]
    LanWt(IncomingWebTransportStream),
}

#[cfg(feature = "host")]
pub type HostSocket = RawTransportSocket;

/// Decoded v4 initial handshake packet (`[7-byte Preface][Noise msg1]`).
#[cfg(feature = "host")]
pub struct NegotiatedHostInit {
    pub ty: PrefaceType,
    pub prologue: Vec<u8>,
    pub noise_msg1: Vec<u8>,
}

#[cfg(any(feature = "client", feature = "host"))]
impl RawTransportSocket {
    pub async fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), RemoteTransportError> {
        match self {
            Self::Ws(ws) => ws
                .send(Message::Binary(bytes.into()))
                .await
                .map_err(|err| RemoteTransportError::WebSocket(err.to_string())),
            Self::Wt(wt) => send_wt_stream_binary(&mut wt.send, bytes).await,
            #[cfg(feature = "client")]
            Self::QuicMux(mux) => {
                let is_bulk = bytes.first() == Some(&TRANSPORT_LANE_BULK);

                if is_bulk && let Some(bulk) = mux.bulk.as_mut() {
                    send_quic_mux_binary(&mut bulk.send, bytes).await
                } else {
                    send_quic_mux_binary(&mut mux.ctrl_send, bytes).await
                }
            }
            #[cfg(feature = "client")]
            Self::WsMux(mux) => mux
                .out_tx
                .send(WsMuxOutMsg::Data {
                    channel_id: mux.channel_id,
                    payload: bytes,
                })
                .await
                .map_err(|_| RemoteTransportError::ChannelClosed("relay WS mux closed".into())),
            #[cfg(feature = "host")]
            Self::LanWt(wt) => send_wt_stream_binary(&mut wt.send, bytes).await,
        }
    }

    pub async fn send_close(
        &mut self,
        code: u16,
        reason: &str,
    ) -> Result<(), RemoteTransportError> {
        match self {
            Self::Ws(ws) => send_ws_close(ws, code, reason).await,
            Self::Wt(wt) => send_wt_stream_close(&wt.connection, &mut wt.send, code, reason).await,
            #[cfg(feature = "client")]
            Self::QuicMux(mux) => {
                if let Some(bulk) = mux.bulk.as_mut() {
                    let _ = send_quic_mux_close(&mut bulk.send, &mut bulk.recv, code);
                }
                send_quic_mux_close(&mut mux.ctrl_send, &mut mux.ctrl_recv, code)
            }
            #[cfg(feature = "client")]
            Self::WsMux(mux) => {
                if !mux.closed {
                    mux.closed = true;

                    let _ = mux
                        .out_tx
                        .send(WsMuxOutMsg::Close {
                            channel_id: mux.channel_id,
                            code,
                            reason: reason.to_string(),
                        })
                        .await;
                }

                Ok(())
            }
            #[cfg(feature = "host")]
            Self::LanWt(wt) => {
                send_wt_stream_close(&wt.connection, &mut wt.send, code, reason).await
            }
        }
    }

    async fn send_pong(&mut self, data: Vec<u8>) {
        match self {
            Self::Ws(ws) => {
                let _ = ws.send(Message::Pong(data.into())).await;
            }
            Self::Wt(_) => {}
            #[cfg(feature = "client")]
            Self::QuicMux(_) | Self::WsMux(_) => {}
            #[cfg(feature = "host")]
            Self::LanWt(_) => {}
        }
    }

    async fn recv_event(&mut self, reader: &mut LengthPrefixedFrameReader) -> RawChannelEvent {
        match self {
            Self::Ws(ws) => map_ws_next(ws.next().await),
            Self::Wt(wt) => recv_wt_stream_event(&mut wt.recv, reader).await,
            #[cfg(feature = "client")]
            Self::QuicMux(mux) => recv_quic_mux_dual_event(mux, reader).await,
            #[cfg(feature = "client")]
            Self::WsMux(mux) => recv_ws_mux_event(mux).await,
            #[cfg(feature = "host")]
            Self::LanWt(wt) => recv_wt_stream_event(&mut wt.recv, reader).await,
        }
    }

    pub async fn read_binary_msg(
        &mut self,
        after_preface: bool,
    ) -> Result<Vec<u8>, RemoteTransportError> {
        let mut reader = LengthPrefixedFrameReader::default();

        loop {
            match self.recv_event(&mut reader).await {
                RawChannelEvent::Binary(bytes) => return Ok(bytes),
                RawChannelEvent::Ping(data) => self.send_pong(data).await,
                RawChannelEvent::Pong | RawChannelEvent::Ignore => {}
                RawChannelEvent::Close(reason) => {
                    return Err(match reason {
                        ChannelCloseReason::DeviceRevoked => RemoteTransportError::DeviceRevoked,
                        ChannelCloseReason::HostOffline => RemoteTransportError::HostOffline,
                        ChannelCloseReason::RelayQuotaExceeded => {
                            RemoteTransportError::RelayQuotaExceeded
                        }
                        _ if after_preface => RemoteTransportError::ClosedAfterPreface,
                        ChannelCloseReason::Transport(msg) => {
                            RemoteTransportError::ChannelClosed(msg)
                        }
                        other => RemoteTransportError::ChannelClosed(format!("{other:?}")),
                    });
                }
                RawChannelEvent::Text => {
                    return Err(RemoteTransportError::WebSocket(
                        "unexpected text message during handshake".into(),
                    ));
                }
                RawChannelEvent::Error(msg) => return Err(RemoteTransportError::WebSocket(msg)),
                RawChannelEvent::Eof => {
                    return Err(if after_preface {
                        RemoteTransportError::ClosedAfterPreface
                    } else {
                        RemoteTransportError::ChannelClosed(
                            "connection closed during handshake".into(),
                        )
                    });
                }
            }
        }
    }

    #[cfg(feature = "host")]
    pub async fn read_v4_init_packet(
        &mut self,
    ) -> Result<NegotiatedHostInit, RemoteTransportError> {
        self.read_v4_init_packet_with_prefetched(None).await
    }

    #[cfg(feature = "host")]
    pub async fn read_v4_init_packet_with_prefetched(
        &mut self,
        prefetched: Option<Vec<u8>>,
    ) -> Result<NegotiatedHostInit, RemoteTransportError> {
        timeout(HANDSHAKE_TIMEOUT, async {
            let raw = match prefetched {
                Some(bytes) => bytes,
                None => self.read_binary_msg(false).await?,
            };

            let (preface, msg1) = match decode_init_packet(&raw) {
                Ok(pair) => pair,
                Err(err) => {
                    if matches!(
                        err,
                        nmd_remote_core::RemoteCoreError::VersionMismatch { .. }
                    ) {
                        let rejected = Preface::rejected().encode();
                        let _ = self.send_binary(rejected.to_vec()).await;
                        let _ = self
                            .send_close(WS_CLOSE_VERSION_MISMATCH, "version mismatch")
                            .await;
                    }

                    return Err(RemoteTransportError::Core(err));
                }
            };

            let header_bytes = preface.encode();
            let prologue = build_noise_prologue(preface.ty, &header_bytes)?;

            Ok(NegotiatedHostInit {
                ty: preface.ty,
                prologue,
                noise_msg1: msg1.to_vec(),
            })
        })
        .await
        .map_err(|_| RemoteTransportError::HandshakeTimeout)?
    }
}

#[cfg(any(feature = "client", feature = "host"))]
async fn send_encrypted_packets(
    sock: &mut RawTransportSocket,
    packets: Vec<Vec<u8>>,
) -> Result<(), RemoteTransportError> {
    for ciphertext in packets {
        sock.send_binary(ciphertext).await?;
    }
    Ok(())
}

#[cfg(any(feature = "client", feature = "host"))]
pub(crate) fn spawn_encrypted_socket(
    mut sock: RawTransportSocket,
    transport: NoiseTransport,
) -> (EncryptedChannel, EncryptedChannelRx) {
    let (high_tx, mut high_rx) = mpsc::channel::<HighOutboundPacket>(OUTBOUND_HIGH_QUEUE_CAP);
    let (medium_tx, mut medium_rx) =
        mpsc::channel::<MediumOutboundPacket>(OUTBOUND_MEDIUM_QUEUE_CAP);
    let (bulk_tx, mut bulk_rx) = mpsc::channel::<BulkOutboundPacket>(OUTBOUND_BULK_QUEUE_CAP);
    let (in_tx, in_rx) = mpsc::channel::<ChannelInbound>(INBOUND_QUEUE_CAP);

    tokio::spawn(async move {
        let mut codec = EncryptedFrameCodec::new(transport);
        let mut frame_reader = LengthPrefixedFrameReader::default();
        let mut last_activity = Instant::now();
        let mut ping_sent_at: Option<Instant> = None;

        let close_reason = loop {
            let now = Instant::now();

            let next_timer = match ping_sent_at {
                Some(sent_at) => sent_at + KEEPALIVE_PONG_TIMEOUT,
                None => last_activity + KEEPALIVE_IDLE,
            };

            let wait = next_timer.saturating_duration_since(now);

            // Biased priority scheduling: keepalive & inbound frames are serviced first,
            // followed strictly by High (Control/Close) > Medium (StreamControl/Window/Close)
            // > Bulk (StreamData/Binary) so bulk transfers never starve control or keepalive.
            tokio::select! {
                biased;

                _ = sleep(wait) => {
                    if ping_sent_at.is_some() {
                        let _ = sock.send_close(WS_CLOSE_KEEPALIVE_TIMEOUT, "keepalive timeout").await;
                        break ChannelCloseReason::KeepaliveTimeout;
                    }

                    let packets = match codec.encrypt_framed(FrameType::Ping, &[]) {
                        Ok(packets) => packets,
                        Err(err) => break ChannelCloseReason::ProtocolError(err.to_string()),
                    };

                    if let Err(err) = send_encrypted_packets(&mut sock, packets).await {
                        break ChannelCloseReason::Transport(err.to_string());
                    }

                    ping_sent_at = Some(Instant::now());
                }

                outbound = high_rx.recv() => {
                    match outbound {
                        Some(HighOutboundPacket::Control(json)) => {
                            let packets = match codec.encrypt_framed(FrameType::ControlJson, &json) {
                                Ok(packets) => packets,
                                Err(err) => break ChannelCloseReason::ProtocolError(err.to_string()),
                            };

                            if let Err(err) = send_encrypted_packets(&mut sock, packets).await {
                                break ChannelCloseReason::Transport(err.to_string());
                            }
                        }
                        Some(HighOutboundPacket::PingProbe) => {
                            if ping_sent_at.is_none() {
                                let packets = match codec.encrypt_framed(FrameType::Ping, &[]) {
                                    Ok(packets) => packets,
                                    Err(err) => {
                                        break ChannelCloseReason::ProtocolError(err.to_string());
                                    }
                                };

                                if let Err(err) = send_encrypted_packets(&mut sock, packets).await {
                                    break ChannelCloseReason::Transport(err.to_string());
                                }

                                ping_sent_at = Some(Instant::now());
                            }
                        }
                        Some(HighOutboundPacket::Close(code, reason)) => {
                            let _ = sock.send_close(code, &reason).await;
                            break ChannelCloseReason::Normal;
                        }
                        None => {
                            let _ = sock.send_close(1000, "closed").await;
                            break ChannelCloseReason::Normal;
                        }
                    }
                }

                inbound = sock.recv_event(&mut frame_reader) => {
                    match inbound {
                        RawChannelEvent::Binary(ciphertext) => {
                            let recv_now = Instant::now();
                            last_activity = recv_now;

                            let packet = match codec.decrypt_packet(&ciphertext, recv_now) {
                                Ok(packet) => packet,
                                Err(err) => {
                                    let _ = sock.send_close(1002, "bad frame").await;
                                    break ChannelCloseReason::ProtocolError(err.to_string());
                                }
                            };

                            match packet {
                                DecodedTransportPacket::Incomplete => {}
                                DecodedTransportPacket::Ping(payload) => {
                                    let packets = match codec.encrypt_framed(FrameType::Pong, &payload) {
                                        Ok(packets) => packets,
                                        Err(err) => break ChannelCloseReason::ProtocolError(err.to_string()),
                                    };

                                    if let Err(err) = send_encrypted_packets(&mut sock, packets).await {
                                        break ChannelCloseReason::Transport(err.to_string());
                                    }
                                }
                                DecodedTransportPacket::Pong => {
                                    ping_sent_at = None;
                                }
                                DecodedTransportPacket::ControlJson(payload) => {
                                    match RemoteControlMessage::from_json_slice(&payload) {
                                        Ok(message) => {
                                            if in_tx.send(ChannelInbound::Control(Box::new(message))).await.is_err() {
                                                break ChannelCloseReason::Normal;
                                            }
                                        }
                                        Err(err) => {
                                            let _ = sock.send_close(1002, "invalid control json").await;
                                            break ChannelCloseReason::ProtocolError(err.to_string());
                                        }
                                    }
                                }
                                DecodedTransportPacket::StreamData { stream, bytes } => {
                                    if in_tx.send(ChannelInbound::StreamData { stream, bytes }).await.is_err() {
                                        break ChannelCloseReason::Normal;
                                    }
                                }
                                DecodedTransportPacket::StreamWindowUpdate { stream, credit_bytes } => {
                                    if in_tx
                                        .send(ChannelInbound::StreamWindowUpdate { stream, credit_bytes })
                                        .await
                                        .is_err()
                                    {
                                        break ChannelCloseReason::Normal;
                                    }
                                }
                                DecodedTransportPacket::StreamClose { stream, code, reason } => {
                                    if in_tx
                                        .send(ChannelInbound::StreamClose { stream, code, reason })
                                        .await
                                        .is_err()
                                    {
                                        break ChannelCloseReason::Normal;
                                    }
                                }
                                DecodedTransportPacket::StreamControl { stream, bytes } => {
                                    if in_tx
                                        .send(ChannelInbound::StreamControl { stream, bytes })
                                        .await
                                        .is_err()
                                    {
                                        break ChannelCloseReason::Normal;
                                    }
                                }
                            }
                        }
                        RawChannelEvent::Ping(data) => {
                            last_activity = Instant::now();
                            sock.send_pong(data).await;
                        }
                        RawChannelEvent::Pong => {
                            last_activity = Instant::now();
                            ping_sent_at = None;
                        }
                        RawChannelEvent::Close(reason) => break reason,
                        RawChannelEvent::Text => {
                            let _ = sock.send_close(1002, "unexpected text frame").await;
                            break ChannelCloseReason::ProtocolError("unexpected text frame".into());
                        }
                        RawChannelEvent::Ignore => {}
                        RawChannelEvent::Error(err) => break ChannelCloseReason::Transport(err),
                        RawChannelEvent::Eof => {
                            break ChannelCloseReason::Transport("peer disconnected".into());
                        }
                    }
                }

                outbound = medium_rx.recv() => {
                    let Some(packet) = outbound else {
                        let _ = sock.send_close(1000, "closed").await;
                        break ChannelCloseReason::Normal;
                    };

                    let encoded = match packet {
                        MediumOutboundPacket::ControlJson(json) => {
                            codec.encrypt_framed(FrameType::ControlJson, &json)
                        }
                        MediumOutboundPacket::Control { stream, bytes } => {
                            codec.encrypt_stream_framed(stream, FrameType::StreamControl, &bytes)
                        }
                        MediumOutboundPacket::WindowUpdate { stream, credit_bytes } => {
                            let payload = encode_stream_window_update(credit_bytes);
                            codec.encrypt_stream_framed(stream, FrameType::StreamWindowUpdate, &payload)
                        }
                        MediumOutboundPacket::Close { stream, code, reason } => {
                            StreamClosePayload { code, reason }
                                .encode()
                                .and_then(|payload| {
                                    codec.encrypt_stream_framed(stream, FrameType::StreamClose, &payload)
                                })
                        }
                    };

                    let packets = match encoded {
                        Ok(packets) => packets,
                        Err(err) => break ChannelCloseReason::ProtocolError(err.to_string()),
                    };

                    if let Err(err) = send_encrypted_packets(&mut sock, packets).await {
                        break ChannelCloseReason::Transport(err.to_string());
                    }
                }

                outbound = bulk_rx.recv() => {
                    let Some(packet) = outbound else {
                        let _ = sock.send_close(1000, "closed").await;
                        break ChannelCloseReason::Normal;
                    };

                    let encoded = match packet {
                        BulkOutboundPacket::StreamData { stream, bytes } => {
                            codec.encrypt_stream_framed(stream, FrameType::StreamData, &bytes)
                        }
                        BulkOutboundPacket::StreamClose {
                            stream,
                            code,
                            reason,
                        } => StreamClosePayload { code, reason }
                            .encode()
                            .and_then(|payload| {
                                codec.encrypt_stream_framed(stream, FrameType::StreamClose, &payload)
                            }),
                    };

                    let packets = match encoded {
                        Ok(packets) => packets,
                        Err(err) => break ChannelCloseReason::ProtocolError(err.to_string()),
                    };

                    if let Err(err) = send_encrypted_packets(&mut sock, packets).await {
                        break ChannelCloseReason::Transport(err.to_string());
                    }
                }
            }
        };

        if !matches!(close_reason, ChannelCloseReason::Normal) {
            warn!(reason = ?close_reason, "encrypted remote channel closed");
        }

        let _ = in_tx.send(ChannelInbound::Closed(close_reason)).await;
    });

    (
        EncryptedChannel {
            high_tx,
            medium_tx,
            bulk_tx,
        },
        EncryptedChannelRx { in_rx },
    )
}

/// Spawns encrypted reader/writer tasks over an already handshaken WebSocket stream.
#[cfg(feature = "client")]
pub fn spawn_encrypted_channel(
    ws: RemoteWsStream,
    transport: NoiseTransport,
) -> (EncryptedChannel, EncryptedChannelRx) {
    spawn_encrypted_socket(RawTransportSocket::Ws(Box::new(ws)), transport)
}

/// Spawns encrypted reader/writer tasks over an already handshaken transport socket (WS or WT).
#[cfg(feature = "client")]
pub(crate) fn spawn_encrypted_client_socket(
    sock: RawTransportSocket,
    transport: NoiseTransport,
) -> (EncryptedChannel, EncryptedChannelRx) {
    spawn_encrypted_socket(sock, transport)
}

pub async fn send_ws_close(
    ws: &mut RemoteWsStream,
    code: u16,
    reason: &str,
) -> Result<(), RemoteTransportError> {
    ws.send(Message::Close(Some(CloseFrame {
        code: CloseCode::from(code),
        reason: reason.into(),
    })))
    .await
    .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))
}

pub fn classify_close_frame(frame: Option<&CloseFrame>) -> ChannelCloseReason {
    let Some(frame) = frame else {
        return ChannelCloseReason::Normal;
    };

    let code: u16 = frame.code.into();

    match classify_ws_close_code(code) {
        WsCloseKind::Normal => ChannelCloseReason::Normal,
        WsCloseKind::DeviceRevoked => ChannelCloseReason::DeviceRevoked,
        WsCloseKind::HostOffline => ChannelCloseReason::HostOffline,
        WsCloseKind::RelayQuotaExceeded => ChannelCloseReason::RelayQuotaExceeded,
        WsCloseKind::KeepaliveTimeout => ChannelCloseReason::KeepaliveTimeout,
        WsCloseKind::VersionMismatch | WsCloseKind::PairingFailed | WsCloseKind::Transport => {
            ChannelCloseReason::Transport(format!("ws close {code}: {}", frame.reason))
        }
    }
}

/// Runs the client half of the v4 1-RTT Noise IK (or IKpsk1) handshake.
#[cfg(feature = "client")]
pub async fn client_handshake(
    ws: RemoteWsStream,
    local_key: &DeviceKey,
    host_public_key: &[u8; 32],
    psk: Option<&[u8; 32]>,
    client_hello: &RemoteClientHello,
) -> Result<(RemoteWsStream, NoiseTransport, RemoteHostHello), RemoteTransportError> {
    client_handshake_with_timeout(
        ws,
        local_key,
        host_public_key,
        psk,
        client_hello,
        HANDSHAKE_TIMEOUT,
    )
    .await
}

#[cfg(feature = "client")]
fn map_client_handshake_err(err: HandshakeError) -> RemoteTransportError {
    match err {
        HandshakeError::VersionMismatch { host_major } => {
            RemoteTransportError::VersionMismatch { host_major }
        }
        HandshakeError::InvalidHostHello(err) => RemoteTransportError::Core(err.into()),
        HandshakeError::Core(err) => RemoteTransportError::Core(err),
        HandshakeError::InitNotBuilt => {
            RemoteTransportError::WebSocket("handshake init packet not built".into())
        }
    }
}

/// Runs the client handshake with an explicit timeout over a WebSocket stream.
#[cfg(feature = "client")]
pub async fn client_handshake_with_timeout(
    ws: RemoteWsStream,
    local_key: &DeviceKey,
    host_public_key: &[u8; 32],
    psk: Option<&[u8; 32]>,
    client_hello: &RemoteClientHello,
    timeout_dur: Duration,
) -> Result<(RemoteWsStream, NoiseTransport, RemoteHostHello), RemoteTransportError> {
    let (sock, transport, host_hello) = client_socket_handshake_with_timeout(
        RawTransportSocket::Ws(Box::new(ws)),
        local_key,
        host_public_key,
        psk,
        client_hello,
        timeout_dur,
    )
    .await?;

    let ws = match sock {
        RawTransportSocket::Ws(ws) => *ws,
        _ => unreachable!("WebSocket handshake always returns a WebSocket stream"),
    };

    Ok((ws, transport, host_hello))
}

/// Runs the client half of the v4 1-RTT Noise handshake over any [`RawTransportSocket`] (WS or WT).
#[cfg(feature = "client")]
pub(crate) async fn client_socket_handshake_with_timeout(
    mut sock: RawTransportSocket,
    local_key: &DeviceKey,
    host_public_key: &[u8; 32],
    psk: Option<&[u8; 32]>,
    client_hello: &RemoteClientHello,
    timeout_dur: Duration,
) -> Result<(RawTransportSocket, NoiseTransport, RemoteHostHello), RemoteTransportError> {
    timeout(timeout_dur, async move {
        let mut machine =
            ClientHandshakeMachine::new(local_key.clone(), *host_public_key, psk.copied());

        let init_packet = machine
            .build_init_packet(client_hello)
            .map_err(map_client_handshake_err)?;

        sock.send_binary(init_packet).await?;
        let msg2 = sock.read_binary_msg(true).await?;
        let (host_hello, transport) = machine.finish(&msg2).map_err(map_client_handshake_err)?;

        Ok((sock, transport, host_hello))
    })
    .await
    .map_err(|_| RemoteTransportError::HandshakeTimeout)?
}

/// Completes a v4 client handshake whose `init_packet` was already piggybacked onto the Relay
/// WebSocket Upgrade request (`hs=true`), or sends `init_packet` as fallback if not forwarded.
#[cfg(feature = "client")]
pub(crate) async fn client_finish_or_send_handshake(
    mut sock: RawTransportSocket,
    mut machine: ClientHandshakeMachine,
    init_packet: Vec<u8>,
    already_forwarded: bool,
    timeout_dur: Duration,
) -> Result<(RawTransportSocket, NoiseTransport, RemoteHostHello), RemoteTransportError> {
    timeout(timeout_dur, async move {
        if !already_forwarded {
            sock.send_binary(init_packet).await?;
        }

        let msg2 = sock.read_binary_msg(true).await?;
        let (host_hello, transport) = machine.finish(&msg2).map_err(map_client_handshake_err)?;

        Ok((sock, transport, host_hello))
    })
    .await
    .map_err(|_| RemoteTransportError::HandshakeTimeout)?
}

#[cfg(any(feature = "client", feature = "host"))]
async fn send_wt_stream_binary(
    send: &mut WtSendStream,
    bytes: Vec<u8>,
) -> Result<(), RemoteTransportError> {
    if bytes.len() > MAX_WT_MESSAGE_BYTES {
        return Err(RemoteTransportError::WebSocket(
            "WebTransport outbound frame exceeds limit".into(),
        ));
    }

    let len_le = (bytes.len() as u32).to_le_bytes();
    send.write_all(&len_le)
        .await
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    send.write_all(&bytes)
        .await
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))
}

#[cfg(any(feature = "client", feature = "host"))]
async fn send_wt_stream_close(
    connection: &WtConnection,
    send: &mut WtSendStream,
    code: u16,
    reason: &str,
) -> Result<(), RemoteTransportError> {
    // Flush the QUIC send stream FIN before closing the connection so in-flight
    // final messages (such as pairing msg2) are delivered before CONNECTION_CLOSE.
    let _ = send.finish().await;

    if code == 1000 {
        let _ = timeout(Duration::from_millis(250), connection.closed()).await;
    }

    connection.close(VarInt::from_u32(u32::from(code)), reason.as_bytes());

    Ok(())
}

#[cfg(any(feature = "client", feature = "host"))]
async fn recv_wt_stream_event(
    recv: &mut WtRecvStream,
    reader: &mut LengthPrefixedFrameReader,
) -> RawChannelEvent {
    loop {
        match recv.read(reader.next_read_slice()).await {
            Ok(Some(0)) => continue,
            Ok(Some(n)) => match reader.advance(n, MAX_WT_MESSAGE_BYTES) {
                Ok(Some(frame)) => return RawChannelEvent::Binary(frame),
                Ok(None) => continue,
                Err(len) => {
                    return RawChannelEvent::Error(format!(
                        "WebTransport inbound frame too large ({len} bytes)"
                    ));
                }
            },
            Ok(None) => return RawChannelEvent::Eof,
            Err(err) => return RawChannelEvent::Error(err.to_string()),
        }
    }
}

#[cfg(feature = "client")]
async fn send_quic_mux_binary(
    send: &mut QuicSendStream,
    bytes: Vec<u8>,
) -> Result<(), RemoteTransportError> {
    if bytes.len() > MAX_WT_MESSAGE_BYTES {
        return Err(RemoteTransportError::WebSocket(format!(
            "QUIC mux frame exceeds limit ({} bytes)",
            bytes.len()
        )));
    }

    let len_le = (bytes.len() as u32).to_le_bytes();

    send.write_all(&len_le)
        .await
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

    send.write_all(&bytes)
        .await
        .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))
}

#[cfg(feature = "client")]
fn send_quic_mux_close(
    send: &mut QuicSendStream,
    recv: &mut QuicRecvStream,
    code: u16,
) -> Result<(), RemoteTransportError> {
    // Close only this host stream so sibling hosts sharing the same QUIC connection remain live.
    if code == 1000 {
        let _ = send.finish();
    } else {
        let var_code = QuicVarInt::from_u32(u32::from(code));
        let _ = send.reset(var_code);
        let _ = recv.stop(var_code);
    }

    Ok(())
}

#[cfg(feature = "client")]
async fn recv_quic_mux_dual_event(
    mux: &mut QuicMuxBiStream,
    ctrl_reader: &mut LengthPrefixedFrameReader,
) -> RawChannelEvent {
    if mux.bulk.is_none() {
        return recv_quic_mux_event(&mut mux.ctrl_recv, ctrl_reader).await;
    }

    loop {
        let bulk_present = mux.bulk.is_some();

        tokio::select! {
            biased;

            ctrl = recv_quic_mux_event(&mut mux.ctrl_recv, ctrl_reader) => {
                return ctrl;
            }

            bulk = async {
                let lane = mux.bulk.as_mut().expect("guarded by bulk_present");
                recv_quic_mux_event(&mut lane.recv, &mut lane.reader).await
            }, if bulk_present => {
                match bulk {
                    RawChannelEvent::Binary(bytes) => return RawChannelEvent::Binary(bytes),
                    RawChannelEvent::Eof | RawChannelEvent::Close(_) | RawChannelEvent::Error(_) => {
                        mux.bulk = None;
                    }
                    other => return other,
                }
            }
        }
    }
}

#[cfg(feature = "client")]
fn classify_mux_close_code(code: u16, detail: String) -> ChannelCloseReason {
    match classify_ws_close_code(code) {
        WsCloseKind::Normal => ChannelCloseReason::Normal,
        WsCloseKind::DeviceRevoked => ChannelCloseReason::DeviceRevoked,
        WsCloseKind::HostOffline => ChannelCloseReason::HostOffline,
        WsCloseKind::RelayQuotaExceeded => ChannelCloseReason::RelayQuotaExceeded,
        WsCloseKind::KeepaliveTimeout => ChannelCloseReason::KeepaliveTimeout,
        WsCloseKind::VersionMismatch | WsCloseKind::PairingFailed => {
            ChannelCloseReason::ProtocolError(detail)
        }
        WsCloseKind::Transport => ChannelCloseReason::Transport(detail),
    }
}

#[cfg(feature = "client")]
async fn recv_ws_mux_event(mux: &mut WsMuxChannel) -> RawChannelEvent {
    match mux.in_rx.recv().await {
        Some(WsMuxInMsg::Binary(bytes)) => RawChannelEvent::Binary(bytes),
        Some(WsMuxInMsg::Closed { code, reason }) => RawChannelEvent::Close(
            classify_mux_close_code(code, format!("ws mux close {code}: {reason}")),
        ),
        None => RawChannelEvent::Eof,
    }
}

#[cfg(feature = "client")]
async fn recv_quic_mux_event(
    recv: &mut QuicRecvStream,
    reader: &mut LengthPrefixedFrameReader,
) -> RawChannelEvent {
    loop {
        match recv.read(reader.next_read_slice()).await {
            Ok(Some(0)) => continue,
            Ok(Some(n)) => match reader.advance(n, MAX_WT_MESSAGE_BYTES) {
                Ok(Some(frame)) => return RawChannelEvent::Binary(frame),
                Ok(None) => continue,
                Err(len) => {
                    return RawChannelEvent::Error(format!(
                        "QUIC mux inbound frame too large ({len} bytes)"
                    ));
                }
            },
            Ok(None) => return RawChannelEvent::Eof,
            Err(err) => return map_quic_read_err(err),
        }
    }
}

#[cfg(feature = "client")]
fn map_quic_read_err(err: QuicReadError) -> RawChannelEvent {
    match err {
        QuicReadError::Reset(code) => {
            let raw_code = u16::try_from(code.into_inner()).unwrap_or(1006);
            RawChannelEvent::Close(classify_mux_close_code(
                raw_code,
                format!("QUIC stream reset ({raw_code})"),
            ))
        }
        other => RawChannelEvent::Error(other.to_string()),
    }
}

#[cfg(all(test, feature = "client", feature = "host"))]
mod tests {
    use nmd_remote_core::protocol::RemoteCommand;
    use nmd_remote_core::{DeviceKey, NoiseHandshake, Preface, PrefaceType, build_noise_prologue};
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, connect_async};

    use super::*;

    #[tokio::test]
    async fn priority_scheduler_delivers_control_and_stream_control_before_queued_bulk_data() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let accept_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            accept_async(MaybeTlsStream::Plain(tcp)).await.unwrap()
        });

        let (client_ws, _) = connect_async(format!("ws://{addr}/")).await.unwrap();
        let server_ws = accept_task.await.unwrap();

        let client_key = DeviceKey::generate().unwrap();
        let host_key = DeviceKey::generate().unwrap();
        let offer = Preface::channel_offer().encode();
        let prologue = build_noise_prologue(PrefaceType::Channel, &offer).unwrap();

        let mut initiator =
            NoiseHandshake::initiator_ik(&client_key, host_key.public_bytes(), &prologue).unwrap();
        let mut responder = NoiseHandshake::responder_ik(&host_key, &prologue).unwrap();
        let m1 = initiator.write_message(b"{}").unwrap();
        let _ = responder.read_message(&m1).unwrap();
        let m2 = responder.write_message(b"{}").unwrap();
        let _ = initiator.read_message(&m2).unwrap();

        let (tx, _client_rx) =
            spawn_encrypted_channel(client_ws, initiator.into_transport().unwrap());
        let (_server_tx, mut server_rx) = spawn_encrypted_socket(
            RawTransportSocket::Ws(Box::new(server_ws)),
            responder.into_transport().unwrap(),
        );

        // Enqueue multiple bulk chunks, then medium stream control, then high-priority control.
        for idx in 0..8u8 {
            tx.send_stream_data(1, vec![idx; 4096]).await.unwrap();
        }

        tx.send_stream_control(1, b"resize".to_vec()).await.unwrap();

        tx.send_control(&RemoteControlMessage::Request {
            id: "prio-1".to_string(),
            command: Box::new(RemoteCommand::Ping),
        })
        .unwrap();

        let mut seen = Vec::new();

        for _ in 0..10 {
            let msg = timeout(Duration::from_secs(5), server_rx.recv())
                .await
                .expect("receive within timeout")
                .expect("channel open");
            seen.push(msg);
        }

        let control_pos = seen
            .iter()
            .position(|m| matches!(m, ChannelInbound::Control(_)))
            .expect("control delivered");
        let stream_ctrl_pos = seen
            .iter()
            .position(|m| matches!(m, ChannelInbound::StreamControl { stream: 1, .. }))
            .expect("stream control delivered");
        let last_bulk_pos = seen
            .iter()
            .rposition(|m| matches!(m, ChannelInbound::StreamData { stream: 1, .. }))
            .expect("bulk delivered");

        assert!(
            control_pos < last_bulk_pos,
            "control frame ({control_pos}) should preempt trailing bulk data ({last_bulk_pos})"
        );
        assert!(
            stream_ctrl_pos < last_bulk_pos,
            "stream control ({stream_ctrl_pos}) should preempt trailing bulk data ({last_bulk_pos})"
        );

        tx.close(1000, "done");
    }
}
