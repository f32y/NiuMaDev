use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use nmd_protocol::id::DeviceId;
use sha2::{Digest, Sha256};
use snow::Builder;
use zeroize::Zeroize;

use crate::base32::encode_crockford_lower;
use crate::error::RemoteCoreError;
use crate::noise::NOISE_PATTERN_IK;

/// Static X25519 identity key pair for a desktop host or mobile client.
#[derive(Clone)]
pub struct DeviceKey {
    private: [u8; 32],
    public: [u8; 32],
}

impl Drop for DeviceKey {
    fn drop(&mut self) {
        self.private.zeroize();
    }
}

impl DeviceKey {
    /// Generates a fresh random X25519 key pair using the Noise curve implementation.
    pub fn generate() -> Result<Self, RemoteCoreError> {
        let params = NOISE_PATTERN_IK.parse()?;
        let pair = Builder::new(params).generate_keypair()?;

        Ok(Self {
            private: slice_to_key(&pair.private)?,
            public: slice_to_key(&pair.public)?,
        })
    }

    /// Reconstructs a key pair from persisted private and public halves.
    pub fn from_parts(private: [u8; 32], public: [u8; 32]) -> Self {
        Self { private, public }
    }

    /// Deserializes a key pair from a 64-byte `[private || public]` blob.
    pub fn from_combined_bytes(bytes: &[u8]) -> Result<Self, RemoteCoreError> {
        if bytes.len() != 64 {
            return Err(RemoteCoreError::Malformed(
                "combined device key must be 64 bytes",
            ));
        }

        let private = slice_to_key(&bytes[..32])?;
        let public = slice_to_key(&bytes[32..64])?;

        Ok(Self { private, public })
    }

    /// Serializes both halves into a 64-byte `[private || public]` buffer for sealed storage.
    pub fn to_combined_bytes(&self) -> [u8; 64] {
        let mut combined = [0u8; 64];

        combined[..32].copy_from_slice(&self.private);
        combined[32..64].copy_from_slice(&self.public);

        combined
    }

    pub fn private_bytes(&self) -> &[u8; 32] {
        &self.private
    }

    pub fn public_bytes(&self) -> &[u8; 32] {
        &self.public
    }

    pub fn public_key_b64(&self) -> String {
        encode_public_key_b64(&self.public)
    }

    pub fn public_key_b64url(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.public)
    }

    pub fn device_id(&self) -> DeviceId {
        derive_device_id(&self.public)
    }
}

impl fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceKey")
            .field("device_id", &self.device_id())
            .finish_non_exhaustive()
    }
}

/// Derives the 16-character lowercase Crockford Base32 device ID from a 32-byte public key.
pub fn derive_device_id(public: &[u8; 32]) -> DeviceId {
    let digest = Sha256::digest(public);

    DeviceId::from(encode_crockford_lower(&digest[..10]))
}

pub fn encode_public_key_b64(public: &[u8; 32]) -> String {
    STANDARD.encode(public)
}

pub fn decode_public_key_b64(encoded: &str) -> Result<[u8; 32], RemoteCoreError> {
    let raw = STANDARD
        .decode(encoded.trim())
        .map_err(|_| RemoteCoreError::Malformed("invalid base64 public key"))?;

    slice_to_key(&raw)
}

pub(crate) fn slice_to_key(bytes: &[u8]) -> Result<[u8; 32], RemoteCoreError> {
    bytes
        .try_into()
        .map_err(|_| RemoteCoreError::Malformed("expected 32-byte key"))
}

#[cfg(test)]
mod tests {
    use nmd_protocol::remote::is_valid_remote_device_id;

    use super::*;

    #[test]
    fn generated_device_key_produces_valid_id_and_roundtrips() {
        let key = DeviceKey::generate().unwrap();
        let id = key.device_id();

        assert!(is_valid_remote_device_id(id.as_str()));

        let combined = key.to_combined_bytes();
        let restored = DeviceKey::from_combined_bytes(&combined).unwrap();

        assert_eq!(restored.public_bytes(), key.public_bytes());
        assert_eq!(restored.private_bytes(), key.private_bytes());
        assert_eq!(restored.device_id(), id);

        let b64 = key.public_key_b64();

        assert_eq!(decode_public_key_b64(&b64).unwrap(), *key.public_bytes());
    }
}
