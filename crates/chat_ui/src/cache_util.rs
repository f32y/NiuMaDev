//! Shared cache and content-fingerprinting re-exports for `nmd_chat_ui`.

pub(crate) use nmd_base::format::{FNV_OFFSET_BASIS, fnv_hash, fnv_mix};
pub(crate) use nmd_ui::{BoundedGpuCache, GpuCacheEntry, TwoGenCache};

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use gpui::{Hsla, Rgba};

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

pub(crate) fn opaque_base(color: Hsla, dark_mode: bool) -> Rgba {
    let fallback = if dark_mode {
        Rgba {
            r: 0.08,
            g: 0.08,
            b: 0.10,
            a: 1.0,
        }
    } else {
        Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        }
    };

    composite_rgba(Rgba::from(color), fallback)
}

pub(crate) fn composite_rgba(fg: Rgba, bg: Rgba) -> Rgba {
    let alpha = fg.a.clamp(0.0, 1.0);
    let inv = 1.0 - alpha;

    Rgba {
        r: (fg.r * alpha + bg.r * inv).clamp(0.0, 1.0),
        g: (fg.g * alpha + bg.g * inv).clamp(0.0, 1.0),
        b: (fg.b * alpha + bg.b * inv).clamp(0.0, 1.0),
        a: 1.0,
    }
}

pub(crate) fn rgba_bytes(rgba: Rgba) -> [u8; 4] {
    let r = (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8;

    [r, g, b, 255]
}

pub(crate) fn rgba_hex(rgba: Rgba) -> String {
    let [r, g, b, _] = rgba_bytes(rgba);

    format!("#{r:02x}{g:02x}{b:02x}")
}
