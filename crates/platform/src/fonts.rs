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

#[cfg(test)]
mod tests {
    use super::probe_installed_font_families;

    #[test]
    fn empty_candidate_list_returns_empty_vec() {
        assert_eq!(probe_installed_font_families(&[]), Some(Vec::new()));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_directwrite_probe_finds_builtin_fonts_and_rejects_missing() {
        let flags = probe_installed_font_families(&[
            "Segoe UI",
            "Consolas",
            "Segoe Fluent Icons",
            "Segoe MDL2 Assets",
            "__NmdNonExistentFontFamily_99999__",
        ])
        .expect("Windows DirectWrite probe should succeed");

        assert!(flags[0]);
        assert!(flags[1]);
        assert!(
            flags[2] || flags[3],
            "Windows should report either Segoe Fluent Icons or Segoe MDL2 Assets"
        );
        assert!(!flags[4]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_coretext_probe_finds_builtin_fonts_and_rejects_missing() {
        let flags = probe_installed_font_families(&[
            ".SystemUIFont",
            "Menlo",
            "__NmdNonExistentFontFamily_99999__",
        ])
        .expect("macOS CoreText probe should succeed");

        assert_eq!(flags, vec![true, true, false]);
    }
}
