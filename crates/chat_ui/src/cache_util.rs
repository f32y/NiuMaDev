//! Shared cache and content-fingerprinting re-exports for `nmd_chat_ui`.

pub(crate) use nmd_protocol::format::{FNV_OFFSET_BASIS, fnv_hash, fnv_mix};
pub(crate) use nmd_ui::{BoundedGpuCache, GpuCacheEntry};
