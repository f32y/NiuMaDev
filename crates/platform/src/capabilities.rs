//! Compile-time platform capability table for UI layout, shell features, and default fonts.
//!
//! Centralizes target-specific desktop switches in `nmd_platform` so UI and app crates can branch
//! on `capabilities()` with plain `if` expressions and `const` lookups without repeating
//! `#[cfg(target_os = ...)]`.

/// Edge of the window where platform window controls sit when custom titlebar chrome is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowControlsSide {
    /// macOS traffic-light buttons on the top-left corner.
    Left,
    /// Windows caption buttons (Minimize / Maximize / Close) on the top-right corner.
    Right,
    /// System-managed native titlebar decorations (such as Linux desktop environments).
    System,
}

/// Platform default font candidates, fallbacks, and CSS stacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformFontConfig {
    /// Ordered default UI font family candidates.
    pub ui_candidates: &'static [&'static str],
    /// Ordered default monospace font family candidates.
    pub mono_candidates: &'static [&'static str],
    /// Default fallback font families appended for CJK and glyph coverage.
    pub fallbacks: &'static [&'static str],
    /// User-facing display label for the platform default UI font (for example `.SystemUIFont`).
    pub ui_display: &'static str,
    /// Comma-separated fallback prose font list for font pickers.
    pub fallback_prose_csv: &'static str,
    /// Ordered glyph font candidates for custom Windows caption controls.
    pub caption_candidates: &'static [&'static str],
    /// CSS font stack used when rasterizing Mermaid diagrams.
    pub mermaid_stack: &'static str,
}

/// Static desktop UI and OS integration capabilities for the active target platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformCapabilities {
    /// Whether the active target is Windows.
    pub is_windows: bool,
    /// Whether the active target is macOS.
    pub is_macos: bool,
    /// Whether the active target is iOS.
    pub is_ios: bool,
    /// Executable filename suffix (`".exe"` on Windows, `""` elsewhere).
    pub exe_suffix: &'static str,
    /// Side hosting window controls under custom titlebar chrome.
    pub window_controls_side: WindowControlsSide,
    /// Whether the target displays macOS traffic-light buttons inside a transparent titlebar.
    pub has_macos_traffic_lights: bool,
    /// Whether the target renders custom Windows caption controls (Minimize / Maximize / Close).
    pub has_windows_caption_controls: bool,
    /// Whether the main window uses transparent custom titlebar chrome with drag regions.
    pub uses_custom_titlebar_chrome: bool,
    /// Whether the OS supports File Explorer context-menu shell registration.
    pub supports_shell_context_menu: bool,
    /// Whether desktop notifications route through `nmd_platform::notifications` (`true` on
    /// Windows) instead of GPUI's built-in system notification APIs (`false` on macOS/Linux).
    pub uses_native_os_notifications: bool,
    /// Default platform font configuration.
    pub fonts: PlatformFontConfig,
}

#[cfg(target_os = "windows")]
const ACTIVE_CAPABILITIES: PlatformCapabilities = PlatformCapabilities {
    is_windows: true,
    is_macos: false,
    is_ios: false,
    exe_suffix: ".exe",
    window_controls_side: WindowControlsSide::Right,
    has_macos_traffic_lights: false,
    has_windows_caption_controls: true,
    uses_custom_titlebar_chrome: true,
    supports_shell_context_menu: true,
    uses_native_os_notifications: true,
    fonts: PlatformFontConfig {
        ui_candidates: &["Segoe UI Variable Text", "Segoe UI"],
        mono_candidates: &["Cascadia Mono", "Consolas"],
        fallbacks: &["Microsoft YaHei", "Microsoft YaHei UI"],
        ui_display: "Segoe UI Variable Text",
        fallback_prose_csv: "Segoe UI Variable Text,Segoe UI,Microsoft YaHei UI,Georgia,Cascadia Mono",
        caption_candidates: &["Segoe Fluent Icons", "Segoe MDL2 Assets"],
        mermaid_stack: r#""Segoe UI Variable Text", "Segoe UI", "Microsoft YaHei UI", "Microsoft YaHei", Inter, sans-serif"#,
    },
};

#[cfg(target_os = "macos")]
const ACTIVE_CAPABILITIES: PlatformCapabilities = PlatformCapabilities {
    is_windows: false,
    is_macos: true,
    is_ios: false,
    exe_suffix: "",
    window_controls_side: WindowControlsSide::Left,
    has_macos_traffic_lights: true,
    has_windows_caption_controls: false,
    uses_custom_titlebar_chrome: true,
    supports_shell_context_menu: false,
    uses_native_os_notifications: false,
    fonts: PlatformFontConfig {
        ui_candidates: &[".SystemUIFont"],
        mono_candidates: &["SF Mono", "Menlo"],
        fallbacks: &["PingFang SC", "Hiragino Sans GB"],
        ui_display: "SF Pro",
        fallback_prose_csv: "SF Pro Text,PingFang SC,Helvetica Neue,Georgia,Menlo",
        caption_candidates: &[],
        mermaid_stack: r#"-apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", "Hiragino Sans GB", Inter, sans-serif"#,
    },
};

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const ACTIVE_CAPABILITIES: PlatformCapabilities = PlatformCapabilities {
    is_windows: false,
    is_macos: false,
    is_ios: cfg!(target_os = "ios"),
    exe_suffix: "",
    window_controls_side: WindowControlsSide::System,
    has_macos_traffic_lights: false,
    has_windows_caption_controls: false,
    uses_custom_titlebar_chrome: false,
    supports_shell_context_menu: false,
    uses_native_os_notifications: false,
    fonts: PlatformFontConfig {
        ui_candidates: &[
            "Inter",
            "Noto Sans",
            "DejaVu Sans",
            "Liberation Sans",
            "sans-serif",
        ],
        mono_candidates: &["JetBrains Mono", "DejaVu Sans Mono", "Monospace"],
        fallbacks: &["Noto Sans CJK SC", "Noto Sans SC"],
        ui_display: "System UI",
        fallback_prose_csv: "Inter,Noto Sans,DejaVu Sans,Georgia,JetBrains Mono",
        caption_candidates: &[],
        mermaid_stack: r#"Inter, "Noto Sans CJK SC", "Noto Sans", "DejaVu Sans", sans-serif"#,
    },
};

/// Active target platform capabilities as a compile-time constant.
pub const CAPABILITIES: PlatformCapabilities = ACTIVE_CAPABILITIES;

/// Returns the compile-time [`PlatformCapabilities`] for the active build target.
#[inline]
pub const fn capabilities() -> PlatformCapabilities {
    CAPABILITIES
}

#[cfg(test)]
mod tests {
    use super::{WindowControlsSide, capabilities};

    #[test]
    fn capability_invariants_hold() {
        let caps = capabilities();

        assert!(!caps.fonts.ui_candidates.is_empty());
        assert!(!caps.fonts.mono_candidates.is_empty());
        assert!(!caps.fonts.fallbacks.is_empty());
        assert!(!caps.fonts.ui_display.is_empty());
        assert!(!caps.fonts.fallback_prose_csv.is_empty());
        assert!(!caps.fonts.mermaid_stack.is_empty());
        assert_eq!(
            caps.has_macos_traffic_lights,
            caps.window_controls_side == WindowControlsSide::Left
        );
        assert_eq!(
            caps.has_windows_caption_controls,
            caps.window_controls_side == WindowControlsSide::Right
        );
        assert_eq!(
            caps.uses_custom_titlebar_chrome,
            caps.has_macos_traffic_lights || caps.has_windows_caption_controls
        );
        assert_eq!(
            caps.has_windows_caption_controls,
            !caps.fonts.caption_candidates.is_empty()
        );
        assert_eq!(caps.is_windows, caps.exe_suffix == ".exe");
        assert_eq!(caps.is_macos, caps.has_macos_traffic_lights);
    }
}
