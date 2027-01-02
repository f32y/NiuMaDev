use snow::{Builder, HandshakeState, StatelessTransportState};

use crate::error::RemoteCoreError;
use crate::identity::{DeviceKey, slice_to_key};

pub const NOISE_PATTERN_IK: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
pub const NOISE_PATTERN_IKPSK1: &str = "Noise_IKpsk1_25519_ChaChaPoly_BLAKE2s";
pub const NOISE_PATTERN_XX: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

/// Maximum Noise message size per the Noise specification.
pub const MAX_NOISE_MESSAGE: usize = 65_535;

/// ChaChaPoly AEAD authentication tag length in bytes.
pub const NOISE_TAG_LEN: usize = 16;

/// Maximum plaintext bytes that fit in a single encrypted Noise transport message.
pub const MAX_NOISE_PLAINTEXT: usize = MAX_NOISE_MESSAGE - NOISE_TAG_LEN;

/// Cleartext 1-byte lane tag prepended to every post-handshake encrypted packet (and bound as AEAD
/// AAD) so zero-knowledge QUIC relays can route Control (`0x00`) and Bulk (`0x01`) onto isolated
/// QUIC streams without breaking Noise nonce ordering.
pub const TRANSPORT_LANE_CONTROL: u8 = 0x00;

pub const TRANSPORT_LANE_BULK: u8 = 0x01;

/// Independent post-handshake encryption lane sharing a Noise session with disjoint nonces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TransportLane {
    Control = TRANSPORT_LANE_CONTROL,
    Bulk = TRANSPORT_LANE_BULK,
}

impl TransportLane {
    pub const fn from_byte(byte: u8) -> Result<Self, RemoteCoreError> {
        match byte {
            TRANSPORT_LANE_CONTROL => Ok(Self::Control),
            TRANSPORT_LANE_BULK => Ok(Self::Bulk),
            _ => Err(RemoteCoreError::Malformed("unsupported transport lane tag")),
        }
    }

    pub const fn as_byte(self) -> u8 {
        self as u8
    }

    const fn nonce_for_seq(self, seq: u64) -> Result<u64, RemoteCoreError> {
        // Partition the 64-bit Noise nonce space into even nonces (Control) and odd nonces (Bulk).
        if seq >= (u64::MAX / 2) {
            return Err(RemoteCoreError::Malformed("noise lane nonce exhausted"));
        }
        Ok((seq << 1) | (self.as_byte() as u64))
    }
}

/// Noise handshake wrapper supporting 1-RTT IK (paired channels) and IKpsk1 (QR pairing).
pub struct NoiseHandshake {
    state: HandshakeState,
}

impl NoiseHandshake {
    pub fn initiator_ik(
        local: &DeviceKey,
        remote_public: &[u8; 32],
        prologue: &[u8],
    ) -> Result<Self, RemoteCoreError> {
        let params = NOISE_PATTERN_IK.parse()?;

        let state = Builder::new(params)
            .prologue(prologue)?
            .local_private_key(local.private_bytes())?
            .remote_public_key(remote_public)?
            .build_initiator()?;

        Ok(Self { state })
    }

    pub fn responder_ik(local: &DeviceKey, prologue: &[u8]) -> Result<Self, RemoteCoreError> {
        let params = NOISE_PATTERN_IK.parse()?;
        let state = Builder::new(params)
            .prologue(prologue)?
            .local_private_key(local.private_bytes())?
            .build_responder()?;
        Ok(Self { state })
    }

    pub fn initiator_ikpsk1(
        local: &DeviceKey,
        remote_public: &[u8; 32],
        psk: &[u8; 32],
        prologue: &[u8],
    ) -> Result<Self, RemoteCoreError> {
        let params = NOISE_PATTERN_IKPSK1.parse()?;

        let state = Builder::new(params)
            .prologue(prologue)?
            .local_private_key(local.private_bytes())?
            .remote_public_key(remote_public)?
            .psk(1, psk)?
            .build_initiator()?;

        Ok(Self { state })
    }

    pub fn responder_ikpsk1(
        local: &DeviceKey,
        psk: &[u8; 32],
        prologue: &[u8],
    ) -> Result<Self, RemoteCoreError> {
        let params = NOISE_PATTERN_IKPSK1.parse()?;

        let state = Builder::new(params)
            .prologue(prologue)?
            .local_private_key(local.private_bytes())?
            .psk(1, psk)?
            .build_responder()?;

        Ok(Self { state })
    }

    pub fn initiator_xx(local: &DeviceKey, prologue: &[u8]) -> Result<Self, RemoteCoreError> {
        let params = NOISE_PATTERN_XX.parse()?;

        let state = Builder::new(params)
            .prologue(prologue)?
            .local_private_key(local.private_bytes())?
            .build_initiator()?;

        Ok(Self { state })
    }

    pub fn responder_xx(local: &DeviceKey, prologue: &[u8]) -> Result<Self, RemoteCoreError> {
        let params = NOISE_PATTERN_XX.parse()?;

        let state = Builder::new(params)
            .prologue(prologue)?
            .local_private_key(local.private_bytes())?
            .build_responder()?;

        Ok(Self { state })
    }

    pub fn write_message(&mut self, payload: &[u8]) -> Result<Vec<u8>, RemoteCoreError> {
        if payload.len() > MAX_NOISE_PLAINTEXT {
            return Err(RemoteCoreError::PayloadTooLarge {
                actual: payload.len(),
                limit: MAX_NOISE_PLAINTEXT,
            });
        }

        let mut buf = vec![0u8; MAX_NOISE_MESSAGE];
        let written = self.state.write_message(payload, &mut buf)?;
        buf.truncate(written);

        Ok(buf)
    }

    pub fn read_message(&mut self, message: &[u8]) -> Result<Vec<u8>, RemoteCoreError> {
        if message.len() > MAX_NOISE_MESSAGE {
            return Err(RemoteCoreError::PayloadTooLarge {
                actual: message.len(),
                limit: MAX_NOISE_MESSAGE,
            });
        }

        let mut buf = vec![0u8; MAX_NOISE_MESSAGE];
        let read = self.state.read_message(message, &mut buf)?;
        buf.truncate(read);

        Ok(buf)
    }

    pub fn remote_static_public(&self) -> Result<[u8; 32], RemoteCoreError> {
        let bytes = self
            .state
            .get_remote_static()
            .ok_or(RemoteCoreError::Malformed("remote static key unavailable"))?;
        slice_to_key(bytes)
    }

    pub fn is_handshake_finished(&self) -> bool {
        self.state.is_handshake_finished()
    }

    /// Returns the current Noise handshake transcript hash (`h`), which matches on both
    /// initiator and responder immediately after msg1 is exchanged and can be used to derive
    /// a human-verifiable Short Authentication String (SAS).
    pub fn handshake_hash(&self) -> &[u8] {
        self.state.get_handshake_hash()
    }

    /// Derives a formatted 6-digit Short Authentication String (`XXX-XXX`) from the current
    /// Noise handshake transcript hash.
    pub fn pairing_sas_code(&self) -> String {
        derive_pairing_sas_code(self.handshake_hash())
    }

    pub fn into_transport(self) -> Result<NoiseTransport, RemoteCoreError> {
        let state = self.state.into_stateless_transport_mode()?;

        Ok(NoiseTransport {
            state,
            tx_ctrl_seq: 0,
            tx_bulk_seq: 0,
            rx_ctrl_seq: 0,
            rx_bulk_seq: 0,
        })
    }
}

/// Derives a 6-digit Short Authentication String (`XXX-XXX`) from a Noise handshake hash.
pub fn derive_pairing_sas_code(handshake_hash: &[u8]) -> String {
    let mut prefix = [0u8; 4];
    let len = handshake_hash.len().min(4);
    prefix[..len].copy_from_slice(&handshake_hash[..len]);
    let code = u32::from_be_bytes(prefix) % 1_000_000;
    format!("{:03}-{:03}", code / 1000, code % 1000)
}

/// Post-handshake Noise transport cipher state with independent Control (even nonce) and Bulk
/// (odd nonce) lanes so QUIC transports can deliver Control and Bulk on separate streams in any
/// relative order without AEAD nonce desynchronization.
pub struct NoiseTransport {
    state: StatelessTransportState,
    tx_ctrl_seq: u64,
    tx_bulk_seq: u64,
    rx_ctrl_seq: u64,
    rx_bulk_seq: u64,
}

impl NoiseTransport {
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, RemoteCoreError> {
        self.encrypt_lane(TransportLane::Control, plaintext)
    }

    pub fn encrypt_lane(
        &mut self,
        lane: TransportLane,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, RemoteCoreError> {
        if plaintext.len() > MAX_NOISE_PLAINTEXT {
            return Err(RemoteCoreError::PayloadTooLarge {
                actual: plaintext.len(),
                limit: MAX_NOISE_PLAINTEXT,
            });
        }

        let seq = match lane {
            TransportLane::Control => self.tx_ctrl_seq,
            TransportLane::Bulk => self.tx_bulk_seq,
        };

        let nonce = lane.nonce_for_seq(seq)?;
        let lane_byte = lane.as_byte();

        let mut buf = vec![0u8; 1 + plaintext.len() + NOISE_TAG_LEN];
        buf[0] = lane_byte;

        let written = self.state.write_message_with_additional_data(
            nonce,
            &[lane_byte],
            plaintext,
            &mut buf[1..],
        )?;
        buf.truncate(1 + written);

        match lane {
            TransportLane::Control => self.tx_ctrl_seq += 1,
            TransportLane::Bulk => self.tx_bulk_seq += 1,
        }

        Ok(buf)
    }

    pub fn decrypt(&mut self, packet: &[u8]) -> Result<Vec<u8>, RemoteCoreError> {
        let Some((&lane_byte, ciphertext)) = packet.split_first() else {
            return Err(RemoteCoreError::Malformed("empty noise transport packet"));
        };

        let lane = TransportLane::from_byte(lane_byte)?;

        if ciphertext.len() < NOISE_TAG_LEN {
            return Err(RemoteCoreError::Malformed(
                "noise ciphertext shorter than tag",
            ));
        }
        if ciphertext.len() > MAX_NOISE_MESSAGE {
            return Err(RemoteCoreError::PayloadTooLarge {
                actual: ciphertext.len(),
                limit: MAX_NOISE_MESSAGE,
            });
        }

        let seq = match lane {
            TransportLane::Control => self.rx_ctrl_seq,
            TransportLane::Bulk => self.rx_bulk_seq,
        };

        let nonce = lane.nonce_for_seq(seq)?;

        let mut buf = vec![0u8; ciphertext.len()];

        let read = self.state.read_message_with_additional_data(
            nonce,
            &[lane_byte],
            ciphertext,
            &mut buf,
        )?;
        buf.truncate(read);

        match lane {
            TransportLane::Control => self.rx_ctrl_seq += 1,
            TransportLane::Bulk => self.rx_bulk_seq += 1,
        }

        Ok(buf)
    }

    pub fn remote_static_public(&self) -> Result<[u8; 32], RemoteCoreError> {
        let bytes = self
            .state
            .get_remote_static()
            .ok_or(RemoteCoreError::Malformed("remote static key unavailable"))?;
        slice_to_key(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_ik_handshake_and_transport_roundtrip() {
        let host = DeviceKey::generate().unwrap();
        let client = DeviceKey::generate().unwrap();
        let prologue = b"NiuMaDev remote v3-test";
        let mut init =
            NoiseHandshake::initiator_ik(&client, host.public_bytes(), prologue).unwrap();
        let mut resp = NoiseHandshake::responder_ik(&host, prologue).unwrap();
        let msg1 = init.write_message(b"client-hello").unwrap();
        let recv1 = resp.read_message(&msg1).unwrap();
        assert_eq!(recv1, b"client-hello");
        assert_eq!(resp.remote_static_public().unwrap(), *client.public_bytes());
        assert_eq!(init.pairing_sas_code(), resp.pairing_sas_code());
        assert_eq!(init.pairing_sas_code().len(), 7);

        let msg2 = resp.write_message(b"host-hello").unwrap();
        let recv2 = init.read_message(&msg2).unwrap();
        assert_eq!(recv2, b"host-hello");
        assert!(init.is_handshake_finished());
        assert!(resp.is_handshake_finished());

        let mut client_tx = init.into_transport().unwrap();
        let mut host_tx = resp.into_transport().unwrap();
        let ct = client_tx.encrypt(b"hello v3").unwrap();
        let pt = host_tx.decrypt(&ct).unwrap();
        assert_eq!(pt, b"hello v3");
        let reply_ct = host_tx.encrypt(b"ack v3").unwrap();
        let reply_pt = client_tx.decrypt(&reply_ct).unwrap();
        assert_eq!(reply_pt, b"ack v3");
    }

    #[test]
    fn noise_ikpsk1_rejects_wrong_psk() {
        let host = DeviceKey::generate().unwrap();
        let client = DeviceKey::generate().unwrap();
        let prologue = b"NiuMaDev pair v3-test";
        let psk = [0x42u8; 32];
        let wrong_psk = [0x99u8; 32];
        let mut init =
            NoiseHandshake::initiator_ikpsk1(&client, host.public_bytes(), &psk, prologue).unwrap();
        let mut resp = NoiseHandshake::responder_ikpsk1(&host, &wrong_psk, prologue).unwrap();
        let msg1 = init.write_message(b"pair-req").unwrap();
        assert!(resp.read_message(&msg1).is_err());
    }

    #[test]
    fn noise_xx_handshake_sas_and_transport_roundtrip() {
        let host = DeviceKey::generate().unwrap();
        let client = DeviceKey::generate().unwrap();
        let prologue = b"NiuMaDev direct-pair v3-test";
        let mut init = NoiseHandshake::initiator_xx(&client, prologue).unwrap();
        let mut resp = NoiseHandshake::responder_xx(&host, prologue).unwrap();

        let msg1 = init.write_message(b"").unwrap();
        assert!(resp.read_message(&msg1).unwrap().is_empty());

        let msg2 = resp.write_message(b"host-offer").unwrap();
        assert_eq!(init.read_message(&msg2).unwrap(), b"host-offer");
        assert_eq!(init.remote_static_public().unwrap(), *host.public_bytes());

        let msg3 = init.write_message(b"client-hello").unwrap();
        assert_eq!(resp.read_message(&msg3).unwrap(), b"client-hello");
        assert_eq!(resp.remote_static_public().unwrap(), *client.public_bytes());

        assert!(init.is_handshake_finished());
        assert!(resp.is_handshake_finished());
        assert_eq!(init.pairing_sas_code(), resp.pairing_sas_code());

        let mut init_tx = init.into_transport().unwrap();
        let mut resp_tx = resp.into_transport().unwrap();
        let ct = resp_tx.encrypt(b"approved").unwrap();
        assert_eq!(init_tx.decrypt(&ct).unwrap(), b"approved");
    }

    #[test]
    fn dual_lane_noise_allows_inter_lane_reordering_and_authenticates_lane_tag() {
        let host = DeviceKey::generate().unwrap();
        let client = DeviceKey::generate().unwrap();
        let prologue = b"NiuMaDev dual-lane-test";
        let mut init =
            NoiseHandshake::initiator_ik(&client, host.public_bytes(), prologue).unwrap();
        let mut resp = NoiseHandshake::responder_ik(&host, prologue).unwrap();
        let m1 = init.write_message(b"c").unwrap();
        let _ = resp.read_message(&m1).unwrap();
        let m2 = resp.write_message(b"h").unwrap();
        let _ = init.read_message(&m2).unwrap();

        let mut sender = resp.into_transport().unwrap();
        let mut receiver = init.into_transport().unwrap();

        let bulk1 = sender
            .encrypt_lane(TransportLane::Bulk, b"chunk-1")
            .unwrap();
        let bulk2 = sender
            .encrypt_lane(TransportLane::Bulk, b"chunk-2")
            .unwrap();
        let ctrl1 = sender
            .encrypt_lane(TransportLane::Control, b"ping-urgent")
            .unwrap();

        assert_eq!(bulk1[0], TRANSPORT_LANE_BULK);
        assert_eq!(ctrl1[0], TRANSPORT_LANE_CONTROL);

        // Tampering with the cleartext lane byte must fail AEAD verification.
        let mut tampered = ctrl1.clone();
        tampered[0] = TRANSPORT_LANE_BULK;
        assert!(receiver.decrypt(&tampered).is_err());

        // Control packet arrives ahead of queued bulk packets and decrypts cleanly.
        assert_eq!(receiver.decrypt(&ctrl1).unwrap(), b"ping-urgent");
        assert_eq!(receiver.decrypt(&bulk1).unwrap(), b"chunk-1");
        assert_eq!(receiver.decrypt(&bulk2).unwrap(), b"chunk-2");
    }
}
