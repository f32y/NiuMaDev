//! Noise-encrypted multiplexed WebSocket channel shared by host and client transports.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use nmd_protocol::remote::{RemoteClientHello, RemoteControlMessage, RemoteHostHello};
use nmd_remote_core::{
    BinaryTransferAssembler, DeviceKey, FrameKind, FrameReassembler, NoiseHandshake,
    NoiseTransport, Preface, PrefaceKind, build_noise_prologue, decode_frame, encode_binary_chunks,
    encode_frames, negotiate_preface,
};
use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(feature = "host")]
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
#[cfg(feature = "host")]
use tokio_tungstenite::MaybeTlsStream;
use tokio_tungstenite::WebSocketStream;
#[cfg(feature = "host")]
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
#[cfg(feature = "host")]
use wtransport::VarInt;
#[cfg(feature = "host")]
use wtransport::error::StreamReadExactError;

use crate::error::RemoteTransportError;
#[cfg(feature = "host")]
use crate::lan_wt::IncomingWebTransportStream;

pub const WS_CLOSE_VERSION_MISMATCH: u16 = 4400;
pub const WS_CLOSE_DEVICE_REVOKED: u16 = 4403;
pub const WS_CLOSE_HOST_OFFLINE: u16 = 4404;
pub const WS_CLOSE_KEEPALIVE_TIMEOUT: u16 = 4408;
pub const WS_CLOSE_RELAY_QUOTA: u16 = 4429;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(25);
const KEEPALIVE_PONG_TIMEOUT: Duration = Duration::from_secs(5);
const OUTBOUND_QUEUE_CAP: usize = 256;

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
    Binary { transfer_id: u64, bytes: Vec<u8> },
    Closed(ChannelCloseReason),
}

enum OutboundPacket {
    Control(Arc<Vec<u8>>),
    Binary { transfer_id: u64, bytes: Vec<u8> },
    Close(u16, String),
}

/// Handle to a running encrypted WebSocket channel with strict FIFO frame ordering.
#[derive(Clone)]
pub struct EncryptedChannel {
    out_tx: mpsc::Sender<OutboundPacket>,
}

pub struct EncryptedChannelRx {
    in_rx: mpsc::Receiver<ChannelInbound>,
}

impl EncryptedChannel {
    pub fn send_control(&self, message: &RemoteControlMessage) -> Result<(), RemoteTransportError> {
        let json =
            serde_json::to_vec(message).map_err(|err| RemoteTransportError::Core(err.into()))?;

        self.send_control_preencoded(Arc::new(json))
    }

    pub fn send_control_preencoded(&self, json: Arc<Vec<u8>>) -> Result<(), RemoteTransportError> {
        self.out_tx
            .try_send(OutboundPacket::Control(json))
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

        self.out_tx
            .send(OutboundPacket::Control(Arc::new(json)))
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()))
    }

    pub async fn send_binary_transfer(
        &self,
        transfer_id: u64,
        bytes: Vec<u8>,
    ) -> Result<(), RemoteTransportError> {
        self.out_tx
            .send(OutboundPacket::Binary { transfer_id, bytes })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("channel closed".into()))
    }

    pub fn close(&self, code: u16, reason: impl Into<String>) {
        let _ = self
            .out_tx
            .try_send(OutboundPacket::Close(code, reason.into()));
    }
}

impl EncryptedChannelRx {
    pub async fn recv(&mut self) -> Option<ChannelInbound> {
        self.in_rx.recv().await
    }
}

/// Spawns encrypted reader/writer tasks over an already handshaken WebSocket stream.
pub fn spawn_encrypted_channel<S>(
    ws: WebSocketStream<S>,
    transport: NoiseTransport,
) -> (EncryptedChannel, EncryptedChannelRx)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<OutboundPacket>(OUTBOUND_QUEUE_CAP);

    let (in_tx, in_rx) = mpsc::channel::<ChannelInbound>(OUTBOUND_QUEUE_CAP);

    tokio::spawn(async move {
        let mut ws = ws;
        let mut transport = transport;
        let mut reassembler = FrameReassembler::new();
        let mut binary_assembler = BinaryTransferAssembler::new();
        let mut last_activity = Instant::now();
        let mut ping_sent_at: Option<Instant> = None;

        let close_reason = loop {
            let now = Instant::now();

            let next_timer = if let Some(sent_at) = ping_sent_at {
                sent_at + KEEPALIVE_PONG_TIMEOUT
            } else {
                last_activity + KEEPALIVE_IDLE
            };

            let wait = next_timer.saturating_duration_since(now);

            tokio::select! {
                _ = sleep(wait) => {
                    if ping_sent_at.is_some() {
                        let _ = send_ws_close(&mut ws, WS_CLOSE_KEEPALIVE_TIMEOUT, "keepalive timeout").await;

                        break ChannelCloseReason::KeepaliveTimeout;
                    }

                    if let Err(err) = encrypt_and_send_frames(&mut ws, &mut transport, 0, FrameKind::Ping, &[]).await {
                        break ChannelCloseReason::Transport(err.to_string());
                    }

                    ping_sent_at = Some(Instant::now());
                }

                outbound = out_rx.recv() => {
                    match outbound {
                        Some(OutboundPacket::Control(json)) => {
                            if let Err(err) = encrypt_and_send_frames(&mut ws, &mut transport, 0, FrameKind::ControlJson, json.as_slice()).await {
                                break ChannelCloseReason::Transport(err.to_string());
                            }
                        }
                        Some(OutboundPacket::Binary { transfer_id, bytes }) => {
                            match encode_binary_chunks(transfer_id, &bytes) {
                                Ok(chunks) => {
                                    let mut failed = None;

                                    for chunk in chunks {
                                        if let Err(err) = encrypt_and_send_frames(&mut ws, &mut transport, 0, FrameKind::BinaryChunk, &chunk).await {
                                            failed = Some(err);

                                            break;
                                        }
                                    }

                                    if let Some(err) = failed {
                                        break ChannelCloseReason::Transport(err.to_string());
                                    }
                                }
                                Err(err) => {
                                    break ChannelCloseReason::ProtocolError(err.to_string());
                                }
                            }
                        }
                        Some(OutboundPacket::Close(code, reason)) => {
                            let _ = send_ws_close(&mut ws, code, &reason).await;

                            break ChannelCloseReason::Normal;
                        }
                        None => {
                            let _ = send_ws_close(&mut ws, 1000, "closed").await;

                            break ChannelCloseReason::Normal;
                        }
                    }
                }

                inbound = ws.next() => {
                    match inbound {
                        Some(Ok(Message::Binary(ciphertext))) => {
                            last_activity = Instant::now();

                            let plaintext = match transport.decrypt(&ciphertext) {
                                Ok(pt) => pt,
                                Err(err) => {
                                    let _ = send_ws_close(&mut ws, 1002, "decrypt failed").await;

                                    break ChannelCloseReason::ProtocolError(err.to_string());
                                }
                            };

                            let frame = match decode_frame(&plaintext) {
                                Ok(frame) => frame,
                                Err(err) => {
                                    let _ = send_ws_close(&mut ws, 1002, "bad frame").await;

                                    break ChannelCloseReason::ProtocolError(err.to_string());
                                }
                            };

                            let completed = match reassembler.push(frame, Instant::now()) {
                                Ok(Some(msg)) => msg,
                                Ok(None) => continue,
                                Err(err) => {
                                    let _ = send_ws_close(&mut ws, 1002, "reassembly failed").await;

                                    break ChannelCloseReason::ProtocolError(err.to_string());
                                }
                            };

                            let (stream, kind, payload) = completed;

                            if stream != 0 {
                                let _ = send_ws_close(&mut ws, 1002, "unexpected stream").await;

                                break ChannelCloseReason::ProtocolError(format!("unexpected stream {stream}"));
                            }

                            match kind {
                                FrameKind::Ping => {
                                    if let Err(err) = encrypt_and_send_frames(&mut ws, &mut transport, 0, FrameKind::Pong, &payload).await {
                                        break ChannelCloseReason::Transport(err.to_string());
                                    }
                                }
                                FrameKind::Pong => {
                                    ping_sent_at = None;
                                }
                                FrameKind::ControlJson => {
                                    match serde_json::from_slice::<RemoteControlMessage>(&payload) {
                                        Ok(message) => {
                                            if in_tx.send(ChannelInbound::Control(Box::new(message))).await.is_err() {
                                                break ChannelCloseReason::Normal;
                                            }
                                        }
                                        Err(err) => {
                                            let _ = send_ws_close(&mut ws, 1002, "invalid control json").await;

                                            break ChannelCloseReason::ProtocolError(err.to_string());
                                        }
                                    }
                                }
                                FrameKind::BinaryChunk => {
                                    match binary_assembler.push_chunk(&payload, Instant::now()) {
                                        Ok(Some((transfer_id, bytes))) => {
                                            if in_tx.send(ChannelInbound::Binary { transfer_id, bytes }).await.is_err() {
                                                break ChannelCloseReason::Normal;
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(err) => {
                                            let _ = send_ws_close(&mut ws, 1002, "bad binary chunk").await;

                                            break ChannelCloseReason::ProtocolError(err.to_string());
                                        }
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Ping(data))) => {
                            last_activity = Instant::now();

                            let _ = ws.send(Message::Pong(data)).await;
                        }
                        Some(Ok(Message::Pong(_))) => {
                            last_activity = Instant::now();
                            ping_sent_at = None;
                        }
                        Some(Ok(Message::Close(frame))) => {
                            break classify_close_frame(frame.as_ref());
                        }
                        Some(Ok(Message::Text(_))) => {
                            let _ = send_ws_close(&mut ws, 1002, "unexpected text frame").await;

                            break ChannelCloseReason::ProtocolError("unexpected text frame".into());
                        }
                        Some(Ok(Message::Frame(_))) => {}
                        Some(Err(err)) => {
                            break ChannelCloseReason::Transport(err.to_string());
                        }
                        None => {
                            break ChannelCloseReason::Transport("peer disconnected".into());
                        }
                    }
                }
            }
        };

        let _ = in_tx.send(ChannelInbound::Closed(close_reason)).await;
    });

    (EncryptedChannel { out_tx }, EncryptedChannelRx { in_rx })
}

async fn encrypt_and_send_frames<S>(
    ws: &mut WebSocketStream<S>,
    transport: &mut NoiseTransport,
    stream: u32,
    kind: FrameKind,
    payload: &[u8],
) -> Result<(), RemoteTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let frames = encode_frames(stream, kind, payload)?;

    for plain in frames {
        let ciphertext = transport.encrypt(&plain)?;

        ws.send(Message::Binary(ciphertext.into()))
            .await
            .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;
    }

    Ok(())
}

pub async fn send_ws_close<S>(
    ws: &mut WebSocketStream<S>,
    code: u16,
    reason: &str,
) -> Result<(), RemoteTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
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

    match code {
        1000 | 1001 => ChannelCloseReason::Normal,
        WS_CLOSE_DEVICE_REVOKED => ChannelCloseReason::DeviceRevoked,
        WS_CLOSE_HOST_OFFLINE => ChannelCloseReason::HostOffline,
        WS_CLOSE_RELAY_QUOTA => ChannelCloseReason::RelayQuotaExceeded,
        WS_CLOSE_KEEPALIVE_TIMEOUT => ChannelCloseReason::KeepaliveTimeout,
        _ => ChannelCloseReason::Transport(format!("ws close {code}: {}", frame.reason)),
    }
}

pub async fn read_binary_msg<S>(
    ws: &mut WebSocketStream<S>,
    after_preface: bool,
) -> Result<Vec<u8>, RemoteTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        match ws.next().await {
            Some(Ok(Message::Binary(bytes))) => return Ok(bytes.to_vec()),
            Some(Ok(Message::Ping(data))) => {
                ws.send(Message::Pong(data))
                    .await
                    .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;
            }
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Close(frame))) => {
                return Err(close_frame_to_error(frame.as_ref(), after_preface));
            }
            Some(Ok(Message::Text(_))) => {
                return Err(RemoteTransportError::WebSocket(
                    "unexpected text message during handshake".into(),
                ));
            }
            Some(Ok(Message::Frame(_))) => {}
            Some(Err(err)) => return Err(RemoteTransportError::WebSocket(err.to_string())),
            None => {
                if after_preface {
                    return Err(RemoteTransportError::ClosedAfterPreface);
                }

                return Err(RemoteTransportError::ChannelClosed(
                    "connection closed during handshake".into(),
                ));
            }
        }
    }
}

fn close_frame_to_error(frame: Option<&CloseFrame>, after_preface: bool) -> RemoteTransportError {
    let Some(frame) = frame else {
        return if after_preface {
            RemoteTransportError::ClosedAfterPreface
        } else {
            RemoteTransportError::ChannelClosed("closed".into())
        };
    };

    let code: u16 = frame.code.into();

    match code {
        WS_CLOSE_DEVICE_REVOKED => RemoteTransportError::DeviceRevoked,
        WS_CLOSE_HOST_OFFLINE => RemoteTransportError::HostOffline,
        WS_CLOSE_RELAY_QUOTA => RemoteTransportError::RelayQuotaExceeded,
        _ if after_preface => RemoteTransportError::ClosedAfterPreface,
        _ => RemoteTransportError::ChannelClosed(format!("ws close {code}: {}", frame.reason)),
    }
}

/// Runs the client half of the v3 Preface + 1-RTT Noise IK (or IKpsk1) handshake.
pub async fn client_handshake<S>(
    mut ws: WebSocketStream<S>,
    local_key: &DeviceKey,
    host_public_key: &[u8; 32],
    psk: Option<&[u8; 32]>,
    client_hello: &RemoteClientHello,
) -> Result<(WebSocketStream<S>, NoiseTransport, RemoteHostHello), RemoteTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    timeout(HANDSHAKE_TIMEOUT, async move {
        let offer = if psk.is_some() {
            Preface::pairing_offer()
        } else {
            Preface::channel_offer()
        };

        let offer_bytes = offer.encode();

        ws.send(Message::Binary(offer_bytes.to_vec().into()))
            .await
            .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

        let answer_raw = read_binary_msg(&mut ws, false).await?;
        let answer = Preface::decode(&answer_raw)?;

        if answer.kind == PrefaceKind::Rejected {
            return Err(RemoteTransportError::VersionMismatch {
                host_major: answer.major,
            });
        }

        if answer.kind != offer.kind {
            return Err(RemoteTransportError::WebSocket(
                "preface kind mismatch".into(),
            ));
        }

        let answer_bytes = answer.encode();
        let prologue = build_noise_prologue(offer.kind, &offer_bytes, &answer_bytes)?;

        let mut handshake = match psk {
            Some(psk_bytes) => {
                NoiseHandshake::initiator_ikpsk1(local_key, host_public_key, psk_bytes, &prologue)?
            }
            None => NoiseHandshake::initiator_ik(local_key, host_public_key, &prologue)?,
        };

        let hello_bytes = serde_json::to_vec(client_hello)
            .map_err(|err| RemoteTransportError::Core(err.into()))?;

        let msg1 = handshake.write_message(&hello_bytes)?;

        ws.send(Message::Binary(msg1.into()))
            .await
            .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

        let msg2 = read_binary_msg(&mut ws, true).await?;
        let host_hello_raw = handshake.read_message(&msg2)?;

        let host_hello: RemoteHostHello = serde_json::from_slice(&host_hello_raw)
            .map_err(|err| RemoteTransportError::Core(err.into()))?;

        let transport = handshake.into_transport()?;

        Ok((ws, transport, host_hello))
    })
    .await
    .map_err(|_| RemoteTransportError::HandshakeTimeout)?
}

/// Output of host preface negotiation before reading Noise msg1.
pub struct NegotiatedHostPreface {
    pub kind: PrefaceKind,
    pub prologue: Vec<u8>,
}

/// Runs the host half of the 7-byte preface negotiation.
pub async fn host_negotiate_preface<S>(
    ws: &mut WebSocketStream<S>,
) -> Result<NegotiatedHostPreface, RemoteTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    timeout(HANDSHAKE_TIMEOUT, async {
        let offer_raw = read_binary_msg(ws, false).await?;
        let offer = Preface::decode(&offer_raw)?;

        let answer = match negotiate_preface(offer) {
            Ok(answer) => answer,
            Err(err) => {
                let rejected = Preface::rejected().encode();
                let _ = ws.send(Message::Binary(rejected.to_vec().into())).await;
                let _ = send_ws_close(ws, WS_CLOSE_VERSION_MISMATCH, "version mismatch").await;

                return Err(RemoteTransportError::Core(err));
            }
        };

        let offer_bytes = offer.encode();
        let answer_bytes = answer.encode();

        ws.send(Message::Binary(answer_bytes.to_vec().into()))
            .await
            .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

        let prologue = build_noise_prologue(offer.kind, &offer_bytes, &answer_bytes)?;

        Ok(NegotiatedHostPreface {
            kind: offer.kind,
            prologue,
        })
    })
    .await
    .map_err(|_| RemoteTransportError::HandshakeTimeout)?
}

#[cfg(feature = "host")]
const MAX_WT_MESSAGE_BYTES: usize = 65_535 + 1024;

/// Host-side transport unifying LAN WebSocket, Relay WebSocket, and LAN WebTransport streams.
#[cfg(feature = "host")]
pub enum HostSocket {
    LanWs(Box<WebSocketStream<TcpStream>>),
    RelayWs(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    LanWt(IncomingWebTransportStream),
}

#[cfg(feature = "host")]
enum HostRawEvent {
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Close(ChannelCloseReason),
    Text,
    Error(String),
    Eof,
}

#[cfg(feature = "host")]
impl HostSocket {
    pub async fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), RemoteTransportError> {
        match self {
            Self::LanWs(ws) => ws
                .send(Message::Binary(bytes.into()))
                .await
                .map_err(|err| RemoteTransportError::WebSocket(err.to_string())),
            Self::RelayWs(ws) => ws
                .send(Message::Binary(bytes.into()))
                .await
                .map_err(|err| RemoteTransportError::WebSocket(err.to_string())),
            Self::LanWt(wt) => {
                if bytes.len() > MAX_WT_MESSAGE_BYTES {
                    return Err(RemoteTransportError::WebSocket(
                        "WebTransport outbound frame exceeds limit".into(),
                    ));
                }

                let len_le = (bytes.len() as u32).to_le_bytes();

                wt.send
                    .write_all(&len_le)
                    .await
                    .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))?;

                wt.send
                    .write_all(&bytes)
                    .await
                    .map_err(|err| RemoteTransportError::WebSocket(err.to_string()))
            }
        }
    }

    pub async fn send_close(
        &mut self,
        code: u16,
        reason: &str,
    ) -> Result<(), RemoteTransportError> {
        match self {
            Self::LanWs(ws) => send_ws_close(ws, code, reason).await,
            Self::RelayWs(ws) => send_ws_close(ws, code, reason).await,
            Self::LanWt(wt) => {
                // Flush the QUIC send stream FIN before closing the connection so in-flight
                // final messages (such as pairing msg2) are delivered before CONNECTION_CLOSE.
                let _ = wt.send.finish().await;

                if code == 1000 {
                    let _ = timeout(Duration::from_millis(250), wt.connection.closed()).await;
                }

                wt.connection
                    .close(VarInt::from_u32(u32::from(code)), reason.as_bytes());

                Ok(())
            }
        }
    }

    async fn send_pong(&mut self, data: Vec<u8>) {
        match self {
            Self::LanWs(ws) => {
                let _ = ws.send(Message::Pong(data.into())).await;
            }
            Self::RelayWs(ws) => {
                let _ = ws.send(Message::Pong(data.into())).await;
            }
            Self::LanWt(_) => {}
        }
    }

    async fn recv_event(&mut self) -> HostRawEvent {
        match self {
            Self::LanWs(ws) => map_ws_next(ws.next().await),
            Self::RelayWs(ws) => map_ws_next(ws.next().await),
            Self::LanWt(wt) => {
                let mut len_buf = [0u8; 4];

                if let Err(err) = wt.recv.read_exact(&mut len_buf).await {
                    return match err {
                        StreamReadExactError::FinishedEarly(_) => HostRawEvent::Eof,
                        other => HostRawEvent::Error(other.to_string()),
                    };
                }

                let len = u32::from_le_bytes(len_buf) as usize;

                if len > MAX_WT_MESSAGE_BYTES {
                    return HostRawEvent::Error(format!(
                        "WebTransport inbound frame too large ({len} bytes)"
                    ));
                }

                let mut payload = vec![0u8; len];

                if let Err(err) = wt.recv.read_exact(&mut payload).await {
                    return HostRawEvent::Error(err.to_string());
                }

                HostRawEvent::Binary(payload)
            }
        }
    }

    pub async fn read_binary_msg(
        &mut self,
        after_preface: bool,
    ) -> Result<Vec<u8>, RemoteTransportError> {
        loop {
            match self.recv_event().await {
                HostRawEvent::Binary(bytes) => return Ok(bytes),
                HostRawEvent::Ping(data) => self.send_pong(data).await,
                HostRawEvent::Pong => {}
                HostRawEvent::Close(reason) => {
                    return Err(match reason {
                        ChannelCloseReason::DeviceRevoked => RemoteTransportError::DeviceRevoked,
                        ChannelCloseReason::HostOffline => RemoteTransportError::HostOffline,
                        ChannelCloseReason::RelayQuotaExceeded => {
                            RemoteTransportError::RelayQuotaExceeded
                        }
                        _ if after_preface => RemoteTransportError::ClosedAfterPreface,
                        other => RemoteTransportError::ChannelClosed(format!("{other:?}")),
                    });
                }
                HostRawEvent::Text => {
                    return Err(RemoteTransportError::WebSocket(
                        "unexpected text message during handshake".into(),
                    ));
                }
                HostRawEvent::Error(msg) => return Err(RemoteTransportError::WebSocket(msg)),
                HostRawEvent::Eof => {
                    if after_preface {
                        return Err(RemoteTransportError::ClosedAfterPreface);
                    }

                    return Err(RemoteTransportError::ChannelClosed(
                        "connection closed during handshake".into(),
                    ));
                }
            }
        }
    }

    pub async fn negotiate_preface(
        &mut self,
    ) -> Result<NegotiatedHostPreface, RemoteTransportError> {
        timeout(HANDSHAKE_TIMEOUT, async {
            let offer_raw = self.read_binary_msg(false).await?;
            let offer = Preface::decode(&offer_raw)?;

            let answer = match negotiate_preface(offer) {
                Ok(answer) => answer,
                Err(err) => {
                    let rejected = Preface::rejected().encode();
                    let _ = self.send_binary(rejected.to_vec()).await;

                    let _ = self
                        .send_close(WS_CLOSE_VERSION_MISMATCH, "version mismatch")
                        .await;

                    return Err(RemoteTransportError::Core(err));
                }
            };

            let offer_bytes = offer.encode();
            let answer_bytes = answer.encode();

            self.send_binary(answer_bytes.to_vec()).await?;

            let prologue = build_noise_prologue(offer.kind, &offer_bytes, &answer_bytes)?;

            Ok(NegotiatedHostPreface {
                kind: offer.kind,
                prologue,
            })
        })
        .await
        .map_err(|_| RemoteTransportError::HandshakeTimeout)?
    }

    async fn encrypt_and_send_frames(
        &mut self,
        transport: &mut NoiseTransport,
        stream: u32,
        kind: FrameKind,
        payload: &[u8],
    ) -> Result<(), RemoteTransportError> {
        let frames = encode_frames(stream, kind, payload)?;

        for plain in frames {
            let ciphertext = transport.encrypt(&plain)?;

            self.send_binary(ciphertext).await?;
        }

        Ok(())
    }
}

#[cfg(feature = "host")]
fn map_ws_next(next: Option<Result<Message, WsError>>) -> HostRawEvent {
    match next {
        Some(Ok(Message::Binary(bytes))) => HostRawEvent::Binary(bytes.to_vec()),
        Some(Ok(Message::Ping(data))) => HostRawEvent::Ping(data.to_vec()),
        Some(Ok(Message::Pong(_))) => HostRawEvent::Pong,
        Some(Ok(Message::Close(frame))) => {
            HostRawEvent::Close(classify_close_frame(frame.as_ref()))
        }
        Some(Ok(Message::Text(_))) => HostRawEvent::Text,
        Some(Ok(Message::Frame(_))) => HostRawEvent::Pong,
        Some(Err(err)) => HostRawEvent::Error(err.to_string()),
        None => HostRawEvent::Eof,
    }
}

/// Spawns encrypted reader/writer tasks over any handshaken host socket (WS or WebTransport).
#[cfg(feature = "host")]
pub fn spawn_host_encrypted_channel(
    mut sock: HostSocket,
    mut transport: NoiseTransport,
) -> (EncryptedChannel, EncryptedChannelRx) {
    let (out_tx, mut out_rx) = mpsc::channel::<OutboundPacket>(OUTBOUND_QUEUE_CAP);

    let (in_tx, in_rx) = mpsc::channel::<ChannelInbound>(OUTBOUND_QUEUE_CAP);

    tokio::spawn(async move {
        let mut reassembler = FrameReassembler::new();
        let mut binary_assembler = BinaryTransferAssembler::new();
        let mut last_activity = Instant::now();
        let mut ping_sent_at: Option<Instant> = None;

        let close_reason = loop {
            let now = Instant::now();

            let next_timer = if let Some(sent_at) = ping_sent_at {
                sent_at + KEEPALIVE_PONG_TIMEOUT
            } else {
                last_activity + KEEPALIVE_IDLE
            };

            let wait = next_timer.saturating_duration_since(now);

            tokio::select! {
                _ = sleep(wait) => {
                    if ping_sent_at.is_some() {
                        let _ = sock.send_close(WS_CLOSE_KEEPALIVE_TIMEOUT, "keepalive timeout").await;

                        break ChannelCloseReason::KeepaliveTimeout;
                    }

                    if let Err(err) = sock.encrypt_and_send_frames(&mut transport, 0, FrameKind::Ping, &[]).await {
                        break ChannelCloseReason::Transport(err.to_string());
                    }

                    ping_sent_at = Some(Instant::now());
                }

                outbound = out_rx.recv() => {
                    match outbound {
                        Some(OutboundPacket::Control(json)) => {
                            if let Err(err) = sock.encrypt_and_send_frames(&mut transport, 0, FrameKind::ControlJson, json.as_slice()).await {
                                break ChannelCloseReason::Transport(err.to_string());
                            }
                        }
                        Some(OutboundPacket::Binary { transfer_id, bytes }) => {
                            match encode_binary_chunks(transfer_id, &bytes) {
                                Ok(chunks) => {
                                    let mut failed = None;

                                    for chunk in chunks {
                                        if let Err(err) = sock.encrypt_and_send_frames(&mut transport, 0, FrameKind::BinaryChunk, &chunk).await {
                                            failed = Some(err);

                                            break;
                                        }
                                    }

                                    if let Some(err) = failed {
                                        break ChannelCloseReason::Transport(err.to_string());
                                    }
                                }
                                Err(err) => {
                                    break ChannelCloseReason::ProtocolError(err.to_string());
                                }
                            }
                        }
                        Some(OutboundPacket::Close(code, reason)) => {
                            let _ = sock.send_close(code, &reason).await;

                            break ChannelCloseReason::Normal;
                        }
                        None => {
                            let _ = sock.send_close(1000, "closed").await;

                            break ChannelCloseReason::Normal;
                        }
                    }
                }

                inbound = sock.recv_event() => {
                    match inbound {
                        HostRawEvent::Binary(ciphertext) => {
                            last_activity = Instant::now();

                            let plaintext = match transport.decrypt(&ciphertext) {
                                Ok(pt) => pt,
                                Err(err) => {
                                    let _ = sock.send_close(1002, "decrypt failed").await;

                                    break ChannelCloseReason::ProtocolError(err.to_string());
                                }
                            };

                            let frame = match decode_frame(&plaintext) {
                                Ok(frame) => frame,
                                Err(err) => {
                                    let _ = sock.send_close(1002, "bad frame").await;

                                    break ChannelCloseReason::ProtocolError(err.to_string());
                                }
                            };

                            let completed = match reassembler.push(frame, Instant::now()) {
                                Ok(Some(msg)) => msg,
                                Ok(None) => continue,
                                Err(err) => {
                                    let _ = sock.send_close(1002, "reassembly failed").await;

                                    break ChannelCloseReason::ProtocolError(err.to_string());
                                }
                            };

                            let (stream, kind, payload) = completed;

                            if stream != 0 {
                                let _ = sock.send_close(1002, "unexpected stream").await;

                                break ChannelCloseReason::ProtocolError(format!("unexpected stream {stream}"));
                            }

                            match kind {
                                FrameKind::Ping => {
                                    if let Err(err) = sock.encrypt_and_send_frames(&mut transport, 0, FrameKind::Pong, &payload).await {
                                        break ChannelCloseReason::Transport(err.to_string());
                                    }
                                }
                                FrameKind::Pong => {
                                    ping_sent_at = None;
                                }
                                FrameKind::ControlJson => {
                                    match serde_json::from_slice::<RemoteControlMessage>(&payload) {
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
                                FrameKind::BinaryChunk => {
                                    match binary_assembler.push_chunk(&payload, Instant::now()) {
                                        Ok(Some((transfer_id, bytes))) => {
                                            if in_tx.send(ChannelInbound::Binary { transfer_id, bytes }).await.is_err() {
                                                break ChannelCloseReason::Normal;
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(err) => {
                                            let _ = sock.send_close(1002, "bad binary chunk").await;

                                            break ChannelCloseReason::ProtocolError(err.to_string());
                                        }
                                    }
                                }
                            }
                        }
                        HostRawEvent::Ping(data) => {
                            last_activity = Instant::now();

                            sock.send_pong(data).await;
                        }
                        HostRawEvent::Pong => {
                            last_activity = Instant::now();
                            ping_sent_at = None;
                        }
                        HostRawEvent::Close(reason) => break reason,
                        HostRawEvent::Text => {
                            let _ = sock.send_close(1002, "unexpected text frame").await;

                            break ChannelCloseReason::ProtocolError("unexpected text frame".into());
                        }
                        HostRawEvent::Error(err) => break ChannelCloseReason::Transport(err),
                        HostRawEvent::Eof => {
                            break ChannelCloseReason::Transport("peer disconnected".into());
                        }
                    }
                }
            }
        };

        let _ = in_tx.send(ChannelInbound::Closed(close_reason)).await;
    });

    (EncryptedChannel { out_tx }, EncryptedChannelRx { in_rx })
}
