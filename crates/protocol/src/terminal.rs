use std::collections::BTreeMap;

use nmd_base::id::TerminalProfileId;
use nmd_base::utils::default_true;
use nmd_base::{FieldPatch, define_patch};
use serde::{Deserialize, Serialize};

use crate::state::normalize_font_family_preference;
use crate::theme::ThemeAppearance;

pub const TERMINAL_COLOR_SCHEME_FOLLOW_APP: &str = "follow-app";
pub const DEFAULT_TERMINAL_PROMPT_POSITION: TerminalPromptPosition = TerminalPromptPosition::Bottom;
pub const DEFAULT_TERMINAL_COMMAND_BLOCKS: bool = true;
pub const DEFAULT_TERMINAL_SHELL_INTEGRATION: bool = true;
pub const DEFAULT_TERMINAL_OPTION_AS_META: bool = false;

pub const TERMINAL_FONT_SIZE_MIN: u8 = 10;
pub const TERMINAL_FONT_SIZE_MAX: u8 = 24;
pub const TERMINAL_FONT_SIZE_DEFAULT: u8 = 13;

pub const TERMINAL_LINE_HEIGHT_MIN: f32 = 1.0;
pub const TERMINAL_LINE_HEIGHT_MAX: f32 = 2.0;
pub const TERMINAL_LINE_HEIGHT_DEFAULT: f32 = 1.0;
pub const TERMINAL_LINE_HEIGHT_STEP: f32 = 0.05;

pub const DEFAULT_TERMINAL_DRAWER_HEIGHT: u32 = 280;
pub const MIN_TERMINAL_DRAWER_HEIGHT: u32 = 140;
pub const MAX_TERMINAL_DRAWER_HEIGHT: u32 = 900;

pub const TERMINAL_CUSTOM_TITLE_MAX_LEN: usize = 200;
pub const TERMINAL_PROFILE_NAME_MAX_LEN: usize = 80;
pub const TERMINAL_SCHEME_NAME_MAX_LEN: usize = 80;

pub const TERMINAL_SCROLLBACK_DEFAULT_BYTES: usize = 4 * 1024 * 1024;
pub const TERMINAL_BLOCK_BUDGET_DEFAULT_BYTES: usize = 8 * 1024 * 1024;
pub const TERMINAL_KITTY_STORAGE_LIMIT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalProfileIcon {
    Terminal,
    Powershell,
    Cmd,
    Bash,
    Zsh,
    Fish,
    Wsl,
    Ssh,
    Custom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalProfileSource {
    Detected,
    Custom,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalProfile {
    pub id: TerminalProfileId,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub starting_directory: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub icon: TerminalProfileIcon,
    pub hidden: bool,
    pub source: TerminalProfileSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_scheme_id: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalPromptPosition {
    #[default]
    Bottom,
    Top,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalColorSchemeSource {
    Builtin,
    Custom,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalColorScheme {
    pub id: String,
    pub name: String,
    pub appearance: ThemeAppearance,
    pub source: TerminalColorSchemeSource,
    pub background: String,
    pub foreground: String,
    pub cursor_color: String,
    pub selection_background: String,
    pub black: String,
    pub red: String,
    pub green: String,
    pub yellow: String,
    pub blue: String,
    pub purple: String,
    pub cyan: String,
    pub white: String,
    pub bright_black: String,
    pub bright_red: String,
    pub bright_green: String,
    pub bright_yellow: String,
    pub bright_blue: String,
    pub bright_purple: String,
    pub bright_cyan: String,
    pub bright_white: String,
}

impl TerminalColorScheme {
    pub const ANSI_COLOR_KEYS: [&'static str; 16] = [
        "black",
        "red",
        "green",
        "yellow",
        "blue",
        "purple",
        "cyan",
        "white",
        "brightBlack",
        "brightRed",
        "brightGreen",
        "brightYellow",
        "brightBlue",
        "brightPurple",
        "brightCyan",
        "brightWhite",
    ];

    /// Returns the 16 ANSI colors in standard index order `0..16`.
    pub fn ansi_palette(&self) -> [&str; 16] {
        [
            &self.black,
            &self.red,
            &self.green,
            &self.yellow,
            &self.blue,
            &self.purple,
            &self.cyan,
            &self.white,
            &self.bright_black,
            &self.bright_red,
            &self.bright_green,
            &self.bright_yellow,
            &self.bright_blue,
            &self.bright_purple,
            &self.bright_cyan,
            &self.bright_white,
        ]
    }

    /// Constructs a `TerminalColorScheme` from metadata, base surface colors, and 16 ANSI colors.
    #[allow(clippy::too_many_arguments)]
    pub fn from_ansi_palette(
        id: String,
        name: String,
        appearance: ThemeAppearance,
        source: TerminalColorSchemeSource,
        background: String,
        foreground: String,
        cursor_color: String,
        selection_background: String,
        ansi: [String; 16],
    ) -> Self {
        let [
            black,
            red,
            green,
            yellow,
            blue,
            purple,
            cyan,
            white,
            bright_black,
            bright_red,
            bright_green,
            bright_yellow,
            bright_blue,
            bright_purple,
            bright_cyan,
            bright_white,
        ] = ansi;

        Self {
            id,
            name,
            appearance,
            source,
            background,
            foreground,
            cursor_color,
            selection_background,
            black,
            red,
            green,
            yellow,
            blue,
            purple,
            cyan,
            white,
            bright_black,
            bright_red,
            bright_green,
            bright_yellow,
            bright_blue,
            bright_purple,
            bright_cyan,
            bright_white,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalPreferences {
    #[serde(default)]
    pub profiles: Vec<TerminalProfile>,
    #[serde(default)]
    pub default_profile_id: Option<TerminalProfileId>,
    #[serde(default)]
    pub font_family: Option<String>,
    #[serde(default = "default_terminal_font_size")]
    pub font_size: u8,
    #[serde(default = "default_terminal_line_height")]
    pub line_height: f32,
    #[serde(default)]
    pub prompt_position: TerminalPromptPosition,
    #[serde(default = "default_true")]
    pub command_blocks: bool,
    #[serde(default = "default_true")]
    pub shell_integration: bool,
    #[serde(default)]
    pub option_as_meta: bool,
    #[serde(default)]
    pub color_schemes: Vec<TerminalColorScheme>,
    #[serde(default = "default_follow_app_scheme")]
    pub light_scheme_id: String,
    #[serde(default = "default_follow_app_scheme")]
    pub dark_scheme_id: String,
}

impl Default for TerminalPreferences {
    fn default() -> Self {
        Self {
            profiles: Vec::new(),
            default_profile_id: None,
            font_family: None,
            font_size: TERMINAL_FONT_SIZE_DEFAULT,
            line_height: TERMINAL_LINE_HEIGHT_DEFAULT,
            prompt_position: DEFAULT_TERMINAL_PROMPT_POSITION,
            command_blocks: DEFAULT_TERMINAL_COMMAND_BLOCKS,
            shell_integration: DEFAULT_TERMINAL_SHELL_INTEGRATION,
            option_as_meta: DEFAULT_TERMINAL_OPTION_AS_META,
            color_schemes: Vec::new(),
            light_scheme_id: TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string(),
            dark_scheme_id: TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string(),
        }
    }
}

define_patch! {
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct TerminalPreferencesPatch for TerminalPreferences {
        pub profiles: opt Vec<TerminalProfile>,
        pub default_profile_id: field TerminalProfileId,
        pub font_family: field String => |value: String| {
            normalize_font_family_preference(Some(value.as_str()))
        },
        pub font_size: opt u8 => |value: u8| {
            value.clamp(TERMINAL_FONT_SIZE_MIN, TERMINAL_FONT_SIZE_MAX)
        },
        pub line_height: opt f32 => clamp_terminal_line_height,
        pub prompt_position: opt TerminalPromptPosition,
        pub command_blocks: opt bool,
        pub shell_integration: opt bool,
        pub option_as_meta: opt bool,
        pub color_schemes: opt Vec<TerminalColorScheme>,
        pub light_scheme_id: opt String => |value: String| {
            normalize_scheme_id_preference(&value)
        },
        pub dark_scheme_id: opt String => |value: String| {
            normalize_scheme_id_preference(&value)
        },
    }
}

pub fn clamp_terminal_line_height(value: f32) -> f32 {
    if !value.is_finite() {
        return TERMINAL_LINE_HEIGHT_DEFAULT;
    }
    ((value * 20.0).round() / 20.0).clamp(TERMINAL_LINE_HEIGHT_MIN, TERMINAL_LINE_HEIGHT_MAX)
}

pub fn normalize_terminal_custom_title(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();

    if trimmed.is_empty() {
        return None;
    }

    Some(
        trimmed
            .chars()
            .take(TERMINAL_CUSTOM_TITLE_MAX_LEN)
            .collect(),
    )
}

pub fn normalize_hex_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    let hex_body = trimmed.strip_prefix('#').unwrap_or(trimmed);

    if !hex_body.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }

    match hex_body.len() {
        6 => Some(format!("#{}", hex_body.to_ascii_lowercase())),
        8 if trimmed.starts_with('#') => Some(format!("#{}", hex_body[..6].to_ascii_lowercase())),
        3 | 4 if trimmed.starts_with('#') => {
            let mut chars = hex_body.chars();
            let red = chars.next()?.to_ascii_lowercase();
            let green = chars.next()?.to_ascii_lowercase();
            let blue = chars.next()?.to_ascii_lowercase();
            Some(format!("#{red}{red}{green}{green}{blue}{blue}"))
        }
        _ => None,
    }
}

pub fn detect_terminal_scheme_appearance(background_hex: &str) -> ThemeAppearance {
    let Some(normalized) = normalize_hex_color(background_hex) else {
        return ThemeAppearance::Dark;
    };

    let parse_byte = |range| u8::from_str_radix(&normalized[range], 16).unwrap_or(0);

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

    if luminance > 0.35 {
        ThemeAppearance::Light
    } else {
        ThemeAppearance::Dark
    }
}

fn default_terminal_font_size() -> u8 {
    TERMINAL_FONT_SIZE_DEFAULT
}

fn default_terminal_line_height() -> f32 {
    TERMINAL_LINE_HEIGHT_DEFAULT
}

fn default_follow_app_scheme() -> String {
    TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string()
}

fn normalize_scheme_id_preference(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string()
    } else {
        trimmed.chars().take(120).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_patch_clamps_and_normalizes_terminal_fields() {
        let mut prefs = TerminalPreferences::default();
        assert_eq!(prefs.font_size, TERMINAL_FONT_SIZE_DEFAULT);
        assert_eq!(prefs.line_height, TERMINAL_LINE_HEIGHT_DEFAULT);
        assert_eq!(prefs.prompt_position, TerminalPromptPosition::Bottom);
        assert!(prefs.command_blocks);
        assert!(prefs.shell_integration);
        assert!(!prefs.option_as_meta);

        prefs.apply_patch(TerminalPreferencesPatch {
            font_family: FieldPatch::Set("  JetBrains Mono; , 'Cascadia Mono' ".to_string()),
            font_size: Some(40),
            line_height: Some(1.36),
            prompt_position: Some(TerminalPromptPosition::Top),
            command_blocks: Some(false),
            shell_integration: Some(false),
            option_as_meta: Some(true),
            light_scheme_id: Some("  ".to_string()),
            dark_scheme_id: Some("builtin:dracula".to_string()),
            ..TerminalPreferencesPatch::default()
        });

        assert_eq!(
            prefs.font_family.as_deref(),
            Some("JetBrains Mono, Cascadia Mono")
        );
        assert_eq!(prefs.font_size, TERMINAL_FONT_SIZE_MAX);
        assert_eq!(prefs.line_height, 1.35);
        assert_eq!(prefs.prompt_position, TerminalPromptPosition::Top);
        assert!(!prefs.command_blocks);
        assert!(!prefs.shell_integration);
        assert!(prefs.option_as_meta);
        assert_eq!(prefs.light_scheme_id, TERMINAL_COLOR_SCHEME_FOLLOW_APP);
        assert_eq!(prefs.dark_scheme_id, "builtin:dracula");
    }

    #[test]
    fn clamp_terminal_line_height_preserves_stepper_increments() {
        assert_eq!(
            clamp_terminal_line_height(1.10 - TERMINAL_LINE_HEIGHT_STEP),
            1.05
        );
        assert_eq!(
            clamp_terminal_line_height(1.05 + TERMINAL_LINE_HEIGHT_STEP),
            1.10
        );
        assert_eq!(
            clamp_terminal_line_height(f32::NAN),
            TERMINAL_LINE_HEIGHT_DEFAULT
        );
        assert_eq!(clamp_terminal_line_height(0.5), TERMINAL_LINE_HEIGHT_MIN);
        assert_eq!(clamp_terminal_line_height(3.0), TERMINAL_LINE_HEIGHT_MAX);
    }
}
