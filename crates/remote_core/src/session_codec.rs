//! Sans-I/O v3 client handshake state machine and post-handshake Noise frame codec
//! shared between native (`nmd_remote`) and WebAssembly (`nmd_web_core`) transports.

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use thiserror::Error;
use zeroize::Zeroize;

use crate::error::RemoteCoreError;
use crate::frame::{
    BinaryTransferAssembler, FrameReassembler, FrameType, StreamClosePayload, decode_frame,
    decode_stream_window_update, encode_binary_chunks, encode_frames,
};
use crate::identity::DeviceKey;
use crate::noise::{NoiseHandshake, NoiseTransport};
use crate::preface::{PREFACE_LEN, Preface, PrefaceType, build_noise_prologue};
use crate::protocol::{RemoteClientHello, RemoteHostHello};

/// Failure returned while stepping [`ClientHandshakeMachine`].
#[derive(Debug, Error)]
pub enum HandshakeError {
    #[error("version_mismatch:{host_major}")]
    VersionMismatch { host_major: u8 },
    #[error("preface kind mismatch")]
    PrefaceKindMismatch,
    #[error("handshake preface not completed")]
    PrefaceNotCompleted,
    #[error("invalid RemoteHostHello payload: {0}")]
    InvalidHostHello(serde_json::Error),
    #[error("{0}")]
    Core(#[from] RemoteCoreError),
}

/// Sans-I/O initiator half of the v3 Preface + 1-RTT Noise IK / IKpsk1 handshake.
pub struct ClientHandshakeMachine {
    local_key: DeviceKey,
    host_public_key: [u8; 32],
    psk: Option<[u8; 32]>,
    offer: Preface,
    offer_bytes: [u8; PREFACE_LEN],
    noise: Option<NoiseHandshake>,
}

impl Drop for ClientHandshakeMachine {
    fn drop(&mut self) {
        if let Some(psk) = self.psk.as_mut() {
            psk.zeroize();
        }
    }
}

impl ClientHandshakeMachine {
    pub fn new(local_key: DeviceKey, host_public_key: [u8; 32], psk: Option<[u8; 32]>) -> Self {
        let offer = if psk.is_some() {
            Preface::pairing_offer()
        } else {
            Preface::channel_offer()
        };

        let offer_bytes = offer.encode();

        Self {
            local_key,
            host_public_key,
            psk,
            offer,
            offer_bytes,
            noise: None,
        }
    }

    pub fn preface_offer(&self) -> &[u8; PREFACE_LEN] {
        &self.offer_bytes
    }

    pub fn process_preface_answer(
        &mut self,
        answer_raw: &[u8],
        client_hello: &RemoteClientHello,
    ) -> Result<Vec<u8>, HandshakeError> {
        let answer = Preface::decode(answer_raw)?;

        if answer.ty == PrefaceType::Rejected {
            return Err(HandshakeError::VersionMismatch {
                host_major: answer.major,
            });
        }
        if answer.ty != self.offer.ty {
            return Err(HandshakeError::PrefaceKindMismatch);
        }

        let answer_bytes = answer.encode();
        let prologue = build_noise_prologue(self.offer.ty, &self.offer_bytes, &answer_bytes)?;
        let hello_bytes = serde_json::to_vec(client_hello).map_err(RemoteCoreError::Json)?;

        let mut noise = match &self.psk {
            Some(psk) => NoiseHandshake::initiator_ikpsk1(
                &self.local_key,
                &self.host_public_key,
                psk,
                &prologue,
            )?,
            None => {
                NoiseHandshake::initiator_ik(&self.local_key, &self.host_public_key, &prologue)?
            }
        };

        let msg1 = noise.write_message(&hello_bytes)?;
        self.noise = Some(noise);

        Ok(msg1)
    }

    pub fn finish(
        &mut self,
        msg2: &[u8],
    ) -> Result<(RemoteHostHello, NoiseTransport), HandshakeError> {
        let mut noise = self
            .noise
            .take()
            .ok_or(HandshakeError::PrefaceNotCompleted)?;
        let raw = noise.read_message(msg2)?;
        let host_hello: RemoteHostHello =
            serde_json::from_slice(&raw).map_err(HandshakeError::InvalidHostHello)?;
        let transport = noise.into_transport()?;

        Ok((host_hello, transport))
    }
}

/// Decoded post-handshake transport packet returned by [`EncryptedFrameCodec`].
#[derive(Debug, PartialEq, Eq)]
pub enum DecodedTransportPacket {
    Incomplete,
    ControlJson(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Binary {
        transfer_id: u64,
        bytes: Vec<u8>,
    },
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
}

/// Post-handshake Noise cipher combined with multiplexed frame and binary-transfer reassemblers.
pub struct EncryptedFrameCodec {
    noise: NoiseTransport,
    reassembler: FrameReassembler,
    binary_assembler: BinaryTransferAssembler,
}

impl EncryptedFrameCodec {
    pub fn new(noise: NoiseTransport) -> Self {
        Self {
            noise,
            reassembler: FrameReassembler::new(),
            binary_assembler: BinaryTransferAssembler::new(),
        }
    }

    pub fn encrypt_framed(
        &mut self,
        ty: FrameType,
        payload: &[u8],
    ) -> Result<Vec<Vec<u8>>, RemoteCoreError> {
        if ty.is_multiplexed_stream() {
            return Err(RemoteCoreError::Malformed(
                "stream frame kind requires non-zero stream id",
            ));
        }

        let frames = encode_frames(0, ty, payload)?;
        let mut out = Vec::with_capacity(frames.len());

        for plain in frames {
            out.push(self.noise.encrypt(&plain)?);
        }

        Ok(out)
    }

    pub fn encrypt_stream_framed(
        &mut self,
        stream: u32,
        ty: FrameType,
        payload: &[u8],
    ) -> Result<Vec<Vec<u8>>, RemoteCoreError> {
        if stream == 0 || !ty.is_multiplexed_stream() {
            return Err(RemoteCoreError::Malformed(
                "multiplexed stream frame requires non-zero stream id and stream kind",
            ));
        }

        let frames = encode_frames(stream, ty, payload)?;
        let mut out = Vec::with_capacity(frames.len());

        for plain in frames {
            out.push(self.noise.encrypt(&plain)?);
        }

        Ok(out)
    }

    pub fn encrypt_binary(
        &mut self,
        transfer_id: u64,
        bytes: &[u8],
    ) -> Result<Vec<Vec<u8>>, RemoteCoreError> {
        let chunks = encode_binary_chunks(transfer_id, bytes)?;
        let mut out = Vec::with_capacity(chunks.len());

        for chunk in chunks {
            out.extend(self.encrypt_framed(FrameType::BinaryChunk, &chunk)?);
        }

        Ok(out)
    }

    pub fn decrypt_packet_at_ms(
        &mut self,
        ciphertext: &[u8],
        now_ms: u64,
    ) -> Result<DecodedTransportPacket, RemoteCoreError> {
        let plaintext = self.noise.decrypt(ciphertext)?;
        let frame = decode_frame(&plaintext)?;

        let Some((stream, ty, payload)) = self.reassembler.push_at_ms(frame, now_ms)? else {
            return Ok(DecodedTransportPacket::Incomplete);
        };

        self.dispatch_reassembled(stream, ty, payload, |assembler, chunk| {
            assembler.push_chunk_at_ms(chunk, now_ms)
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn decrypt_packet(
        &mut self,
        ciphertext: &[u8],
        now: Instant,
    ) -> Result<DecodedTransportPacket, RemoteCoreError> {
        let plaintext = self.noise.decrypt(ciphertext)?;
        let frame = decode_frame(&plaintext)?;

        let Some((stream, ty, payload)) = self.reassembler.push(frame, now)? else {
            return Ok(DecodedTransportPacket::Incomplete);
        };

        self.dispatch_reassembled(stream, ty, payload, |assembler, chunk| {
            assembler.push_chunk(chunk, now)
        })
    }

    fn dispatch_reassembled(
        &mut self,
        stream: u32,
        ty: FrameType,
        payload: Vec<u8>,
        push_binary: impl FnOnce(
            &mut BinaryTransferAssembler,
            &[u8],
        ) -> Result<Option<(u64, Vec<u8>)>, RemoteCoreError>,
    ) -> Result<DecodedTransportPacket, RemoteCoreError> {
        if stream == 0 {
            match ty {
                FrameType::Ping => Ok(DecodedTransportPacket::Ping(payload)),
                FrameType::Pong => Ok(DecodedTransportPacket::Pong),
                FrameType::ControlJson => Ok(DecodedTransportPacket::ControlJson(payload)),
                FrameType::BinaryChunk => {
                    match push_binary(&mut self.binary_assembler, &payload)? {
                        Some((transfer_id, bytes)) => {
                            Ok(DecodedTransportPacket::Binary { transfer_id, bytes })
                        }
                        None => Ok(DecodedTransportPacket::Incomplete),
                    }
                }
                FrameType::StreamData
                | FrameType::StreamWindowUpdate
                | FrameType::StreamClose
                | FrameType::StreamControl => Err(RemoteCoreError::Malformed(
                    "multiplexed stream frame received on stream 0",
                )),
            }
        } else {
            match ty {
                FrameType::StreamData => Ok(DecodedTransportPacket::StreamData {
                    stream,
                    bytes: payload,
                }),
                FrameType::StreamWindowUpdate => {
                    let credit_bytes = decode_stream_window_update(&payload)?;
                    Ok(DecodedTransportPacket::StreamWindowUpdate {
                        stream,
                        credit_bytes,
                    })
                }
                FrameType::StreamClose => {
                    let close = StreamClosePayload::decode(&payload)?;
                    Ok(DecodedTransportPacket::StreamClose {
                        stream,
                        code: close.code,
                        reason: close.reason,
                    })
                }
                FrameType::StreamControl => Ok(DecodedTransportPacket::StreamControl {
                    stream,
                    bytes: payload,
                }),
                FrameType::ControlJson
                | FrameType::Ping
                | FrameType::Pong
                | FrameType::BinaryChunk => {
                    Err(RemoteCoreError::Malformed("unexpected frame stream"))
                }
            }
        }
    }
}
