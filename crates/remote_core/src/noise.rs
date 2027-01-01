use snow::{Builder, HandshakeState, TransportState};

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
        let state = self.state.into_transport_mode()?;
        Ok(NoiseTransport { state })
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

/// Post-handshake Noise transport cipher state.
pub struct NoiseTransport {
    state: TransportState,
}

impl NoiseTransport {
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, RemoteCoreError> {
        if plaintext.len() > MAX_NOISE_PLAINTEXT {
            return Err(RemoteCoreError::PayloadTooLarge {
                actual: plaintext.len(),
                limit: MAX_NOISE_PLAINTEXT,
            });
        }

        let mut buf = vec![0u8; plaintext.len() + NOISE_TAG_LEN];
        let written = self.state.write_message(plaintext, &mut buf)?;
        buf.truncate(written);

        Ok(buf)
    }

    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, RemoteCoreError> {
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

        let mut buf = vec![0u8; ciphertext.len()];
        let read = self.state.read_message(ciphertext, &mut buf)?;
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
}
