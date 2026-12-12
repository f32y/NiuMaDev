use std::f64::consts::PI;

use gpui::{
    App, BoxShadow, Font, FontFallbacks, Global, Hsla, Rgba, SharedString, WindowAppearance, font,
    hsla, px,
};

const DEFAULT_CHAT_FONT_SIZE: f32 = 14.0;
const MIN_CHAT_FONT_SIZE: f32 = 10.0;
const MAX_CHAT_FONT_SIZE: f32 = 24.0;
const DEFAULT_TRANSCRIPT_FONT_SIZE: f32 = 14.0;
const DEFAULT_TERMINAL_FONT_SIZE: u8 = 13;
const MIN_TERMINAL_FONT_SIZE: u8 = 10;
const MAX_TERMINAL_FONT_SIZE: u8 = 24;
const DEFAULT_TERMINAL_LINE_HEIGHT: f32 = 1.0;
const MIN_TERMINAL_LINE_HEIGHT: f32 = 1.0;
const MAX_TERMINAL_LINE_HEIGHT: f32 = 2.0;

fn snap_half_point(value: f32, default: f32) -> f32 {
    if !value.is_finite() {
        return default;
    }

    ((value * 2.0).round() / 2.0).clamp(MIN_CHAT_FONT_SIZE, MAX_CHAT_FONT_SIZE)
}

/// Ordered platform default UI font candidates.
/// Windows prefers `Segoe UI Variable Text` (Win11) and falls back to `Segoe UI` (Win10).
/// macOS uses GPUI's `.SystemUIFont` alias for San Francisco dynamic optical sizing.
#[cfg(target_os = "windows")]
pub const DEFAULT_UI_FONT_CANDIDATES: &[&str] = &["Segoe UI Variable Text", "Segoe UI"];

#[cfg(target_os = "macos")]
pub const DEFAULT_UI_FONT_CANDIDATES: &[&str] = &[".SystemUIFont"];

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub const DEFAULT_UI_FONT_CANDIDATES: &[&str] = &[".SystemUIFont"];

/// Ordered platform default monospace font candidates.
#[cfg(target_os = "windows")]
pub const DEFAULT_MONO_FONT_CANDIDATES: &[&str] = &["Cascadia Mono", "Consolas"];

#[cfg(target_os = "macos")]
pub const DEFAULT_MONO_FONT_CANDIDATES: &[&str] = &["SF Mono", "Menlo"];

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub const DEFAULT_MONO_FONT_CANDIDATES: &[&str] =
    &["JetBrains Mono", "DejaVu Sans Mono", "Monospace"];

/// Ordered platform default CJK fallback fonts placed ahead of OS fallback tables.
/// On Windows with an `en-US` UI locale, DirectWrite defaults to Japanese `Yu Gothic UI`
/// and Traditional Chinese `Microsoft JhengHei UI` unless Simplified Chinese fonts lead.
#[cfg(target_os = "windows")]
pub const DEFAULT_FONT_FALLBACKS: &[&str] = &["Microsoft YaHei", "Microsoft YaHei UI"];

#[cfg(target_os = "macos")]
pub const DEFAULT_FONT_FALLBACKS: &[&str] = &["PingFang SC", "Hiragino Sans GB"];

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub const DEFAULT_FONT_FALLBACKS: &[&str] = &["Noto Sans CJK SC", "Noto Sans SC"];

/// Builds the platform default [`FontFallbacks`] chain.
pub fn default_font_fallbacks() -> FontFallbacks {
    FontFallbacks::from_fonts(
        DEFAULT_FONT_FALLBACKS
            .iter()
            .map(|&name| name.to_string())
            .collect(),
    )
}

/// Primary default UI font family for the current target OS.
pub const fn default_ui_font_family() -> &'static str {
    DEFAULT_UI_FONT_CANDIDATES[0]
}

/// Human-readable label for the platform default UI font shown in settings.
pub const fn default_ui_font_display_name() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "Segoe UI Variable Text"
    }

    #[cfg(target_os = "macos")]
    {
        "SF Pro"
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "System UI"
    }
}

/// Primary default monospace font family for the current target OS.
pub const fn default_mono_font_family() -> &'static str {
    DEFAULT_MONO_FONT_CANDIDATES[0]
}

/// Resolves the best available default UI font from installed system fonts.
pub fn resolve_default_ui_font_family(installed: &[String]) -> SharedString {
    resolve_candidate_font_family(DEFAULT_UI_FONT_CANDIDATES, installed)
}

/// Resolves the best available default monospace font from installed system fonts.
pub fn resolve_default_mono_font_family(installed: &[String]) -> SharedString {
    resolve_candidate_font_family(DEFAULT_MONO_FONT_CANDIDATES, installed)
}

/// Returns the user-facing display name for a resolved default UI font family.
pub fn ui_font_display_name(resolved: &str) -> SharedString {
    if resolved == ".SystemUIFont" {
        SharedString::new_static(default_ui_font_display_name())
    } else {
        SharedString::from(resolved.to_string())
    }
}

fn resolve_candidate_font_family(
    candidates: &[&'static str],
    installed: &[String],
) -> SharedString {
    for &candidate in candidates {
        if candidate.starts_with('.') {
            return SharedString::new_static(candidate);
        }

        if installed
            .iter()
            .any(|name| name.eq_ignore_ascii_case(candidate))
        {
            return SharedString::new_static(candidate);
        }
    }

    SharedString::new_static(candidates[0])
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ThemeContrast {
    #[default]
    Default,
    Strong,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DiffPalette {
    #[default]
    FollowTheme,
    GithubClassic,
    HighContrast,
    ColorblindSafe,
}

/// Optional CSS color overrides passed to [`Theme::from_spec`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ThemeColorSpec<'a> {
    pub bg_frame: Option<&'a str>,
    pub bg_canvas: Option<&'a str>,
    pub bg_control: Option<&'a str>,
    pub bg_code: Option<&'a str>,
    pub fg_primary: Option<&'a str>,
    pub fg_muted: Option<&'a str>,
    pub border_subtle: Option<&'a str>,
    pub border_strong: Option<&'a str>,
    pub accent: Option<&'a str>,
    pub accent_fg: Option<&'a str>,
    pub accent_soft: Option<&'a str>,
    pub ok: Option<&'a str>,
    pub warn: Option<&'a str>,
    pub danger: Option<&'a str>,
}

/// Optional CSS diff color overrides passed to [`Theme::from_spec`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ThemeDiffSpec<'a> {
    pub add_bg: Option<&'a str>,
    pub add_gutter: Option<&'a str>,
    pub add_fg: Option<&'a str>,
    pub del_bg: Option<&'a str>,
    pub del_gutter: Option<&'a str>,
    pub del_fg: Option<&'a str>,
}

/// Protocol-agnostic input bundle for resolving a complete design-system [`Theme`].
#[derive(Clone, Copy, Debug)]
pub struct ThemeSpec<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub mode: ThemeMode,
    pub contrast: ThemeContrast,
    pub colors: ThemeColorSpec<'a>,
    pub accent_override: Option<&'a str>,
    pub diff: Option<ThemeDiffSpec<'a>>,
    pub diff_palette: DiffPalette,
    pub code_theme: Option<&'a str>,
    pub motion: MotionConfig,
    pub typography: TypographyScale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionConfig {
    pub reduce_motion: bool,
    pub stream_fade_ms: u64,
}

impl MotionConfig {
    pub const fn new(reduce_motion: bool) -> Self {
        if reduce_motion {
            Self {
                reduce_motion: true,
                stream_fade_ms: 0,
            }
        } else {
            Self {
                reduce_motion: false,
                stream_fade_ms: 220,
            }
        }
    }
}

impl Default for MotionConfig {
    fn default() -> Self {
        Self::new(false)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TypographyScale {
    pub chat_font_size: f32,
    pub transcript_font_size: f32,
    pub code_font_size: f32,
    pub chat_line_height: f32,
    pub terminal_font_size: f32,
    pub terminal_line_height: f32,
}

impl TypographyScale {
    pub fn new(
        chat_font_size: f32,
        transcript_font_size: f32,
        terminal_font_size: u8,
        terminal_line_height: f32,
    ) -> Self {
        let chat = snap_half_point(chat_font_size, DEFAULT_CHAT_FONT_SIZE);
        let transcript = snap_half_point(transcript_font_size, DEFAULT_TRANSCRIPT_FONT_SIZE);
        let code = (chat - 1.0).max(MIN_CHAT_FONT_SIZE);

        let line_height = if chat <= 12.0 {
            1.55
        } else if chat <= 15.0 {
            1.65
        } else {
            1.72
        };

        let term_size = terminal_font_size.clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);

        let term_line =
            terminal_line_height.clamp(MIN_TERMINAL_LINE_HEIGHT, MAX_TERMINAL_LINE_HEIGHT);

        Self {
            chat_font_size: chat,
            transcript_font_size: transcript,
            code_font_size: code,
            chat_line_height: line_height,
            terminal_font_size: f32::from(term_size),
            terminal_line_height: term_line,
        }
    }
}

impl Default for TypographyScale {
    fn default() -> Self {
        Self::new(
            DEFAULT_CHAT_FONT_SIZE,
            DEFAULT_TRANSCRIPT_FONT_SIZE,
            DEFAULT_TERMINAL_FONT_SIZE,
            DEFAULT_TERMINAL_LINE_HEIGHT,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiffThemeColors {
    pub add_bg: Hsla,
    pub add_gutter: Hsla,
    pub add_fg: Hsla,
    pub del_bg: Hsla,
    pub del_gutter: Hsla,
    pub del_fg: Hsla,
}

/// Pre-resolved GPUI theme global. All CSS colors are parsed once on theme switch so
/// view `render()` methods perform zero string parsing or color blending.
#[derive(Clone, Debug)]
pub struct Theme {
    pub id: SharedString,
    pub name: String,
    pub appearance: ThemeMode,
    pub contrast: ThemeContrast,
    pub bg_frame: Hsla,
    pub bg_canvas: Hsla,
    pub bg_panel: Hsla,
    pub bg_popover: Hsla,
    pub bg_control: Hsla,
    pub bg_control_hover: Hsla,
    pub bg_control_active: Hsla,
    pub bg_code: Hsla,
    pub bg_inline_code: Hsla,
    pub border_subtle: Hsla,
    pub border_strong: Hsla,
    pub fg_primary: Hsla,
    pub fg_secondary: Hsla,
    pub fg_muted: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_soft: Hsla,
    pub accent_border: Hsla,
    pub accent_fg: Hsla,
    pub ok: Hsla,
    pub ok_soft: Hsla,
    pub warn: Hsla,
    pub warn_soft: Hsla,
    pub danger: Hsla,
    pub danger_soft: Hsla,
    pub scrollbar_thumb: Hsla,
    pub scrollbar_thumb_hover: Hsla,
    pub scrollbar_thumb_active: Hsla,
    pub backdrop_dialog: Hsla,
    pub backdrop_lightbox: Hsla,
    pub surface_specular_top: Hsla,
    pub surface_specular_top_focus: Hsla,
    pub surface_hairline: Hsla,
    pub button_bevel_top: Hsla,
    pub button_bevel_bottom: Hsla,
    pub shadow_card: Vec<BoxShadow>,
    pub shadow_glass: Vec<BoxShadow>,
    pub shadow_composer_card: Vec<BoxShadow>,
    pub shadow_composer_card_focus: Vec<BoxShadow>,
    pub shadow_send_button: Vec<BoxShadow>,
    pub shadow_chip: Vec<BoxShadow>,
    pub shadow_button: Vec<BoxShadow>,
    pub shadow_pill: Vec<BoxShadow>,
    pub shadow_popover: Vec<BoxShadow>,
    pub shadow_dialog: Vec<BoxShadow>,
    pub diff: DiffThemeColors,
    pub motion: MotionConfig,
    pub typography: TypographyScale,
    pub ui_font_family: SharedString,
    pub mono_font_family: SharedString,
    pub font_fallbacks: FontFallbacks,
    pub chat_font_family: Option<SharedString>,
    pub code_theme: Option<SharedString>,
}

impl Global for Theme {}

pub trait ActiveTheme {
    fn theme(&self) -> &Theme;
}

impl ActiveTheme for App {
    fn theme(&self) -> &Theme {
        self.global::<Theme>()
    }
}

impl Theme {
    pub fn init(cx: &mut App, appearance: WindowAppearance) {
        let resolved = if is_dark_window(appearance) {
            Self::default_dark()
        } else {
            Self::default_light()
        };

        cx.set_global(resolved);
    }

    pub fn default_light() -> Self {
        Self::default_for_mode(ThemeMode::Light)
    }

    pub fn default_dark() -> Self {
        Self::default_for_mode(ThemeMode::Dark)
    }

    fn default_for_mode(mode: ThemeMode) -> Self {
        let is_dark = mode == ThemeMode::Dark;

        Self::from_spec(ThemeSpec {
            id: "default",
            name: "Default",
            mode,
            contrast: ThemeContrast::Default,
            colors: ThemeColorSpec {
                bg_code: Some(if is_dark { "#101014" } else { "#f6f6f7" }),
                accent_fg: Some("#ffffff"),
                ..ThemeColorSpec::default()
            },
            accent_override: None,
            diff: Some(if is_dark {
                ThemeDiffSpec {
                    add_bg: Some("rgba(34, 197, 94, 0.13)"),
                    add_gutter: Some("rgba(34, 197, 94, 0.22)"),
                    add_fg: Some("#4ade80"),
                    del_bg: Some("rgba(222, 85, 85, 0.14)"),
                    del_gutter: Some("rgba(222, 85, 85, 0.24)"),
                    del_fg: Some("#f87171"),
                }
            } else {
                ThemeDiffSpec {
                    add_bg: Some("rgba(22, 163, 74, 0.11)"),
                    add_gutter: Some("rgba(22, 163, 74, 0.18)"),
                    add_fg: Some("#15803d"),
                    del_bg: Some("rgba(203, 61, 61, 0.1)"),
                    del_gutter: Some("rgba(203, 61, 61, 0.17)"),
                    del_fg: Some("#b91c1c"),
                }
            }),
            diff_palette: DiffPalette::FollowTheme,
            code_theme: Some(if is_dark {
                "github-dark"
            } else {
                "github-light"
            }),
            motion: MotionConfig::default(),
            typography: TypographyScale::default(),
        })
    }

    pub fn from_spec(spec: ThemeSpec<'_>) -> Self {
        let appearance = spec.mode;
        let contrast = spec.contrast;
        let is_dark = appearance == ThemeMode::Dark;

        let fallback_frame = if is_dark {
            hex_hsla(0x070708)
        } else {
            hex_hsla(0xf8f8f9)
        };

        let fallback_canvas = if is_dark {
            hex_hsla(0x131317)
        } else {
            hex_hsla(0xffffff)
        };

        let fallback_control = if is_dark {
            rgba_hsla(255, 255, 255, 0.075)
        } else {
            rgba_hsla(10, 10, 12, 0.06)
        };

        let fallback_fg = if is_dark {
            hex_hsla(0xffffff)
        } else {
            hex_hsla(0x0a0a0c)
        };

        let fallback_muted = if is_dark {
            hex_hsla(0x87888f)
        } else {
            hex_hsla(0x71717a)
        };

        let fallback_accent = if is_dark {
            hex_hsla(0x2f71e3)
        } else {
            hex_hsla(0x2f75c3)
        };

        let fallback_border = if is_dark {
            rgba_hsla(255, 255, 255, 0.08)
        } else {
            rgba_hsla(10, 10, 12, 0.07)
        };

        let fallback_border_strong = if is_dark {
            rgba_hsla(255, 255, 255, 0.13)
        } else {
            rgba_hsla(10, 10, 12, 0.11)
        };

        let fallback_ok = if is_dark {
            hex_hsla(0x22c55e)
        } else {
            hex_hsla(0x16a34a)
        };

        let fallback_warn = if is_dark {
            hex_hsla(0xf59e0b)
        } else {
            hex_hsla(0xd97706)
        };

        let fallback_danger = if is_dark {
            hex_hsla(0xde5555)
        } else {
            hex_hsla(0xcb3d3d)
        };

        let colors = spec.colors;

        let bg_frame = colors
            .bg_frame
            .and_then(parse_css_color)
            .unwrap_or(fallback_frame);

        let bg_canvas = colors
            .bg_canvas
            .and_then(parse_css_color)
            .unwrap_or(fallback_canvas);

        let bg_control = colors
            .bg_control
            .and_then(parse_css_color)
            .unwrap_or(fallback_control);

        let fg_primary = colors
            .fg_primary
            .and_then(parse_css_color)
            .unwrap_or(fallback_fg);

        let mut fg_muted = colors
            .fg_muted
            .and_then(parse_css_color)
            .unwrap_or(fallback_muted);

        let mut border_subtle = colors
            .border_subtle
            .and_then(parse_css_color)
            .unwrap_or(fallback_border);

        let mut border_strong = colors
            .border_strong
            .and_then(parse_css_color)
            .unwrap_or(fallback_border_strong);

        if contrast == ThemeContrast::Strong {
            border_subtle =
                blend_hsla(border_subtle, fg_primary, if is_dark { 0.12 } else { 0.08 });

            border_strong =
                blend_hsla(border_strong, fg_primary, if is_dark { 0.18 } else { 0.14 });

            fg_muted = blend_hsla(fg_muted, fg_primary, 0.22);
        }

        let fg_secondary = blend_hsla(fg_primary, fg_muted, 0.50);

        let bg_popover = if is_dark {
            blend_hsla(bg_canvas, hex_hsla(0xffffff), 0.05)
        } else {
            hex_hsla(0xffffff)
        };

        let accent = spec
            .accent_override
            .and_then(parse_css_color)
            .or_else(|| colors.accent.and_then(parse_css_color))
            .unwrap_or(fallback_accent);

        let accent_fg = if spec.accent_override.is_some() {
            contrast_foreground(accent)
        } else {
            colors
                .accent_fg
                .and_then(parse_css_color)
                .unwrap_or_else(|| contrast_foreground(accent))
        };

        let accent_soft = colors
            .accent_soft
            .and_then(parse_css_color)
            .unwrap_or_else(|| accent.opacity(if is_dark { 0.16 } else { 0.09 }));

        let accent_border = accent.opacity(if is_dark { 0.45 } else { 0.38 });

        let accent_hover = if is_dark {
            blend_hsla(accent, hex_hsla(0xffffff), 0.10)
        } else {
            blend_hsla(accent, hex_hsla(0x000000), 0.10)
        };

        let bg_control_hover =
            blend_hsla(bg_control, fg_primary, if is_dark { 0.06 } else { 0.04 });

        let bg_control_active = if is_dark {
            blend_hsla(bg_canvas, hex_hsla(0xffffff), 0.11)
        } else {
            hex_hsla(0xffffff)
        };

        let bg_code = colors
            .bg_code
            .and_then(parse_css_color)
            .unwrap_or_else(|| blend_hsla(bg_canvas, fg_primary, 0.04));

        let bg_inline_code = bg_control;

        let ok = colors.ok.and_then(parse_css_color).unwrap_or(fallback_ok);

        let warn = colors
            .warn
            .and_then(parse_css_color)
            .unwrap_or(fallback_warn);

        let danger = colors
            .danger
            .and_then(parse_css_color)
            .unwrap_or(fallback_danger);

        let scrollbar_thumb = fg_muted.opacity(if is_dark { 0.32 } else { 0.28 });
        let scrollbar_thumb_hover = fg_muted.opacity(if is_dark { 0.52 } else { 0.48 });
        let scrollbar_thumb_active = fg_muted.opacity(if is_dark { 0.72 } else { 0.68 });

        let backdrop_dialog = hsla(0.0, 0.0, 0.0, if is_dark { 0.52 } else { 0.28 });
        let backdrop_lightbox = hsla(0.0, 0.0, 0.0, 0.78);

        let surface_specular_top = if is_dark {
            rgba_hsla(255, 255, 255, 0.08)
        } else {
            rgba_hsla(255, 255, 255, 0.92)
        };

        let surface_specular_top_focus = if is_dark {
            rgba_hsla(255, 255, 255, 0.12)
        } else {
            rgba_hsla(255, 255, 255, 1.0)
        };

        let surface_hairline = if is_dark {
            rgba_hsla(
                255,
                255,
                255,
                if contrast == ThemeContrast::Strong {
                    0.16
                } else {
                    0.10
                },
            )
        } else {
            rgba_hsla(
                0,
                0,
                0,
                if contrast == ThemeContrast::Strong {
                    0.16
                } else {
                    0.10
                },
            )
        };

        let button_bevel_top = rgba_hsla(255, 255, 255, if is_dark { 0.28 } else { 0.32 });
        let button_bevel_bottom = rgba_hsla(0, 0, 0, if is_dark { 0.16 } else { 0.125 });

        let shadow_card = if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(2.0), hsla(0.0, 0.0, 0.0, 0.32)).blur_radius(px(10.0)),
                BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.22)).blur_radius(px(3.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(2.0), rgba_hsla(10, 10, 12, 0.055))
                    .blur_radius(px(10.0)),
                BoxShadow::new(px(0.0), px(1.0), rgba_hsla(10, 10, 12, 0.04)).blur_radius(px(2.0)),
            ]
        };

        let shadow_glass = if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(20.0), hsla(0.0, 0.0, 0.0, 0.375))
                    .blur_radius(px(44.0))
                    .spread_radius(px(-12.0)),
                BoxShadow::new(px(0.0), px(3.0), hsla(0.0, 0.0, 0.0, 0.275))
                    .blur_radius(px(10.0))
                    .spread_radius(px(-2.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(14.0), rgba_hsla(10, 10, 12, 0.06))
                    .blur_radius(px(34.0))
                    .spread_radius(px(-10.0)),
                BoxShadow::new(px(0.0), px(2.0), rgba_hsla(10, 10, 12, 0.025))
                    .blur_radius(px(6.0))
                    .spread_radius(px(-1.0)),
            ]
        };

        let shadow_composer_card = if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(2.0), hsla(0.0, 0.0, 0.0, 0.30))
                    .blur_radius(px(10.0))
                    .spread_radius(px(-2.0)),
                BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.20)).blur_radius(px(3.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(2.0), rgba_hsla(10, 10, 12, 0.055))
                    .blur_radius(px(8.0))
                    .spread_radius(px(-2.0)),
                BoxShadow::new(px(0.0), px(1.0), rgba_hsla(10, 10, 12, 0.035)).blur_radius(px(2.0)),
            ]
        };

        let shadow_composer_card_focus = if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(6.0), hsla(0.0, 0.0, 0.0, 0.45))
                    .blur_radius(px(16.0))
                    .spread_radius(px(-3.0)),
                BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.25)).blur_radius(px(4.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(4.0), rgba_hsla(10, 10, 12, 0.09))
                    .blur_radius(px(12.0))
                    .spread_radius(px(-2.0)),
                BoxShadow::new(px(0.0), px(1.0), rgba_hsla(10, 10, 12, 0.045)).blur_radius(px(3.0)),
            ]
        };

        let shadow_send_button = if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.38)).blur_radius(px(2.0)),
                BoxShadow::new(px(0.0), px(4.0), hsla(0.0, 0.0, 0.0, 0.35))
                    .blur_radius(px(12.0))
                    .spread_radius(px(-4.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(1.0), rgba_hsla(10, 10, 12, 0.08)).blur_radius(px(2.0)),
                BoxShadow::new(px(0.0), px(4.0), rgba_hsla(10, 10, 12, 0.07))
                    .blur_radius(px(10.0))
                    .spread_radius(px(-2.0)),
            ]
        };

        let shadow_chip = if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(4.0), hsla(0.0, 0.0, 0.0, 0.50))
                    .blur_radius(px(12.0))
                    .spread_radius(px(-4.0)),
                BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.30)).blur_radius(px(2.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(4.0), rgba_hsla(16, 24, 40, 0.16))
                    .blur_radius(px(12.0))
                    .spread_radius(px(-4.0)),
                BoxShadow::new(px(0.0), px(1.0), rgba_hsla(16, 24, 40, 0.06)).blur_radius(px(2.0)),
            ]
        };

        let shadow_button = if is_dark {
            vec![BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.28)).blur_radius(px(2.0))]
        } else {
            vec![BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.05)).blur_radius(px(2.0))]
        };

        let shadow_pill = if is_dark {
            vec![BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.35)).blur_radius(px(3.0))]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.06)).blur_radius(px(2.0)),
                BoxShadow::new(px(0.0), px(0.5), hsla(0.0, 0.0, 0.0, 0.04)).blur_radius(px(1.0)),
            ]
        };

        let shadow_popover = if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(12.0), hsla(0.0, 0.0, 0.0, 0.48))
                    .blur_radius(px(30.0))
                    .spread_radius(px(-6.0)),
                BoxShadow::new(px(0.0), px(3.0), hsla(0.0, 0.0, 0.0, 0.30)).blur_radius(px(8.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(10.0), rgba_hsla(10, 10, 12, 0.10))
                    .blur_radius(px(28.0))
                    .spread_radius(px(-6.0)),
                BoxShadow::new(px(0.0), px(2.0), rgba_hsla(10, 10, 12, 0.05)).blur_radius(px(6.0)),
            ]
        };

        let shadow_dialog = if is_dark {
            vec![
                BoxShadow::new(px(0.0), px(18.0), hsla(0.0, 0.0, 0.0, 0.56))
                    .blur_radius(px(44.0))
                    .spread_radius(px(-8.0)),
                BoxShadow::new(px(0.0), px(3.0), hsla(0.0, 0.0, 0.0, 0.34)).blur_radius(px(10.0)),
            ]
        } else {
            vec![
                BoxShadow::new(px(0.0), px(16.0), rgba_hsla(10, 10, 12, 0.16))
                    .blur_radius(px(40.0))
                    .spread_radius(px(-8.0)),
                BoxShadow::new(px(0.0), px(2.0), rgba_hsla(10, 10, 12, 0.06)).blur_radius(px(8.0)),
            ]
        };

        let diff = resolve_diff_colors(spec.diff, spec.diff_palette, appearance);

        Self {
            id: SharedString::from(spec.id.to_string()),
            name: spec.name.to_string(),
            appearance,
            contrast,
            bg_frame,
            bg_canvas,
            bg_panel: bg_canvas,
            bg_popover,
            bg_control,
            bg_control_hover,
            bg_control_active,
            bg_code,
            bg_inline_code,
            border_subtle,
            border_strong,
            fg_primary,
            fg_secondary,
            fg_muted,
            accent,
            accent_hover,
            accent_soft,
            accent_border,
            accent_fg,
            ok,
            ok_soft: ok.opacity(if is_dark { 0.16 } else { 0.11 }),
            warn,
            warn_soft: warn.opacity(if is_dark { 0.16 } else { 0.11 }),
            danger,
            danger_soft: danger.opacity(if is_dark { 0.16 } else { 0.11 }),
            scrollbar_thumb,
            scrollbar_thumb_hover,
            scrollbar_thumb_active,
            backdrop_dialog,
            backdrop_lightbox,
            surface_specular_top,
            surface_specular_top_focus,
            surface_hairline,
            button_bevel_top,
            button_bevel_bottom,
            shadow_card,
            shadow_glass,
            shadow_composer_card,
            shadow_composer_card_focus,
            shadow_send_button,
            shadow_chip,
            shadow_button,
            shadow_pill,
            shadow_popover,
            shadow_dialog,
            diff,
            motion: spec.motion,
            typography: spec.typography,
            ui_font_family: SharedString::new_static(default_ui_font_family()),
            mono_font_family: SharedString::new_static(default_mono_font_family()),
            font_fallbacks: default_font_fallbacks(),
            chat_font_family: None,
            code_theme: spec
                .code_theme
                .map(str::trim)
                .filter(|value| !value.is_empty() && *value != "follow-theme")
                .map(|value| SharedString::from(value.to_string())),
        }
    }

    pub fn with_typography(mut self, typography: TypographyScale) -> Self {
        self.typography = typography;

        self
    }

    pub fn with_default_font_families(
        mut self,
        ui_default: SharedString,
        mono_default: SharedString,
    ) -> Self {
        self.ui_font_family = ui_default;
        self.mono_font_family = mono_default;

        self
    }

    pub fn with_ui_font_family(mut self, family: Option<&str>) -> Self {
        if let Some(trimmed) = family.map(str::trim).filter(|value| !value.is_empty()) {
            self.ui_font_family = SharedString::from(trimmed.to_string());
        }

        self
    }

    pub fn with_mono_font_family(mut self, family: Option<&str>) -> Self {
        if let Some(trimmed) = family.map(str::trim).filter(|value| !value.is_empty()) {
            self.mono_font_family = SharedString::from(trimmed.to_string());
        }

        self
    }

    pub fn with_chat_font_family(mut self, family: Option<&str>) -> Self {
        self.chat_font_family = family
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| SharedString::from(value.to_string()));

        self
    }

    pub fn with_code_theme(mut self, code_theme: Option<&str>) -> Self {
        if let Some(trimmed) = code_theme
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != "follow-theme")
        {
            self.code_theme = Some(SharedString::from(trimmed.to_string()));
        }

        self
    }

    pub fn ui_font(&self) -> Font {
        let mut resolved = font(self.ui_font_family.clone());

        resolved.fallbacks = Some(self.font_fallbacks.clone());

        resolved
    }

    pub fn is_dark(&self) -> bool {
        self.appearance == ThemeMode::Dark
    }
}

pub fn is_dark_window(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

fn resolve_diff_colors(
    theme_diff: Option<ThemeDiffSpec<'_>>,
    preference: DiffPalette,
    appearance: ThemeMode,
) -> DiffThemeColors {
    let is_dark = appearance == ThemeMode::Dark;

    let classic = if is_dark {
        DiffThemeColors {
            add_bg: rgba_hsla(34, 197, 94, 0.13),
            add_gutter: rgba_hsla(34, 197, 94, 0.22),
            add_fg: hex_hsla(0x4ade80),
            del_bg: rgba_hsla(239, 68, 68, 0.14),
            del_gutter: rgba_hsla(239, 68, 68, 0.24),
            del_fg: hex_hsla(0xf87171),
        }
    } else {
        DiffThemeColors {
            add_bg: rgba_hsla(22, 163, 74, 0.11),
            add_gutter: rgba_hsla(22, 163, 74, 0.18),
            add_fg: hex_hsla(0x15803d),
            del_bg: rgba_hsla(220, 38, 38, 0.10),
            del_gutter: rgba_hsla(220, 38, 38, 0.17),
            del_fg: hex_hsla(0xb91c1c),
        }
    };

    match preference {
        DiffPalette::GithubClassic => classic,
        DiffPalette::HighContrast => {
            if is_dark {
                DiffThemeColors {
                    add_bg: rgba_hsla(34, 197, 94, 0.22),
                    add_gutter: rgba_hsla(34, 197, 94, 0.35),
                    add_fg: hex_hsla(0x86efac),
                    del_bg: rgba_hsla(239, 68, 68, 0.23),
                    del_gutter: rgba_hsla(239, 68, 68, 0.36),
                    del_fg: hex_hsla(0xfca5a5),
                }
            } else {
                DiffThemeColors {
                    add_bg: rgba_hsla(22, 163, 74, 0.19),
                    add_gutter: rgba_hsla(22, 163, 74, 0.30),
                    add_fg: hex_hsla(0x166534),
                    del_bg: rgba_hsla(220, 38, 38, 0.18),
                    del_gutter: rgba_hsla(220, 38, 38, 0.28),
                    del_fg: hex_hsla(0x991b1b),
                }
            }
        }
        DiffPalette::ColorblindSafe => {
            if is_dark {
                DiffThemeColors {
                    add_bg: rgba_hsla(59, 130, 246, 0.18),
                    add_gutter: rgba_hsla(59, 130, 246, 0.28),
                    add_fg: hex_hsla(0x60a5fa),
                    del_bg: rgba_hsla(249, 115, 22, 0.18),
                    del_gutter: rgba_hsla(249, 115, 22, 0.28),
                    del_fg: hex_hsla(0xfb923c),
                }
            } else {
                DiffThemeColors {
                    add_bg: rgba_hsla(37, 99, 235, 0.12),
                    add_gutter: rgba_hsla(37, 99, 235, 0.20),
                    add_fg: hex_hsla(0x1d4ed8),
                    del_bg: rgba_hsla(234, 88, 12, 0.12),
                    del_gutter: rgba_hsla(234, 88, 12, 0.20),
                    del_fg: hex_hsla(0xc2410c),
                }
            }
        }
        DiffPalette::FollowTheme => {
            let Some(diff) = theme_diff else {
                return classic;
            };

            DiffThemeColors {
                add_bg: diff
                    .add_bg
                    .and_then(parse_css_color)
                    .unwrap_or(classic.add_bg),
                add_gutter: diff
                    .add_gutter
                    .and_then(parse_css_color)
                    .unwrap_or(classic.add_gutter),
                add_fg: diff
                    .add_fg
                    .and_then(parse_css_color)
                    .unwrap_or(classic.add_fg),
                del_bg: diff
                    .del_bg
                    .and_then(parse_css_color)
                    .unwrap_or(classic.del_bg),
                del_gutter: diff
                    .del_gutter
                    .and_then(parse_css_color)
                    .unwrap_or(classic.del_gutter),
                del_fg: diff
                    .del_fg
                    .and_then(parse_css_color)
                    .unwrap_or(classic.del_fg),
            }
        }
    }
}

pub fn hex_hsla(hex: u32) -> Hsla {
    let r = ((hex >> 16) & 0xff) as f32 / 255.0;
    let g = ((hex >> 8) & 0xff) as f32 / 255.0;
    let b = (hex & 0xff) as f32 / 255.0;

    Rgba { r, g, b, a: 1.0 }.into()
}

pub fn rgba_hsla(r: u8, g: u8, b: u8, a: f32) -> Hsla {
    Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: a.clamp(0.0, 1.0),
    }
    .into()
}

pub fn blend_hsla(base: Hsla, overlay: Hsla, ratio: f32) -> Hsla {
    let t = ratio.clamp(0.0, 1.0);
    let base_rgba: Rgba = base.into();
    let over_rgba: Rgba = overlay.into();

    Rgba {
        r: base_rgba.r + (over_rgba.r - base_rgba.r) * t,
        g: base_rgba.g + (over_rgba.g - base_rgba.g) * t,
        b: base_rgba.b + (over_rgba.b - base_rgba.b) * t,
        a: base_rgba.a + (over_rgba.a - base_rgba.a) * t,
    }
    .into()
}

pub fn contrast_foreground(surface: Hsla) -> Hsla {
    let rgba: Rgba = surface.into();

    let linearize = |channel: f32| {
        if channel <= 0.03928 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    };

    let luminance =
        0.2126 * linearize(rgba.r) + 0.7152 * linearize(rgba.g) + 0.0722 * linearize(rgba.b);

    if luminance > 0.36 {
        hex_hsla(0x0a0a0c)
    } else {
        hex_hsla(0xffffff)
    }
}

pub fn parse_css_color(raw: &str) -> Option<Hsla> {
    let trimmed = raw.trim();

    if let Some(hex_body) = trimmed.strip_prefix('#') {
        return parse_hex_hsla(hex_body);
    }

    let (func, rest) = trimmed.split_once('(')?;
    let args = rest.strip_suffix(')')?.trim();

    match func.to_ascii_lowercase().as_str() {
        "rgb" | "rgba" => parse_rgb_hsla(args),
        "hsl" | "hsla" => parse_hsl_hsla(args),
        "oklch" => parse_oklch_hsla(args),
        _ => None,
    }
}

fn parse_hex_hsla(body: &str) -> Option<Hsla> {
    if !body.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }

    let parse_nibble = |index: usize| -> Option<u8> {
        let digit = u8::from_str_radix(&body[index..index + 1], 16).ok()?;

        Some((digit << 4) | digit)
    };

    let parse_pair = |index: usize| u8::from_str_radix(&body[index..index + 2], 16).ok();

    let (r, g, b, a) = match body.len() {
        3 => (parse_nibble(0)?, parse_nibble(1)?, parse_nibble(2)?, 255),
        4 => (
            parse_nibble(0)?,
            parse_nibble(1)?,
            parse_nibble(2)?,
            parse_nibble(3)?,
        ),
        6 => (parse_pair(0)?, parse_pair(2)?, parse_pair(4)?, 255),
        8 => (
            parse_pair(0)?,
            parse_pair(2)?,
            parse_pair(4)?,
            parse_pair(6)?,
        ),
        _ => return None,
    };

    Some(rgba_hsla(r, g, b, f32::from(a) / 255.0))
}

fn parse_alpha(token: &str) -> Option<f32> {
    if let Some(percent) = token.strip_suffix('%') {
        Some((percent.parse::<f32>().ok()? / 100.0).clamp(0.0, 1.0))
    } else {
        Some(token.parse::<f32>().ok()?.clamp(0.0, 1.0))
    }
}

fn parse_rgb_hsla(args: &str) -> Option<Hsla> {
    let parts: Vec<&str> = args
        .split(|ch: char| ch == ',' || ch == '/' || ch.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect();

    if parts.len() < 3 {
        return None;
    }

    let r = (parts[0].parse::<f32>().ok()?.clamp(0.0, 255.0)) / 255.0;
    let g = (parts[1].parse::<f32>().ok()?.clamp(0.0, 255.0)) / 255.0;
    let b = (parts[2].parse::<f32>().ok()?.clamp(0.0, 255.0)) / 255.0;

    let a = parts
        .get(3)
        .and_then(|token| parse_alpha(token))
        .unwrap_or(1.0);

    Some(Rgba { r, g, b, a }.into())
}

fn parse_hsl_hsla(args: &str) -> Option<Hsla> {
    let parts: Vec<&str> = args
        .split(|ch: char| ch == ',' || ch == '/' || ch.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect();

    if parts.len() < 3 {
        return None;
    }

    let raw_h = parts[0]
        .strip_suffix("deg")
        .or_else(|| parts[0].strip_suffix("DEG"))
        .unwrap_or(parts[0])
        .parse::<f32>()
        .ok()?;

    let h = ((raw_h % 360.0) + 360.0) % 360.0 / 360.0;

    let s = (parts[1]
        .strip_suffix('%')
        .unwrap_or(parts[1])
        .parse::<f32>()
        .ok()?
        / 100.0)
        .clamp(0.0, 1.0);

    let l = (parts[2]
        .strip_suffix('%')
        .unwrap_or(parts[2])
        .parse::<f32>()
        .ok()?
        / 100.0)
        .clamp(0.0, 1.0);

    let a = parts
        .get(3)
        .and_then(|token| parse_alpha(token))
        .unwrap_or(1.0);

    Some(hsla(h, s, l, a))
}

fn parse_oklch_hsla(args: &str) -> Option<Hsla> {
    let parts: Vec<&str> = args
        .split(|ch: char| ch == '/' || ch.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect();

    if parts.len() < 3 {
        return None;
    }

    let lightness = if let Some(percent) = parts[0].strip_suffix('%') {
        percent.parse::<f64>().ok()? / 100.0
    } else {
        parts[0].parse::<f64>().ok()?
    };

    let chroma = parts[1].parse::<f64>().ok()?;

    let hue = parts[2]
        .strip_suffix("deg")
        .or_else(|| parts[2].strip_suffix("DEG"))
        .unwrap_or(parts[2])
        .parse::<f64>()
        .ok()?;

    let alpha = parts
        .get(3)
        .and_then(|token| parse_alpha(token))
        .unwrap_or(1.0);

    let radians = hue * PI / 180.0;
    let axis_a = chroma * radians.cos();
    let axis_b = chroma * radians.sin();
    let l_root = lightness + 0.3963377774 * axis_a + 0.2158037573 * axis_b;
    let m_root = lightness - 0.1055613458 * axis_a - 0.0638541728 * axis_b;
    let s_root = lightness - 0.0894841775 * axis_a - 1.291485548 * axis_b;
    let l = l_root * l_root * l_root;
    let m = m_root * m_root * m_root;
    let s = s_root * s_root * s_root;

    let encode = |channel: f64| -> f32 {
        let clamped = channel.clamp(0.0, 1.0);

        let srgb = if clamped <= 0.0031308 {
            12.92 * clamped
        } else {
            1.055 * clamped.powf(1.0 / 2.4) - 0.055
        };

        srgb as f32
    };

    let r = encode(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s);
    let g = encode(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s);
    let b = encode(-0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s);

    Some(Rgba { r, g, b, a: alpha }.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_default_fonts_and_fallbacks_resolve_cleanly() {
        let theme = Theme::default_light();

        #[cfg(target_os = "windows")]
        {
            assert_eq!(default_ui_font_family(), "Segoe UI Variable Text");
            assert_eq!(default_mono_font_family(), "Cascadia Mono");
            assert_eq!(theme.ui_font_family.as_ref(), "Segoe UI Variable Text");
            assert_eq!(theme.mono_font_family.as_ref(), "Cascadia Mono");

            let win10_installed = vec!["Segoe UI".to_string(), "Consolas".to_string()];

            assert_eq!(
                resolve_default_ui_font_family(&win10_installed).as_ref(),
                "Segoe UI"
            );
            assert_eq!(
                resolve_default_mono_font_family(&win10_installed).as_ref(),
                "Consolas"
            );
        }

        #[cfg(target_os = "macos")]
        {
            assert_eq!(default_ui_font_family(), ".SystemUIFont");
            assert_eq!(default_mono_font_family(), "SF Mono");
            assert_eq!(ui_font_display_name(".SystemUIFont").as_ref(), "SF Pro");
        }

        let overridden = theme
            .with_ui_font_family(Some("  Inter  "))
            .with_mono_font_family(Some("  JetBrains Mono  "));

        assert_eq!(overridden.ui_font_family.as_ref(), "Inter");
        assert_eq!(overridden.mono_font_family.as_ref(), "JetBrains Mono");

        let blank_reset = overridden
            .with_ui_font_family(Some("   "))
            .with_mono_font_family(None);

        assert_eq!(blank_reset.ui_font_family.as_ref(), "Inter");
        assert_eq!(blank_reset.mono_font_family.as_ref(), "JetBrains Mono");

        let ui_font = blank_reset.ui_font();

        assert_eq!(ui_font.family.as_ref(), "Inter");
        assert_eq!(
            ui_font
                .fallbacks
                .as_ref()
                .map(|fallbacks| fallbacks.fallback_list()),
            Some(
                DEFAULT_FONT_FALLBACKS
                    .iter()
                    .map(|&name| name.to_string())
                    .collect::<Vec<_>>()
                    .as_slice()
            )
        );
    }
}
