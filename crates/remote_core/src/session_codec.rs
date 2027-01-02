//! Sans-I/O v4 client handshake state machine and post-handshake Noise frame codec
//! shared between native (`nmd_remote`) and WebAssembly (`nmd_web_core`) transports.

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use thiserror::Error;
use zeroize::Zeroize;

use crate::error::RemoteCoreError;
use crate::frame::{
    FLAG_COMPRESSED, FrameReassembler, FrameType, MAX_MESSAGE_BYTES, ReassembledFrame,
    StreamClosePayload, decode_frame, decode_stream_window_update, decompress_payload_bounded,
    encode_frames_with_flags, maybe_compress_payload,
};
use crate::identity::DeviceKey;
use crate::noise::{NoiseHandshake, NoiseTransport, TransportLane};
use crate::preface::{PREFACE_LEN, Preface, PrefaceType, build_noise_prologue, encode_init_packet};
use crate::protocol::{RemoteClientHello, RemoteHostHello};

/// Failure returned while stepping [`ClientHandshakeMachine`].
#[derive(Debug, Error)]
pub enum HandshakeError {
    #[error("version_mismatch:{host_major}")]
    VersionMismatch { host_major: u8 },
    #[error("handshake init packet has not been built")]
    InitNotBuilt,
    #[error("invalid RemoteHostHello payload: {0}")]
    InvalidHostHello(serde_json::Error),
    #[error("{0}")]
    Core(#[from] RemoteCoreError),
}

/// Sans-I/O initiator half of the v4 1-RTT Noise IK / IKpsk1 handshake (preface prepended to msg1).
pub struct ClientHandshakeMachine {
    local_key: DeviceKey,
    host_public_key: [u8; 32],
    psk: Option<[u8; 32]>,
    header: Preface,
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
        let header = if psk.is_some() {
            Preface::pairing_offer()
        } else {
            Preface::channel_offer()
        };

        Self {
            local_key,
            host_public_key,
            psk,
            header,
            noise: None,
        }
    }

    /// Builds the combined v4 initial binary frame (`[7-byte Preface][Noise msg1]`).
    pub fn build_init_packet(
        &mut self,
        client_hello: &RemoteClientHello,
    ) -> Result<Vec<u8>, HandshakeError> {
        let header_bytes = self.header.encode();
        let prologue = build_noise_prologue(self.header.ty, &header_bytes)?;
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

        Ok(encode_init_packet(self.header, &msg1))
    }

    /// Completes the 1-RTT handshake from the host's response frame (`msg2` or a 7-byte rejection).
    pub fn finish(
        &mut self,
        msg2: &[u8],
    ) -> Result<(RemoteHostHello, NoiseTransport), HandshakeError> {
        if msg2.len() == PREFACE_LEN
            && let Ok(rejected) = Preface::decode(msg2)
            && rejected.ty == PrefaceType::Rejected
        {
            return Err(HandshakeError::VersionMismatch {
                host_major: rejected.major,
            });
        }

        let mut noise = self.noise.take().ok_or(HandshakeError::InitNotBuilt)?;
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

/// Post-handshake Noise cipher combined with built-in Raw Deflate and multiplexed frame reassembly.
pub struct EncryptedFrameCodec {
    noise: NoiseTransport,
    reassembler: FrameReassembler,
}

impl EncryptedFrameCodec {
    pub fn new(noise: NoiseTransport) -> Self {
        Self {
            noise,
            reassembler: FrameReassembler::new(),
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

        let (compressed, encoded_payload) = maybe_compress_payload(ty, payload);
        let extra_flags = if compressed { FLAG_COMPRESSED } else { 0 };
        let frames = encode_frames_with_flags(0, ty, extra_flags, &encoded_payload)?;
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

        let (compressed, encoded_payload) = maybe_compress_payload(ty, payload);
        let extra_flags = if compressed { FLAG_COMPRESSED } else { 0 };
        let frames = encode_frames_with_flags(stream, ty, extra_flags, &encoded_payload)?;

        // Keep StreamClose on the Bulk lane alongside StreamData so normal stream EOF cannot
        // overtake in-flight bulk chunks on dual-stream QUIC while Control RPCs, Pings, and
        // StreamWindowUpdate refills remain isolated on the high-priority Control lane.
        let lane = if matches!(ty, FrameType::StreamData | FrameType::StreamClose) {
            TransportLane::Bulk
        } else {
            TransportLane::Control
        };

        let mut out = Vec::with_capacity(frames.len());

        for plain in frames {
            out.push(self.noise.encrypt_lane(lane, &plain)?);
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

        let Some(reassembled) = self.reassembler.push_at_ms(frame, now_ms)? else {
            return Ok(DecodedTransportPacket::Incomplete);
        };

        self.dispatch_reassembled(reassembled)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn decrypt_packet(
        &mut self,
        ciphertext: &[u8],
        now: Instant,
    ) -> Result<DecodedTransportPacket, RemoteCoreError> {
        let plaintext = self.noise.decrypt(ciphertext)?;
        let frame = decode_frame(&plaintext)?;

        let Some(reassembled) = self.reassembler.push(frame, now)? else {
            return Ok(DecodedTransportPacket::Incomplete);
        };

        self.dispatch_reassembled(reassembled)
    }

    fn dispatch_reassembled(
        &mut self,
        reassembled: ReassembledFrame,
    ) -> Result<DecodedTransportPacket, RemoteCoreError> {
        let ReassembledFrame {
            stream,
            ty,
            compressed,
            payload,
        } = reassembled;

        let payload = if compressed {
            if !ty.supports_compression() {
                return Err(RemoteCoreError::Malformed(
                    "compression flag not allowed for frame kind",
                ));
            }

            decompress_payload_bounded(&payload, MAX_MESSAGE_BYTES)?
        } else {
            payload
        };

        if stream == 0 {
            match ty {
                FrameType::Ping => Ok(DecodedTransportPacket::Ping(payload)),
                FrameType::Pong => Ok(DecodedTransportPacket::Pong),
                FrameType::ControlJson => Ok(DecodedTransportPacket::ControlJson(payload)),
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
                FrameType::ControlJson | FrameType::Ping | FrameType::Pong => {
                    Err(RemoteCoreError::Malformed("unexpected frame stream"))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preface::decode_init_packet;
    use crate::protocol::{REMOTE_PROTOCOL_MAJOR, RemoteDevicePlatform};

    #[test]
    fn v4_handshake_and_compressed_control_roundtrip() {
        let host_key = DeviceKey::generate().unwrap();
        let client_key = DeviceKey::generate().unwrap();
        let mut client_hs = ClientHandshakeMachine::new(client_key, *host_key.public_bytes(), None);

        let client_hello = RemoteClientHello {
            device_name: "Phone".into(),
            platform: RemoteDevicePlatform::Ios,
            app_version: "4.0.0".into(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            hello_ms: 100,
            capabilities: Vec::new(),
            host_offer: None,
            catalog_cursor: None,
            resume: None,
            initial_attach: None,
        };

        let init_packet = client_hs.build_init_packet(&client_hello).unwrap();
        let (pref, msg1) = decode_init_packet(&init_packet).unwrap();
        assert_eq!(pref.ty, PrefaceType::Channel);
        assert_eq!(pref.major, REMOTE_PROTOCOL_MAJOR as u8);

        let prologue = build_noise_prologue(pref.ty, &pref.encode()).unwrap();
        let mut host_hs = NoiseHandshake::responder_ik(&host_key, &prologue).unwrap();
        let decoded_hello_raw = host_hs.read_message(msg1).unwrap();
        let decoded_hello: RemoteClientHello = serde_json::from_slice(&decoded_hello_raw).unwrap();
        assert_eq!(decoded_hello, client_hello);

        let host_hello = RemoteHostHello {
            host_id: host_key.device_id(),
            host_name: "Mac".into(),
            platform: RemoteDevicePlatform::Macos,
            app_version: "4.0.0".into(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses: Vec::new(),
            lan_wt_cert_hashes: Vec::new(),
            lan_wss_urls: Vec::new(),
            relay: None,
            capabilities: Vec::new(),
            mutual_accepted: false,
            session_id: None,
            resumed: false,
        };

        let msg2 = host_hs
            .write_message(&serde_json::to_vec(&host_hello).unwrap())
            .unwrap();
        let host_transport = host_hs.into_transport().unwrap();

        let (received_host_hello, client_transport) = client_hs.finish(&msg2).unwrap();
        assert_eq!(received_host_hello, host_hello);

        let mut host_codec = EncryptedFrameCodec::new(host_transport);
        let mut client_codec = EncryptedFrameCodec::new(client_transport);

        // Large JSON payload compresses into far fewer bytes and decrypts back identically.
        let big_payload = format!(
            r#"{{"kind":"event","items":[{}]}}"#,
            vec![r#"{"id":"item-1","text":"hello remote v4 deflate compression"}"#; 120].join(",")
        );
        let packets = host_codec
            .encrypt_framed(FrameType::ControlJson, big_payload.as_bytes())
            .unwrap();
        assert_eq!(packets.len(), 1);
        assert!(packets[0].len() < big_payload.len() / 5);

        let decoded = client_codec.decrypt_packet_at_ms(&packets[0], 1).unwrap();
        assert_eq!(
            decoded,
            DecodedTransportPacket::ControlJson(big_payload.into_bytes())
        );
    }

    #[test]
    fn v4_handshake_handles_rejected_preface() {
        let host_key = DeviceKey::generate().unwrap();
        let client_key = DeviceKey::generate().unwrap();
        let mut client_hs = ClientHandshakeMachine::new(client_key, *host_key.public_bytes(), None);

        let client_hello = RemoteClientHello {
            device_name: "Phone".into(),
            platform: RemoteDevicePlatform::Ios,
            app_version: "4.0.0".into(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            hello_ms: 100,
            capabilities: Vec::new(),
            host_offer: None,
            catalog_cursor: None,
            resume: None,
            initial_attach: None,
        };
        let _ = client_hs.build_init_packet(&client_hello).unwrap();

        let rejected = Preface {
            ty: PrefaceType::Rejected,
            major: 5,
            min_major: 5,
        }
        .encode();

        assert!(matches!(
            client_hs.finish(&rejected),
            Err(HandshakeError::VersionMismatch { host_major: 5 })
        ));
    }
}
