//! Shared cache and content-fingerprinting re-exports for `nmd_chat_ui`.

pub(crate) use nmd_protocol::format::{FNV_OFFSET_BASIS, fnv_hash, fnv_mix};
pub(crate) use nmd_ui::{BoundedGpuCache, GpuCacheEntry};

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Precomputed dual 64-bit content fingerprint (SipHash + FNV-1a) stored on immutable blocks so
/// per-frame cache lookups in `render()` avoid re-hashing up to 128 KiB of code or Mermaid text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ContentDigest {
    pub sip_hash: u64,
    pub fnv_hash: u64,
}

impl ContentDigest {
    pub const ZERO: Self = Self {
        sip_hash: 0,
        fnv_hash: 0,
    };

    pub fn of_str(text: &str) -> Self {
        let mut sip = DefaultHasher::new();

        text.hash(&mut sip);

        Self {
            sip_hash: sip.finish(),
            fnv_hash: fnv_hash(text.as_bytes()),
        }
    }
}
