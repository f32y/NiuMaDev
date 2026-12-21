use std::sync::OnceLock;

use nmd_base::id::ThemeId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const DEFAULT_THEME_ID: &str = "default";

pub const RESERVED_THEME_IDS: &[&str] = &[
    "default",
    "ocean",
    "grove",
    "system",
    "light",
    "dark",
    "follow-theme",
];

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

struct BuiltinVariantSpec {
    bg_app: &'static str,
    bg_sidebar: &'static str,
    bg_panel: &'static str,
    fg_primary: &'static str,
    accent: &'static str,
    bg_elevated: &'static str,
    border_subtle: &'static str,
    border_strong: &'static str,
    fg_muted: &'static str,
    accent_fg: &'static str,
    ok: &'static str,
    warn: &'static str,
    danger: &'static str,
    shiki_theme: &'static str,
    code_bg: &'static str,
    add_bg: &'static str,
    add_gutter: &'static str,
    add_fg: &'static str,
    del_bg: &'static str,
    del_gutter: &'static str,
    del_fg: &'static str,
    title_bar_symbol: &'static str,
}

impl BuiltinVariantSpec {
    fn build(&self) -> ThemeVariantConfig {
        let s = |v: &str| Some(v.to_string());

        ThemeVariantConfig {
            colors: ThemeColorPalette {
                bg_app: self.bg_app.to_string(),
                bg_sidebar: self.bg_sidebar.to_string(),
                bg_panel: self.bg_panel.to_string(),
                fg_primary: self.fg_primary.to_string(),
                accent: self.accent.to_string(),
                bg_elevated: s(self.bg_elevated),
                border_subtle: s(self.border_subtle),
                border_strong: s(self.border_strong),
                fg_muted: s(self.fg_muted),
                accent_fg: s(self.accent_fg),
                accent_soft: None,
                ok: s(self.ok),
                warn: s(self.warn),
                danger: s(self.danger),
            },
            code: Some(ThemeCodeConfig {
                shiki_theme: s(self.shiki_theme),
                bg: s(self.code_bg),
            }),
            diff: Some(ThemeDiffConfig {
                add_bg: s(self.add_bg),
                add_gutter: s(self.add_gutter),
                add_fg: s(self.add_fg),
                del_bg: s(self.del_bg),
                del_gutter: s(self.del_gutter),
                del_fg: s(self.del_fg),
            }),
            chrome: Some(ThemeChromeConfig {
                window_bg: s(self.bg_app),
                title_bar_symbol: s(self.title_bar_symbol),
            }),
        }
    }
}

const BUILTIN_THEMES: &[(&str, &str, BuiltinVariantSpec, BuiltinVariantSpec)] = &[
    (
        "default",
        "Default",
        BuiltinVariantSpec {
            bg_app: "#f8f8f9",
            bg_sidebar: "#f8f8f9",
            bg_panel: "#ffffff",
            fg_primary: "#0a0a0c",
            accent: "#2f75c3",
            bg_elevated: "rgba(10, 10, 12, 0.06)",
            border_subtle: "rgba(10, 10, 12, 0.07)",
            border_strong: "rgba(10, 10, 12, 0.11)",
            fg_muted: "#71717a",
            accent_fg: "#ffffff",
            ok: "#16a34a",
            warn: "#d97706",
            danger: "#cb3d3d",
            shiki_theme: "github-light",
            code_bg: "#f6f6f7",
            add_bg: "rgba(22, 163, 74, 0.11)",
            add_gutter: "rgba(22, 163, 74, 0.18)",
            add_fg: "#15803d",
            del_bg: "rgba(203, 61, 61, 0.1)",
            del_gutter: "rgba(203, 61, 61, 0.17)",
            del_fg: "#b91c1c",
            title_bar_symbol: "#3f3f46",
        },
        BuiltinVariantSpec {
            bg_app: "#070708",
            bg_sidebar: "#070708",
            bg_panel: "#131317",
            fg_primary: "#ffffff",
            accent: "#2f71e3",
            bg_elevated: "rgba(255, 255, 255, 0.075)",
            border_subtle: "rgba(255, 255, 255, 0.08)",
            border_strong: "rgba(255, 255, 255, 0.13)",
            fg_muted: "#87888f",
            accent_fg: "#ffffff",
            ok: "#22c55e",
            warn: "#f59e0b",
            danger: "#de5555",
            shiki_theme: "github-dark",
            code_bg: "#101014",
            add_bg: "rgba(34, 197, 94, 0.13)",
            add_gutter: "rgba(34, 197, 94, 0.22)",
            add_fg: "#4ade80",
            del_bg: "rgba(222, 85, 85, 0.14)",
            del_gutter: "rgba(222, 85, 85, 0.24)",
            del_fg: "#f87171",
            title_bar_symbol: "#bcbdc6",
        },
    ),
    (
        "ocean",
        "Ocean",
        BuiltinVariantSpec {
            bg_app: "#f5f7f8",
            bg_sidebar: "#e4ecf2",
            bg_panel: "#f9fafb",
            fg_primary: "#1b2633",
            accent: "#2672af",
            bg_elevated: "#d8e4ee",
            border_subtle: "#cdd4dc",
            border_strong: "#b5c1ce",
            fg_muted: "#5f6f81",
            accent_fg: "#ffffff",
            ok: "#0f7a4f",
            warn: "#c26d0a",
            danger: "#c82838",
            shiki_theme: "vitesse-light",
            code_bg: "#edf2f7",
            add_bg: "rgba(16, 150, 96, 0.12)",
            add_gutter: "rgba(16, 150, 96, 0.2)",
            add_fg: "#0f7a4f",
            del_bg: "rgba(217, 56, 72, 0.11)",
            del_gutter: "rgba(217, 56, 72, 0.19)",
            del_fg: "#b91c34",
            title_bar_symbol: "#334155",
        },
        BuiltinVariantSpec {
            bg_app: "#17212b",
            bg_sidebar: "#101a25",
            bg_panel: "#1f2a34",
            fg_primary: "#f4f7fb",
            accent: "#70b9ee",
            bg_elevated: "#2c3a47",
            border_subtle: "#324352",
            border_strong: "#44596c",
            fg_muted: "#96a5b5",
            accent_fg: "#0b1926",
            ok: "#4ade80",
            warn: "#f59e0b",
            danger: "#f87171",
            shiki_theme: "nord",
            code_bg: "#121c26",
            add_bg: "rgba(56, 206, 146, 0.14)",
            add_gutter: "rgba(56, 206, 146, 0.22)",
            add_fg: "#5eead4",
            del_bg: "rgba(248, 113, 113, 0.15)",
            del_gutter: "rgba(248, 113, 113, 0.24)",
            del_fg: "#fca5a5",
            title_bar_symbol: "#cbd5e1",
        },
    ),
    (
        "grove",
        "Grove",
        BuiltinVariantSpec {
            bg_app: "#f3f7f4",
            bg_sidebar: "#e2ede7",
            bg_panel: "#f8fbf9",
            fg_primary: "#1a2822",
            accent: "#1b7d50",
            bg_elevated: "#d5e6dd",
            border_subtle: "#cbd5d1",
            border_strong: "#b5c3bd",
            fg_muted: "#5d6e66",
            accent_fg: "#ffffff",
            ok: "#15803d",
            warn: "#c26d0a",
            danger: "#c82838",
            shiki_theme: "everforest-light",
            code_bg: "#ebf2ee",
            add_bg: "rgba(13, 148, 136, 0.13)",
            add_gutter: "rgba(13, 148, 136, 0.21)",
            add_fg: "#0f766e",
            del_bg: "rgba(220, 56, 68, 0.11)",
            del_gutter: "rgba(220, 56, 68, 0.19)",
            del_fg: "#be123c",
            title_bar_symbol: "#2f453b",
        },
        BuiltinVariantSpec {
            bg_app: "#1b2821",
            bg_sidebar: "#132019",
            bg_panel: "#223029",
            fg_primary: "#f3f8f5",
            accent: "#69d69a",
            bg_elevated: "#2f4037",
            border_subtle: "#354d40",
            border_strong: "#466454",
            fg_muted: "#9db0a6",
            accent_fg: "#0a1f14",
            ok: "#4ade80",
            warn: "#f59e0b",
            danger: "#f87171",
            shiki_theme: "everforest-dark",
            code_bg: "#15231b",
            add_bg: "rgba(45, 212, 191, 0.15)",
            add_gutter: "rgba(45, 212, 191, 0.24)",
            add_fg: "#5eead4",
            del_bg: "rgba(244, 114, 114, 0.16)",
            del_gutter: "rgba(244, 114, 114, 0.25)",
            del_fg: "#fca5a5",
            title_bar_symbol: "#cbd5e1",
        },
    ),
];

pub fn builtin_themes() -> &'static [CustomThemeFile] {
    static BUILTIN_THEME_FILES: OnceLock<Vec<CustomThemeFile>> = OnceLock::new();

    BUILTIN_THEME_FILES
        .get_or_init(|| {
            BUILTIN_THEMES
                .iter()
                .map(|(id, name, light, dark)| CustomThemeFile {
                    version: 1,
                    id: ThemeId::from(*id),
                    name: (*name).to_string(),
                    author: Some("NiuMaDev".to_string()),
                    variants: ThemeVariants {
                        light: Some(light.build()),
                        dark: Some(dark.build()),
                    },
                })
                .collect()
        })
        .as_slice()
}
