use std::f64::consts::PI;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::id::ThemeId;

pub const DEFAULT_THEME_ID: &str = "default";
pub const BUILTIN_THEME_IDS: &[&str] = &["default", "ocean", "grove"];

pub const RESERVED_THEME_IDS: &[&str] = &[
    "default",
    "ocean",
    "grove",
    "system",
    "light",
    "dark",
    "follow-theme",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeAppearance {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiffPalettePreference {
    #[default]
    FollowTheme,
    GithubClassic,
    HighContrast,
    ColorblindSafe,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeColorPalette {
    pub bg_app: String,
    pub bg_sidebar: String,
    pub bg_panel: String,
    pub fg_primary: String,
    pub accent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_elevated: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_subtle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border_strong: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg_muted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_fg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_soft: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub danger: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeCodeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shiki_theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeDiffConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_bg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_gutter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_fg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub del_bg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub del_gutter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub del_fg: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeChromeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_bar_symbol: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeVariantConfig {
    pub colors: ThemeColorPalette,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ThemeCodeConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<ThemeDiffConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chrome: Option<ThemeChromeConfig>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeVariants {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light: Option<ThemeVariantConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dark: Option<ThemeVariantConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomThemeFile {
    pub version: u8,
    pub id: ThemeId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub variants: ThemeVariants,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedDiffColors {
    pub add_bg: String,
    pub add_gutter: String,
    pub add_fg: String,
    pub del_bg: String,
    pub del_gutter: String,
    pub del_fg: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedThemeColors {
    pub bg_app: String,
    pub bg_sidebar: String,
    pub bg_panel: String,
    pub bg_elevated: String,
    pub border_subtle: String,
    pub border_strong: String,
    pub fg_primary: String,
    pub fg_muted: String,
    pub accent: String,
    pub accent_soft: String,
    pub accent_fg: String,
    pub ok: String,
    pub warn: String,
    pub danger: String,
    pub scrollbar_thumb: String,
    pub scrollbar_thumb_hover: String,
    pub scrollbar_thumb_active: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedThemeCode {
    pub shiki_theme: String,
    pub bg: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedThemeChrome {
    pub window_bg: String,
    pub title_bar_symbol: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColorTheme {
    pub id: ThemeId,
    pub name: String,
    pub appearance: ThemeAppearance,
    pub colors: ResolvedThemeColors,
    pub code: ResolvedThemeCode,
    pub diff: ResolvedDiffColors,
    pub chrome: ResolvedThemeChrome,
    pub cache_key: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccentPreset {
    pub id: &'static str,
    pub label: &'static str,
}

pub const ACCENT_PRESETS: &[AccentPreset] = &[
    AccentPreset {
        id: "#2f75c3",
        label: "Blue",
    },
    AccentPreset {
        id: "#10b981",
        label: "Emerald",
    },
    AccentPreset {
        id: "#8b5cf6",
        label: "Violet",
    },
    AccentPreset {
        id: "#f59e0b",
        label: "Amber",
    },
    AccentPreset {
        id: "#f43f5e",
        label: "Rose",
    },
    AccentPreset {
        id: "#06b6d4",
        label: "Cyan",
    },
];

pub fn is_valid_theme_id(id: &str) -> bool {
    let bytes = id.as_bytes();

    if bytes.is_empty() || bytes.len() > 48 {
        return false;
    }

    let first = bytes[0];

    if !matches!(first, b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }

    bytes[1..]
        .iter()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

pub fn is_reserved_theme_id(id: &str) -> bool {
    RESERVED_THEME_IDS.contains(&id)
}

pub fn is_valid_hex_color(value: &str) -> bool {
    let Some(body) = value.strip_prefix('#') else {
        return false;
    };

    body.len() == 6 && body.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn is_safe_css_color(raw: &str) -> bool {
    let trimmed = raw.trim();

    if trimmed.len() < 3 || trimmed.len() > 80 {
        return false;
    }

    if let Some(hex_body) = trimmed.strip_prefix('#') {
        return matches!(hex_body.len(), 3 | 4 | 6 | 8)
            && hex_body.bytes().all(|byte| byte.is_ascii_hexdigit());
    }

    let Some((func, rest)) = trimmed.split_once('(') else {
        return false;
    };

    let Some(args) = rest.strip_suffix(')') else {
        return false;
    };

    if args.is_empty() || args.len() > 64 {
        return false;
    }

    let func_lower = func.to_ascii_lowercase();

    if !matches!(
        func_lower.as_str(),
        "rgb" | "rgba" | "hsl" | "hsla" | "oklch"
    ) {
        return false;
    }

    args.bytes().all(|byte| {
        byte.is_ascii_digit()
            || byte.is_ascii_whitespace()
            || matches!(
                byte,
                b'.' | b'%' | b',' | b'/' | b'+' | b'-' | b'd' | b'e' | b'g' | b'D' | b'E' | b'G'
            )
    })
}

fn clamp_byte(value: f64) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

fn oklch_to_hex(lightness: f64, chroma: f64, hue: f64) -> String {
    let radians = hue * PI / 180.0;
    let axis_a = chroma * radians.cos();
    let axis_b = chroma * radians.sin();
    let l_root = lightness + 0.3963377774 * axis_a + 0.2158037573 * axis_b;
    let m_root = lightness - 0.1055613458 * axis_a - 0.0638541728 * axis_b;
    let s_root = lightness - 0.0894841775 * axis_a - 1.291485548 * axis_b;
    let l = l_root * l_root * l_root;
    let m = m_root * m_root * m_root;
    let s = s_root * s_root * s_root;

    let red_linear = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
    let green_linear = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
    let blue_linear = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s;

    let encode = |channel: f64| -> u8 {
        let clamped = channel.clamp(0.0, 1.0);

        let srgb = if clamped <= 0.0031308 {
            12.92 * clamped
        } else {
            1.055 * clamped.powf(1.0 / 2.4) - 0.055
        };

        clamp_byte(srgb * 255.0)
    };

    format!(
        "#{:02x}{:02x}{:02x}",
        encode(red_linear),
        encode(green_linear),
        encode(blue_linear)
    )
}

pub fn css_color_to_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim();

    if let Some(hex_body) = trimmed.strip_prefix('#')
        && hex_body.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return match hex_body.len() {
            6 => Some(format!("#{}", hex_body.to_ascii_lowercase())),
            8 => Some(format!("#{}", hex_body[..6].to_ascii_lowercase())),
            3 | 4 => {
                let mut chars = hex_body.chars();

                let red = chars.next()?.to_ascii_lowercase();
                let green = chars.next()?.to_ascii_lowercase();
                let blue = chars.next()?.to_ascii_lowercase();

                Some(format!("#{red}{red}{green}{green}{blue}{blue}"))
            }
            _ => None,
        };
    }

    let (func, rest) = trimmed.split_once('(')?;
    let args = rest.strip_suffix(')')?.trim();
    let func_lower = func.to_ascii_lowercase();

    if func_lower == "rgb" || func_lower == "rgba" {
        let mut parts = args
            .split(|ch: char| ch == ',' || ch == '/' || ch.is_whitespace())
            .filter(|part| !part.is_empty());

        let red: f64 = parts.next()?.parse().ok()?;
        let green: f64 = parts.next()?.parse().ok()?;
        let blue: f64 = parts.next()?.parse().ok()?;

        if red.is_finite() && green.is_finite() && blue.is_finite() {
            return Some(format!(
                "#{:02x}{:02x}{:02x}",
                clamp_byte(red),
                clamp_byte(green),
                clamp_byte(blue)
            ));
        }

        return None;
    }

    if func_lower == "oklch" {
        let mut parts = args
            .split(|ch: char| ch == '/' || ch.is_whitespace())
            .filter(|part| !part.is_empty());

        let raw_l = parts.next()?;

        let lightness = if let Some(percent) = raw_l.strip_suffix('%') {
            percent.parse::<f64>().ok()? / 100.0
        } else {
            raw_l.parse::<f64>().ok()?
        };

        let chroma: f64 = parts.next()?.parse().ok()?;
        let raw_h = parts.next()?;

        let hue: f64 = raw_h
            .strip_suffix("deg")
            .or_else(|| raw_h.strip_suffix("DEG"))
            .unwrap_or(raw_h)
            .parse()
            .ok()?;

        if lightness.is_finite() && chroma.is_finite() && hue.is_finite() {
            return Some(oklch_to_hex(lightness, chroma, hue));
        }
    }

    None
}

pub fn pick_contrast_foreground(color: &str) -> &'static str {
    let Some(hex) = css_color_to_hex(color) else {
        return "#ffffff";
    };

    let parse_byte = |range| u8::from_str_radix(&hex[range], 16).unwrap_or(0);

    let linearize = |byte: u8| {
        let channel = f64::from(byte) / 255.0;

        if channel <= 0.03928 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    };

    let red = linearize(parse_byte(1..3));
    let green = linearize(parse_byte(3..5));
    let blue = linearize(parse_byte(5..7));
    let luminance = 0.2126 * red + 0.7152 * green + 0.0722 * blue;

    if luminance > 0.36 {
        "#0f172a"
    } else {
        "#ffffff"
    }
}

fn slugify_theme_name(name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true;

    for ch in name.trim().chars() {
        let lower = ch.to_ascii_lowercase();

        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            slug.push(lower);

            last_dash = false;
        } else if !last_dash {
            slug.push('-');

            last_dash = true;
        }

        if slug.len() >= 48 {
            break;
        }
    }

    let trimmed = slug.trim_matches('-').to_string();

    if trimmed.is_empty() {
        "custom-theme".to_string()
    } else {
        trimmed
    }
}

fn validate_optional_css(color: Option<&str>, field: &str) -> Result<(), String> {
    if let Some(value) = color
        && !is_safe_css_color(value)
    {
        return Err(format!("Invalid CSS color for {field}"));
    }

    Ok(())
}

fn validate_variant_colors(variant: &ThemeVariantConfig, label: &str) -> Result<(), String> {
    let colors = &variant.colors;

    for (name, value) in [
        ("bgApp", Some(colors.bg_app.as_str())),
        ("bgSidebar", Some(colors.bg_sidebar.as_str())),
        ("bgPanel", Some(colors.bg_panel.as_str())),
        ("fgPrimary", Some(colors.fg_primary.as_str())),
        ("accent", Some(colors.accent.as_str())),
        ("bgElevated", colors.bg_elevated.as_deref()),
        ("borderSubtle", colors.border_subtle.as_deref()),
        ("borderStrong", colors.border_strong.as_deref()),
        ("fgMuted", colors.fg_muted.as_deref()),
        ("accentFg", colors.accent_fg.as_deref()),
        ("accentSoft", colors.accent_soft.as_deref()),
        ("ok", colors.ok.as_deref()),
        ("warn", colors.warn.as_deref()),
        ("danger", colors.danger.as_deref()),
    ] {
        validate_optional_css(value, &format!("{label}.colors.{name}"))?;
    }

    if let Some(code) = &variant.code {
        validate_optional_css(code.bg.as_deref(), &format!("{label}.code.bg"))?;
    }

    if let Some(diff) = &variant.diff {
        for (name, value) in [
            ("addBg", diff.add_bg.as_deref()),
            ("addGutter", diff.add_gutter.as_deref()),
            ("addFg", diff.add_fg.as_deref()),
            ("delBg", diff.del_bg.as_deref()),
            ("delGutter", diff.del_gutter.as_deref()),
            ("delFg", diff.del_fg.as_deref()),
        ] {
            validate_optional_css(value, &format!("{label}.diff.{name}"))?;
        }
    }

    if let Some(chrome) = &variant.chrome {
        if let Some(window_bg) = &chrome.window_bg
            && !is_valid_hex_color(window_bg)
        {
            return Err(format!("Invalid hex color for {label}.chrome.windowBg"));
        }

        if let Some(symbol) = &chrome.title_bar_symbol
            && !is_valid_hex_color(symbol)
        {
            return Err(format!(
                "Invalid hex color for {label}.chrome.titleBarSymbol"
            ));
        }
    }

    Ok(())
}

pub fn parse_theme_import_json(
    raw_json: &str,
    allow_builtin_ids: bool,
) -> Result<CustomThemeFile, String> {
    let cleaned = raw_json.trim_start_matches('\u{feff}').trim();

    if cleaned.is_empty() {
        return Err("Theme JSON is empty.".to_string());
    }

    let parsed: Value =
        serde_json::from_str(cleaned).map_err(|error| format!("Invalid JSON: {error}"))?;

    let Some(record) = parsed.as_object() else {
        return Err("Theme file must be a JSON object.".to_string());
    };

    let raw_name = record
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let raw_id = match record.get("id").and_then(Value::as_str).map(str::trim) {
        Some(value) if !value.is_empty() => value.to_ascii_lowercase(),
        _ if !raw_name.is_empty() => slugify_theme_name(&raw_name),
        _ => String::new(),
    };

    let mut normalized = Map::new();

    normalized.insert(
        "version".to_string(),
        record
            .get("version")
            .cloned()
            .unwrap_or_else(|| Value::from(1)),
    );

    normalized.insert("id".to_string(), Value::String(raw_id));
    normalized.insert("name".to_string(), Value::String(raw_name));

    if let Some(author) = record.get("author").and_then(Value::as_str).map(str::trim)
        && !author.is_empty()
    {
        normalized.insert("author".to_string(), Value::String(author.to_string()));
    }

    if let Some(variants) = record.get("variants") {
        normalized.insert("variants".to_string(), variants.clone());
    } else if let Some(appearance) = record.get("appearance").and_then(Value::as_str)
        && matches!(appearance, "light" | "dark")
    {
        let mut single = Map::new();

        if let Some(colors) = record.get("colors") {
            single.insert("colors".to_string(), colors.clone());
        }

        if let Some(code) = record.get("code") {
            single.insert("code".to_string(), code.clone());
        }

        if let Some(diff) = record.get("diff") {
            single.insert("diff".to_string(), diff.clone());
        }

        if let Some(chrome) = record.get("chrome") {
            single.insert("chrome".to_string(), chrome.clone());
        }

        let mut variants = Map::new();

        variants.insert(appearance.to_string(), Value::Object(single));
        normalized.insert("variants".to_string(), Value::Object(variants));
    } else {
        return Err(
            "Theme must specify either \"variants\" or a single-variant \"appearance\"."
                .to_string(),
        );
    }

    let theme: CustomThemeFile = serde_json::from_value(Value::Object(normalized))
        .map_err(|error| format!("Invalid theme configuration: {error}"))?;

    if theme.version != 1 {
        return Err(format!("Unsupported theme version: {}", theme.version));
    }

    if !is_valid_theme_id(theme.id.as_str()) {
        return Err(format!("Invalid theme id \"{}\".", theme.id));
    }

    if theme.name.trim().is_empty() || theme.name.chars().count() > 48 {
        return Err("Theme name must be 1 to 48 characters.".to_string());
    }

    if theme.variants.light.is_none() && theme.variants.dark.is_none() {
        return Err("Theme must define at least a light or dark variant.".to_string());
    }

    if !allow_builtin_ids && is_reserved_theme_id(theme.id.as_str()) {
        return Err(format!(
            "Theme ID \"{}\" is reserved. Choose a different id.",
            theme.id
        ));
    }

    if let Some(light) = &theme.variants.light {
        validate_variant_colors(light, "variants.light")?;
    }

    if let Some(dark) = &theme.variants.dark {
        validate_variant_colors(dark, "variants.dark")?;
    }

    Ok(theme)
}

pub fn builtin_themes() -> Vec<CustomThemeFile> {
    vec![default_theme_file(), ocean_theme_file(), grove_theme_file()]
}

fn default_theme_file() -> CustomThemeFile {
    CustomThemeFile {
        version: 1,
        id: ThemeId::from("default"),
        name: "Default".to_string(),
        author: Some("NiumaTerm".to_string()),
        variants: ThemeVariants {
            light: Some(ThemeVariantConfig {
                colors: ThemeColorPalette {
                    bg_app: "#f8f8f9".to_string(),
                    bg_sidebar: "#f8f8f9".to_string(),
                    bg_panel: "#ffffff".to_string(),
                    fg_primary: "#0a0a0c".to_string(),
                    accent: "#2f75c3".to_string(),
                    bg_elevated: Some("rgba(10, 10, 12, 0.06)".to_string()),
                    border_subtle: Some("rgba(10, 10, 12, 0.07)".to_string()),
                    border_strong: Some("rgba(10, 10, 12, 0.11)".to_string()),
                    fg_muted: Some("#71717a".to_string()),
                    accent_fg: Some("#ffffff".to_string()),
                    accent_soft: None,
                    ok: Some("#16a34a".to_string()),
                    warn: Some("#d97706".to_string()),
                    danger: Some("#cb3d3d".to_string()),
                },
                code: Some(ThemeCodeConfig {
                    shiki_theme: Some("github-light".to_string()),
                    bg: Some("#f6f6f7".to_string()),
                }),
                diff: Some(ThemeDiffConfig {
                    add_bg: Some("rgba(22, 163, 74, 0.11)".to_string()),
                    add_gutter: Some("rgba(22, 163, 74, 0.18)".to_string()),
                    add_fg: Some("#15803d".to_string()),
                    del_bg: Some("rgba(203, 61, 61, 0.1)".to_string()),
                    del_gutter: Some("rgba(203, 61, 61, 0.17)".to_string()),
                    del_fg: Some("#b91c1c".to_string()),
                }),
                chrome: Some(ThemeChromeConfig {
                    window_bg: Some("#f8f8f9".to_string()),
                    title_bar_symbol: Some("#3f3f46".to_string()),
                }),
            }),
            dark: Some(ThemeVariantConfig {
                colors: ThemeColorPalette {
                    bg_app: "#070708".to_string(),
                    bg_sidebar: "#070708".to_string(),
                    bg_panel: "#131317".to_string(),
                    fg_primary: "#ffffff".to_string(),
                    accent: "#2f71e3".to_string(),
                    bg_elevated: Some("rgba(255, 255, 255, 0.075)".to_string()),
                    border_subtle: Some("rgba(255, 255, 255, 0.08)".to_string()),
                    border_strong: Some("rgba(255, 255, 255, 0.13)".to_string()),
                    fg_muted: Some("#87888f".to_string()),
                    accent_fg: Some("#ffffff".to_string()),
                    accent_soft: None,
                    ok: Some("#22c55e".to_string()),
                    warn: Some("#f59e0b".to_string()),
                    danger: Some("#de5555".to_string()),
                },
                code: Some(ThemeCodeConfig {
                    shiki_theme: Some("github-dark".to_string()),
                    bg: Some("#101014".to_string()),
                }),
                diff: Some(ThemeDiffConfig {
                    add_bg: Some("rgba(34, 197, 94, 0.13)".to_string()),
                    add_gutter: Some("rgba(34, 197, 94, 0.22)".to_string()),
                    add_fg: Some("#4ade80".to_string()),
                    del_bg: Some("rgba(222, 85, 85, 0.14)".to_string()),
                    del_gutter: Some("rgba(222, 85, 85, 0.24)".to_string()),
                    del_fg: Some("#f87171".to_string()),
                }),
                chrome: Some(ThemeChromeConfig {
                    window_bg: Some("#070708".to_string()),
                    title_bar_symbol: Some("#bcbdc6".to_string()),
                }),
            }),
        },
    }
}

fn ocean_theme_file() -> CustomThemeFile {
    CustomThemeFile {
        version: 1,
        id: ThemeId::from("ocean"),
        name: "Ocean".to_string(),
        author: Some("NiumaTerm".to_string()),
        variants: ThemeVariants {
            light: Some(ThemeVariantConfig {
                colors: ThemeColorPalette {
                    bg_app: "#f5f7f8".to_string(),
                    bg_sidebar: "#e4ecf2".to_string(),
                    bg_panel: "#f9fafb".to_string(),
                    fg_primary: "#1b2633".to_string(),
                    accent: "#2672af".to_string(),
                    bg_elevated: Some("#d8e4ee".to_string()),
                    border_subtle: Some("#cdd4dc".to_string()),
                    border_strong: Some("#b5c1ce".to_string()),
                    fg_muted: Some("#5f6f81".to_string()),
                    accent_fg: Some("#ffffff".to_string()),
                    accent_soft: None,
                    ok: Some("#0f7a4f".to_string()),
                    warn: Some("#c26d0a".to_string()),
                    danger: Some("#c82838".to_string()),
                },
                code: Some(ThemeCodeConfig {
                    shiki_theme: Some("vitesse-light".to_string()),
                    bg: Some("#edf2f7".to_string()),
                }),
                diff: Some(ThemeDiffConfig {
                    add_bg: Some("rgba(16, 150, 96, 0.12)".to_string()),
                    add_gutter: Some("rgba(16, 150, 96, 0.2)".to_string()),
                    add_fg: Some("#0f7a4f".to_string()),
                    del_bg: Some("rgba(217, 56, 72, 0.11)".to_string()),
                    del_gutter: Some("rgba(217, 56, 72, 0.19)".to_string()),
                    del_fg: Some("#b91c34".to_string()),
                }),
                chrome: Some(ThemeChromeConfig {
                    window_bg: Some("#f5f7f8".to_string()),
                    title_bar_symbol: Some("#334155".to_string()),
                }),
            }),
            dark: Some(ThemeVariantConfig {
                colors: ThemeColorPalette {
                    bg_app: "#17212b".to_string(),
                    bg_sidebar: "#101a25".to_string(),
                    bg_panel: "#1f2a34".to_string(),
                    fg_primary: "#f4f7fb".to_string(),
                    accent: "#70b9ee".to_string(),
                    bg_elevated: Some("#2c3a47".to_string()),
                    border_subtle: Some("#324352".to_string()),
                    border_strong: Some("#44596c".to_string()),
                    fg_muted: Some("#96a5b5".to_string()),
                    accent_fg: Some("#0b1926".to_string()),
                    accent_soft: None,
                    ok: Some("#4ade80".to_string()),
                    warn: Some("#f59e0b".to_string()),
                    danger: Some("#f87171".to_string()),
                },
                code: Some(ThemeCodeConfig {
                    shiki_theme: Some("nord".to_string()),
                    bg: Some("#121c26".to_string()),
                }),
                diff: Some(ThemeDiffConfig {
                    add_bg: Some("rgba(56, 206, 146, 0.14)".to_string()),
                    add_gutter: Some("rgba(56, 206, 146, 0.22)".to_string()),
                    add_fg: Some("#5eead4".to_string()),
                    del_bg: Some("rgba(248, 113, 113, 0.15)".to_string()),
                    del_gutter: Some("rgba(248, 113, 113, 0.24)".to_string()),
                    del_fg: Some("#fca5a5".to_string()),
                }),
                chrome: Some(ThemeChromeConfig {
                    window_bg: Some("#17212b".to_string()),
                    title_bar_symbol: Some("#cbd5e1".to_string()),
                }),
            }),
        },
    }
}

fn grove_theme_file() -> CustomThemeFile {
    CustomThemeFile {
        version: 1,
        id: ThemeId::from("grove"),
        name: "Grove".to_string(),
        author: Some("NiumaTerm".to_string()),
        variants: ThemeVariants {
            light: Some(ThemeVariantConfig {
                colors: ThemeColorPalette {
                    bg_app: "#f3f7f4".to_string(),
                    bg_sidebar: "#e2ede7".to_string(),
                    bg_panel: "#f8fbf9".to_string(),
                    fg_primary: "#1a2822".to_string(),
                    accent: "#1b7d50".to_string(),
                    bg_elevated: Some("#d5e6dd".to_string()),
                    border_subtle: Some("#cbd5d1".to_string()),
                    border_strong: Some("#b5c3bd".to_string()),
                    fg_muted: Some("#5d6e66".to_string()),
                    accent_fg: Some("#ffffff".to_string()),
                    accent_soft: None,
                    ok: Some("#15803d".to_string()),
                    warn: Some("#c26d0a".to_string()),
                    danger: Some("#c82838".to_string()),
                },
                code: Some(ThemeCodeConfig {
                    shiki_theme: Some("everforest-light".to_string()),
                    bg: Some("#ebf2ee".to_string()),
                }),
                diff: Some(ThemeDiffConfig {
                    add_bg: Some("rgba(13, 148, 136, 0.13)".to_string()),
                    add_gutter: Some("rgba(13, 148, 136, 0.21)".to_string()),
                    add_fg: Some("#0f766e".to_string()),
                    del_bg: Some("rgba(220, 56, 68, 0.11)".to_string()),
                    del_gutter: Some("rgba(220, 56, 68, 0.19)".to_string()),
                    del_fg: Some("#be123c".to_string()),
                }),
                chrome: Some(ThemeChromeConfig {
                    window_bg: Some("#f3f7f4".to_string()),
                    title_bar_symbol: Some("#2f453b".to_string()),
                }),
            }),
            dark: Some(ThemeVariantConfig {
                colors: ThemeColorPalette {
                    bg_app: "#1b2821".to_string(),
                    bg_sidebar: "#132019".to_string(),
                    bg_panel: "#223029".to_string(),
                    fg_primary: "#f3f8f5".to_string(),
                    accent: "#69d69a".to_string(),
                    bg_elevated: Some("#2f4037".to_string()),
                    border_subtle: Some("#354d40".to_string()),
                    border_strong: Some("#466454".to_string()),
                    fg_muted: Some("#9db0a6".to_string()),
                    accent_fg: Some("#0a1f14".to_string()),
                    accent_soft: None,
                    ok: Some("#4ade80".to_string()),
                    warn: Some("#f59e0b".to_string()),
                    danger: Some("#f87171".to_string()),
                },
                code: Some(ThemeCodeConfig {
                    shiki_theme: Some("everforest-dark".to_string()),
                    bg: Some("#15231b".to_string()),
                }),
                diff: Some(ThemeDiffConfig {
                    add_bg: Some("rgba(45, 212, 191, 0.15)".to_string()),
                    add_gutter: Some("rgba(45, 212, 191, 0.24)".to_string()),
                    add_fg: Some("#5eead4".to_string()),
                    del_bg: Some("rgba(244, 114, 114, 0.16)".to_string()),
                    del_gutter: Some("rgba(244, 114, 114, 0.25)".to_string()),
                    del_fg: Some("#fca5a5".to_string()),
                }),
                chrome: Some(ThemeChromeConfig {
                    window_bg: Some("#1b2821".to_string()),
                    title_bar_symbol: Some("#cbd5e1".to_string()),
                }),
            }),
        },
    }
}
