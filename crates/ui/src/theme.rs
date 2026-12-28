use std::array;
use std::f64::consts::PI;

use gpui::{
    App, BoxShadow, Font, FontFallbacks, Global, Hsla, Rgba, SharedString, WindowAppearance, font,
    hsla, px,
};

const DEFAULT_BODY_FONT_SIZE: f32 = 14.0;
const MIN_BODY_FONT_SIZE: f32 = 10.0;
const MAX_BODY_FONT_SIZE: f32 = 24.0;
const DEFAULT_COMPACT_FONT_SIZE: f32 = 14.0;

#[cfg(target_os = "windows")]
mod platform_fonts {
    pub const UI: &[&str] = &["Segoe UI Variable Text", "Segoe UI"];
    pub const MONO: &[&str] = &["Cascadia Mono", "Consolas"];
    pub const FALLBACKS: &[&str] = &["Microsoft YaHei", "Microsoft YaHei UI"];
    pub const UI_DISPLAY: &str = "Segoe UI Variable Text";
}

#[cfg(target_os = "macos")]
mod platform_fonts {
    pub const UI: &[&str] = &[".SystemUIFont"];
    pub const MONO: &[&str] = &["SF Mono", "Menlo"];
    pub const FALLBACKS: &[&str] = &["PingFang SC", "Hiragino Sans GB"];
    pub const UI_DISPLAY: &str = "SF Pro";
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform_fonts {
    pub const UI: &[&str] = &[
        "Inter",
        "Noto Sans",
        "DejaVu Sans",
        "Liberation Sans",
        "sans-serif",
    ];

    pub const MONO: &[&str] = &["JetBrains Mono", "DejaVu Sans Mono", "Monospace"];
    pub const FALLBACKS: &[&str] = &["Noto Sans CJK SC", "Noto Sans SC"];
    pub const UI_DISPLAY: &str = "System UI";
}

pub const DEFAULT_UI_FONT_CANDIDATES: &[&str] = platform_fonts::UI;
pub const DEFAULT_MONO_FONT_CANDIDATES: &[&str] = platform_fonts::MONO;
pub const DEFAULT_FONT_FALLBACKS: &[&str] = platform_fonts::FALLBACKS;

pub fn default_font_fallbacks() -> FontFallbacks {
    FontFallbacks::from_fonts(
        DEFAULT_FONT_FALLBACKS
            .iter()
            .map(|&n| n.to_string())
            .collect(),
    )
}

pub const fn default_ui_font_family() -> &'static str {
    DEFAULT_UI_FONT_CANDIDATES[0]
}

pub const fn default_ui_font_display_name() -> &'static str {
    platform_fonts::UI_DISPLAY
}

pub const fn default_mono_font_family() -> &'static str {
    DEFAULT_MONO_FONT_CANDIDATES[0]
}

pub fn resolve_default_ui_font_family(installed: &[String]) -> SharedString {
    resolve_installed(DEFAULT_UI_FONT_CANDIDATES, installed)
}

pub fn resolve_default_ui_font_family_with(has_font: impl Fn(&str) -> bool) -> SharedString {
    resolve_candidate(DEFAULT_UI_FONT_CANDIDATES, has_font)
}

pub fn resolve_default_mono_font_family(installed: &[String]) -> SharedString {
    resolve_installed(DEFAULT_MONO_FONT_CANDIDATES, installed)
}

pub fn resolve_default_mono_font_family_with(has_font: impl Fn(&str) -> bool) -> SharedString {
    resolve_candidate(DEFAULT_MONO_FONT_CANDIDATES, has_font)
}

pub fn ui_font_display_name(resolved: &str) -> SharedString {
    if resolved == ".SystemUIFont" {
        SharedString::new_static(default_ui_font_display_name())
    } else {
        SharedString::from(resolved.to_string())
    }
}

fn resolve_installed(candidates: &[&'static str], installed: &[String]) -> SharedString {
    resolve_candidate(candidates, |c| {
        installed.iter().any(|n| n.eq_ignore_ascii_case(c))
    })
}

fn resolve_candidate(candidates: &[&'static str], has_font: impl Fn(&str) -> bool) -> SharedString {
    let chosen = candidates
        .iter()
        .copied()
        .find(|&c| c.starts_with('.') || has_font(c))
        .unwrap_or(candidates[0]);
    SharedString::new_static(chosen)
}

fn snap_half_point(value: f32, default: f32) -> f32 {
    if value.is_finite() {
        ((value * 2.0).round() / 2.0).clamp(MIN_BODY_FONT_SIZE, MAX_BODY_FONT_SIZE)
    } else {
        default
    }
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

/// Protocol-agnostic input bundle for resolving a complete design-system [`Theme`].
#[derive(Clone, Copy, Debug)]
pub struct ThemeSpec<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub mode: ThemeMode,
    pub contrast: ThemeContrast,
    pub colors: ThemeColorSpec<'a>,
    pub accent_override: Option<&'a str>,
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
        Self {
            reduce_motion,
            stream_fade_ms: if reduce_motion { 0 } else { 220 },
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
    pub body_font_size: f32,
    pub compact_font_size: f32,
    pub code_font_size: f32,
    pub body_line_height: f32,
}

impl TypographyScale {
    pub fn new(body_font_size: f32, compact_font_size: f32) -> Self {
        let body = snap_half_point(body_font_size, DEFAULT_BODY_FONT_SIZE);
        let compact = snap_half_point(compact_font_size, DEFAULT_COMPACT_FONT_SIZE);

        Self {
            body_font_size: body,
            compact_font_size: compact,
            code_font_size: (body - 1.0).max(MIN_BODY_FONT_SIZE),
            body_line_height: if body <= 12.0 {
                1.55
            } else if body <= 15.0 {
                1.65
            } else {
                1.72
            },
        }
    }
}

impl Default for TypographyScale {
    fn default() -> Self {
        Self::new(DEFAULT_BODY_FONT_SIZE, DEFAULT_COMPACT_FONT_SIZE)
    }
}

type ShadowLayer = (f32, f32, f32, f32);

const DARK_SHADOWS: [&[ShadowLayer]; 9] = [
    &[(2., 10., 0., 0.32), (1., 3., 0., 0.22)],
    &[(20., 44., -12., 0.375), (3., 10., -2., 0.275)],
    &[(2., 10., -2., 0.30), (1., 3., 0., 0.20)],
    &[(1., 2., 0., 0.38), (4., 12., -4., 0.35)],
    &[(4., 12., -4., 0.50), (1., 2., 0., 0.30)],
    &[(1., 2., 0., 0.28)],
    &[(1., 3., 0., 0.35)],
    &[(12., 30., -6., 0.48), (3., 8., 0., 0.30)],
    &[(18., 44., -8., 0.56), (3., 10., 0., 0.34)],
];

const LIGHT_SHADOWS: [&[ShadowLayer]; 9] = [
    &[(2., 10., 0., 0.055), (1., 2., 0., 0.04)],
    &[(14., 34., -10., 0.06), (2., 6., -1., 0.025)],
    &[(2., 8., -2., 0.055), (1., 2., 0., 0.035)],
    &[(1., 2., 0., 0.08), (4., 10., -2., 0.07)],
    &[(4., 12., -4., 0.16), (1., 2., 0., 0.06)],
    &[(1., 2., 0., 0.05)],
    &[(1., 2., 0., 0.06), (0.5, 1., 0., 0.04)],
    &[(10., 28., -6., 0.10), (2., 6., 0., 0.05)],
    &[(16., 40., -8., 0.16), (2., 8., 0., 0.06)],
];

fn build_theme_shadows(is_dark: bool, black: Hsla, ink: Hsla) -> [Vec<BoxShadow>; 9] {
    let table = if is_dark { DARK_SHADOWS } else { LIGHT_SHADOWS };

    let (surf, chip) = if is_dark {
        (black, black)
    } else {
        (ink, hex_hsla(0x101828))
    };

    let tints = [surf, surf, surf, surf, chip, black, black, surf, surf];

    array::from_fn(|i| {
        table[i]
            .iter()
            .map(|&(y, blur, spread, alpha)| {
                let s =
                    BoxShadow::new(px(0.0), px(y), tints[i].opacity(alpha)).blur_radius(px(blur));

                if spread != 0.0 {
                    s.spread_radius(px(spread))
                } else {
                    s
                }
            })
            .collect()
    })
}

fn trim_non_empty(value: Option<&str>) -> Option<SharedString> {
    value
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| SharedString::from(t.to_string()))
}

fn trim_code_theme(value: Option<&str>) -> Option<SharedString> {
    trim_non_empty(value).filter(|v| v.as_ref() != "follow-theme")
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
    pub sidebar_hover: Hsla,
    pub sidebar_selected: Hsla,
    pub sidebar_selected_border: Hsla,
    pub sidebar_action_hover: Hsla,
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
    pub toggle_thumb: Hsla,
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
    pub shadow_elevated_input: Vec<BoxShadow>,
    pub shadow_primary_cta: Vec<BoxShadow>,
    pub shadow_chip: Vec<BoxShadow>,
    pub shadow_button: Vec<BoxShadow>,
    pub shadow_pill: Vec<BoxShadow>,
    pub shadow_popover: Vec<BoxShadow>,
    pub shadow_dialog: Vec<BoxShadow>,
    pub motion: MotionConfig,
    pub typography: TypographyScale,
    pub ui_font_family: SharedString,
    pub mono_font_family: SharedString,
    pub font_fallbacks: FontFallbacks,
    pub prose_font_family: Option<SharedString>,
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
        cx.set_global(if is_dark_window(appearance) {
            Self::default_dark()
        } else {
            Self::default_light()
        });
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
        let is_dark = spec.mode == ThemeMode::Dark;
        let pick = |d: f32, l: f32| if is_dark { d } else { l };
        let white = hex_hsla(0xffffff);
        let black = hsla(0.0, 0.0, 0.0, 1.0);
        let ink = hex_hsla(0x0a0a0c);

        let parse_hex = |raw: Option<&str>, d: u32, l: u32| {
            raw.and_then(parse_css_color)
                .unwrap_or_else(|| hex_hsla(if is_dark { d } else { l }))
        };

        let parse_tint = |raw: Option<&str>, d: f32, l: f32| {
            raw.and_then(parse_css_color)
                .unwrap_or_else(|| (if is_dark { white } else { ink }).opacity(pick(d, l)))
        };

        let c = spec.colors;
        let bg_canvas = parse_hex(c.bg_canvas, 0x131317, 0xffffff);
        let bg_control = parse_tint(c.bg_control, 0.075, 0.06);
        let fg_primary = parse_hex(c.fg_primary, 0xffffff, 0x0a0a0c);
        let mut fg_muted = parse_hex(c.fg_muted, 0x87888f, 0x71717a);
        let mut border_subtle = parse_tint(c.border_subtle, 0.08, 0.07);
        let mut border_strong = parse_tint(c.border_strong, 0.13, 0.11);

        if spec.contrast == ThemeContrast::Strong {
            border_subtle = blend_hsla(border_subtle, fg_primary, pick(0.12, 0.08));
            border_strong = blend_hsla(border_strong, fg_primary, pick(0.18, 0.14));
            fg_muted = blend_hsla(fg_muted, fg_primary, 0.22);
        }

        let accent = spec
            .accent_override
            .and_then(parse_css_color)
            .or_else(|| c.accent.and_then(parse_css_color))
            .unwrap_or_else(|| hex_hsla(if is_dark { 0x2f71e3 } else { 0x2f75c3 }));

        let accent_fg = if spec.accent_override.is_some() {
            contrast_foreground(accent)
        } else {
            c.accent_fg
                .and_then(parse_css_color)
                .unwrap_or_else(|| contrast_foreground(accent))
        };

        let ok = parse_hex(c.ok, 0x22c55e, 0x16a34a);
        let warn = parse_hex(c.warn, 0xf59e0b, 0xd97706);
        let danger = parse_hex(c.danger, 0xde5555, 0xcb3d3d);
        let status_soft = pick(0.16, 0.11);

        let dark_surf = |a: f32| {
            if is_dark {
                blend_hsla(bg_canvas, white, a)
            } else {
                white
            }
        };

        let hairline_a = if spec.contrast == ThemeContrast::Strong {
            0.16
        } else {
            0.10
        };

        let [
            shadow_card,
            shadow_glass,
            shadow_elevated_input,
            shadow_primary_cta,
            shadow_chip,
            shadow_button,
            shadow_pill,
            shadow_popover,
            shadow_dialog,
        ] = build_theme_shadows(is_dark, black, ink);

        let bg_frame = parse_hex(c.bg_frame, 0x070708, 0xf8f8f9);

        let (sidebar_hover, sidebar_selected, sidebar_selected_border, sidebar_action_hover) =
            if is_dark {
                (
                    blend_hsla(bg_frame, white, 0.048),
                    blend_hsla(bg_frame, white, 0.085),
                    hsla(0.0, 0.0, 1.0, 0.065),
                    hsla(0.0, 0.0, 1.0, 0.10),
                )
            } else {
                (
                    blend_hsla(bg_frame, fg_primary, 0.042),
                    blend_hsla(bg_frame, fg_primary, 0.065),
                    fg_primary.opacity(0.055),
                    fg_primary.opacity(0.08),
                )
            };

        Self {
            id: SharedString::from(spec.id.to_string()),
            name: spec.name.to_string(),
            appearance: spec.mode,
            contrast: spec.contrast,
            bg_frame,
            bg_canvas,
            bg_panel: bg_canvas,
            bg_popover: dark_surf(0.05),
            bg_control,
            bg_control_hover: blend_hsla(bg_control, fg_primary, pick(0.06, 0.04)),
            bg_control_active: dark_surf(0.11),
            bg_code: c
                .bg_code
                .and_then(parse_css_color)
                .unwrap_or_else(|| blend_hsla(bg_canvas, fg_primary, 0.04)),
            bg_inline_code: bg_control,
            sidebar_hover,
            sidebar_selected,
            sidebar_selected_border,
            sidebar_action_hover,
            border_subtle,
            border_strong,
            fg_primary,
            fg_secondary: blend_hsla(fg_primary, fg_muted, 0.50),
            fg_muted,
            accent,
            accent_hover: blend_hsla(accent, if is_dark { white } else { black }, 0.10),
            accent_soft: c
                .accent_soft
                .and_then(parse_css_color)
                .unwrap_or_else(|| accent.opacity(pick(0.16, 0.09))),
            accent_border: accent.opacity(pick(0.45, 0.38)),
            accent_fg,
            ok,
            ok_soft: ok.opacity(status_soft),
            warn,
            warn_soft: warn.opacity(status_soft),
            danger,
            danger_soft: danger.opacity(status_soft),
            toggle_thumb: white,
            scrollbar_thumb: fg_muted.opacity(pick(0.32, 0.28)),
            scrollbar_thumb_hover: fg_muted.opacity(pick(0.52, 0.48)),
            scrollbar_thumb_active: fg_muted.opacity(pick(0.72, 0.68)),
            backdrop_dialog: black.opacity(pick(0.52, 0.28)),
            backdrop_lightbox: black.opacity(0.78),
            surface_specular_top: white.opacity(pick(0.08, 0.92)),
            surface_specular_top_focus: white.opacity(pick(0.12, 1.0)),
            surface_hairline: (if is_dark { white } else { black }).opacity(hairline_a),
            button_bevel_top: white.opacity(pick(0.28, 0.32)),
            button_bevel_bottom: black.opacity(pick(0.16, 0.125)),
            shadow_card,
            shadow_glass,
            shadow_elevated_input,
            shadow_primary_cta,
            shadow_chip,
            shadow_button,
            shadow_pill,
            shadow_popover,
            shadow_dialog,
            motion: spec.motion,
            typography: spec.typography,
            ui_font_family: SharedString::new_static(default_ui_font_family()),
            mono_font_family: SharedString::new_static(default_mono_font_family()),
            font_fallbacks: default_font_fallbacks(),
            prose_font_family: None,
            code_theme: trim_code_theme(spec.code_theme),
        }
    }

    define_setters!(@val with_typography(TypographyScale) => typography;);

    pub fn with_default_font_families(mut self, ui: SharedString, mono: SharedString) -> Self {
        self.ui_font_family = ui;
        self.mono_font_family = mono;
        self
    }

    pub fn with_ui_font_family(mut self, family: Option<&str>) -> Self {
        if let Some(trimmed) = trim_non_empty(family) {
            self.ui_font_family = trimmed;
        }

        self
    }

    pub fn with_mono_font_family(mut self, family: Option<&str>) -> Self {
        if let Some(trimmed) = trim_non_empty(family) {
            self.mono_font_family = trimmed;
        }

        self
    }

    pub fn with_prose_font_family(mut self, family: Option<&str>) -> Self {
        self.prose_font_family = trim_non_empty(family);
        self
    }

    pub fn with_code_theme(mut self, code_theme: Option<&str>) -> Self {
        if let Some(trimmed) = trim_code_theme(code_theme) {
            self.code_theme = Some(trimmed);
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

    pub fn elevated_surface(&self) -> Hsla {
        if self.is_dark() {
            self.bg_popover
        } else {
            self.bg_panel
        }
    }
}

pub fn is_dark_window(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

pub fn hex_hsla(hex: u32) -> Hsla {
    rgba_hsla(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
        1.0,
    )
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
    let (a, b): (Rgba, Rgba) = (base.into(), overlay.into());

    Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
    .into()
}

pub fn contrast_foreground(surface: Hsla) -> Hsla {
    let rgba: Rgba = surface.into();

    let lin = |c: f32| {
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };

    let lum = 0.2126 * lin(rgba.r) + 0.7152 * lin(rgba.g) + 0.0722 * lin(rgba.b);
    hex_hsla(if lum > 0.36 { 0x0a0a0c } else { 0xffffff })
}

pub fn parse_css_color(raw: &str) -> Option<Hsla> {
    let trimmed = raw.trim();

    if let Some(hex_body) = trimmed.strip_prefix('#') {
        return parse_hex_hsla(hex_body);
    }

    let (func, rest) = trimmed.split_once('(')?;
    let args = rest.strip_suffix(')')?.trim();
    let func = func.to_ascii_lowercase();
    let allow_comma = func != "oklch";

    let parts: Vec<&str> = args
        .split(|c: char| c == '/' || c.is_whitespace() || (allow_comma && c == ','))
        .filter(|p| !p.is_empty())
        .collect();

    if parts.len() < 3 {
        return None;
    }

    let alpha = parts
        .get(3)
        .and_then(|t| parse_unit_or_pct(t))
        .map_or(1.0, |v| (v as f32).clamp(0.0, 1.0));

    match func.as_str() {
        "rgb" | "rgba" => {
            let ch = |i: usize| Some(parts[i].parse::<f32>().ok()?.clamp(0.0, 255.0) / 255.0);

            Some(
                Rgba {
                    r: ch(0)?,
                    g: ch(1)?,
                    b: ch(2)?,
                    a: alpha,
                }
                .into(),
            )
        }
        "hsl" | "hsla" => {
            let raw_h = strip_deg(parts[0]).parse::<f32>().ok()?;

            let pct = |i: usize| {
                let s = parts[i].strip_suffix('%').unwrap_or(parts[i]);
                Some((s.parse::<f32>().ok()? / 100.0).clamp(0.0, 1.0))
            };

            Some(hsla(
                ((raw_h % 360.0) + 360.0) % 360.0 / 360.0,
                pct(1)?,
                pct(2)?,
                alpha,
            ))
        }
        "oklch" => parse_oklch(&parts, alpha),
        _ => None,
    }
}

fn parse_hex_hsla(body: &str) -> Option<Hsla> {
    if !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    let step = match body.len() {
        3 | 4 => 1,
        6 | 8 => 2,
        _ => return None,
    };

    let ch = |i: usize| -> Option<u8> {
        let v = u8::from_str_radix(&body[i * step..(i + 1) * step], 16).ok()?;
        Some(if step == 1 { (v << 4) | v } else { v })
    };

    let a = if body.len() == 4 || body.len() == 8 {
        ch(3)?
    } else {
        255
    };

    Some(rgba_hsla(ch(0)?, ch(1)?, ch(2)?, f32::from(a) / 255.0))
}

fn strip_deg(token: &str) -> &str {
    token
        .strip_suffix("deg")
        .or_else(|| token.strip_suffix("DEG"))
        .unwrap_or(token)
}

fn parse_unit_or_pct(token: &str) -> Option<f64> {
    match token.strip_suffix('%') {
        Some(pct) => Some(pct.parse::<f64>().ok()? / 100.0),
        None => token.parse::<f64>().ok(),
    }
}

fn parse_oklch(parts: &[&str], alpha: f32) -> Option<Hsla> {
    let lightness = parse_unit_or_pct(parts[0])?;
    let chroma = parts[1].parse::<f64>().ok()?;
    let radians = strip_deg(parts[2]).parse::<f64>().ok()? * PI / 180.0;
    let (a, b) = (chroma * radians.cos(), chroma * radians.sin());
    let l = (lightness + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (lightness - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (lightness - 0.0894841775 * a - 1.291485548 * b).powi(3);

    let enc = |ch: f64| -> f32 {
        let c = ch.clamp(0.0, 1.0);

        (if c <= 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }) as f32
    };

    Some(
        Rgba {
            r: enc(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s),
            g: enc(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s),
            b: enc(-0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s),
            a: alpha,
        }
        .into(),
    )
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
            let win10 = vec!["Segoe UI".to_string(), "Consolas".to_string()];
            assert_eq!(resolve_default_ui_font_family(&win10).as_ref(), "Segoe UI");
            assert_eq!(
                resolve_default_mono_font_family(&win10).as_ref(),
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
        let expected: Vec<String> = DEFAULT_FONT_FALLBACKS
            .iter()
            .map(|&n| n.to_string())
            .collect();
        assert_eq!(
            ui_font.fallbacks.as_ref().map(|f| f.fallback_list()),
            Some(expected.as_slice())
        );
    }

    #[test]
    fn default_light_and_dark_palettes_preserve_exact_tokens_and_shadows() {
        let (light, dark) = (Theme::default_light(), Theme::default_dark());
        assert_eq!(light.bg_frame, hex_hsla(0xf8f8f9));
        assert_eq!(light.bg_canvas, hex_hsla(0xffffff));
        assert_eq!(light.bg_control, rgba_hsla(10, 10, 12, 0.06));
        assert_eq!(light.accent, hex_hsla(0x2f75c3));
        assert_eq!(light.backdrop_dialog, hsla(0.0, 0.0, 0.0, 0.28));
        assert_eq!((light.shadow_pill.len(), light.shadow_dialog.len()), (2, 2));

        assert_eq!(dark.bg_frame, hex_hsla(0x070708));
        assert_eq!(dark.bg_canvas, hex_hsla(0x131317));
        assert_eq!(dark.bg_control, rgba_hsla(255, 255, 255, 0.075));
        assert_eq!(
            dark.bg_popover,
            blend_hsla(dark.bg_canvas, hex_hsla(0xffffff), 0.05)
        );
        assert_eq!(dark.accent, hex_hsla(0x2f71e3));
        assert_eq!(dark.backdrop_dialog, hsla(0.0, 0.0, 0.0, 0.52));
        assert_eq!((dark.shadow_pill.len(), dark.shadow_dialog.len()), (1, 2));
    }
}
