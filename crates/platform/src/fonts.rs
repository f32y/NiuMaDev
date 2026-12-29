//! Lightweight targeted OS font-family presence probes.
//!
//! Checks a small fixed list of candidate font family names (e.g. startup UI/mono defaults
//! and Windows caption glyph fonts) without enumerating the full system font catalog.

#[cfg(target_os = "macos")]
use crate::macos::fonts::probe_installed_font_families as probe_platform_font_families;
#[cfg(target_os = "windows")]
use crate::windows::fonts::probe_installed_font_families as probe_platform_font_families;

/// Probes whether each font family name in `candidates` is installed on the host OS.
///
/// Returns `Some(flags)` with one boolean per candidate when the platform supports a fast
/// targeted lookup without enumerating all installed fonts (Windows via DirectWrite,
/// macOS via CoreText). Returns `None` on platforms without a fast native probe (e.g. Linux),
/// allowing callers to fall back to their text system's full catalog scan.
pub fn probe_installed_font_families(candidates: &[&str]) -> Option<Vec<bool>> {
    if candidates.is_empty() {
        return Some(Vec::new());
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        probe_platform_font_families(candidates)
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = candidates;
        None
    }
}
