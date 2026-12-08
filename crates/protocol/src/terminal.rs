use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::id::{ChatId, TerminalId, TerminalProfileId, WorkspaceId};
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalPreferencesPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<TerminalProfile>>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_profile_id: Option<Option<TerminalProfileId>>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub font_family: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_height: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_position: Option<TerminalPromptPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_blocks: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_integration: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_as_meta: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_schemes: Option<Vec<TerminalColorScheme>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_scheme_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dark_scheme_id: Option<String>,
}

impl TerminalPreferences {
    pub fn apply_patch(&mut self, patch: TerminalPreferencesPatch) {
        if let Some(profiles) = patch.profiles {
            self.profiles = profiles;
        }

        if let Some(default_profile_id) = patch.default_profile_id {
            self.default_profile_id = default_profile_id;
        }

        if let Some(font_family) = patch.font_family {
            self.font_family = normalize_font_family_preference(font_family.as_deref());
        }

        if let Some(font_size) = patch.font_size {
            self.font_size = font_size.clamp(TERMINAL_FONT_SIZE_MIN, TERMINAL_FONT_SIZE_MAX);
        }

        if let Some(line_height) = patch.line_height {
            self.line_height = clamp_terminal_line_height(line_height);
        }

        if let Some(prompt_position) = patch.prompt_position {
            self.prompt_position = prompt_position;
        }

        if let Some(command_blocks) = patch.command_blocks {
            self.command_blocks = command_blocks;
        }

        if let Some(shell_integration) = patch.shell_integration {
            self.shell_integration = shell_integration;
        }

        if let Some(option_as_meta) = patch.option_as_meta {
            self.option_as_meta = option_as_meta;
        }

        if let Some(color_schemes) = patch.color_schemes {
            self.color_schemes = color_schemes;
        }

        if let Some(light_scheme_id) = patch.light_scheme_id {
            self.light_scheme_id = normalize_scheme_id_preference(&light_scheme_id);
        }

        if let Some(dark_scheme_id) = patch.dark_scheme_id {
            self.dark_scheme_id = normalize_scheme_id_preference(&dark_scheme_id);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TerminalPlacement {
    WorkspaceTab,
    ChatDrawer { chat_id: ChatId, open: bool },
}

impl TerminalPlacement {
    pub fn chat_id(&self) -> Option<&ChatId> {
        match self {
            Self::WorkspaceTab => None,
            Self::ChatDrawer { chat_id, .. } => Some(chat_id),
        }
    }

    pub fn is_drawer_open(&self) -> bool {
        match self {
            Self::WorkspaceTab => false,
            Self::ChatDrawer { open, .. } => *open,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalRecord {
    pub id: TerminalId,
    pub workspace_id: WorkspaceId,
    pub placement: TerminalPlacement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<TerminalProfileId>,
    pub cwd: String,
    pub shell: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    #[serde(default)]
    pub hibernated: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl TerminalRecord {
    pub fn display_title<'a>(&'a self, profile_name: Option<&'a str>) -> &'a str {
        if let Some(custom) = self
            .custom_title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return custom;
        }

        let osc_title = self.title.trim();

        if !osc_title.is_empty() {
            return osc_title;
        }

        if let Some(profile) = profile_name
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return profile;
        }

        let shell = self.shell.trim();

        if !shell.is_empty() {
            return shell;
        }

        "Terminal"
    }
}

pub fn clamp_terminal_font_size(value: f64) -> u8 {
    if !value.is_finite() {
        return TERMINAL_FONT_SIZE_DEFAULT;
    }

    (value.round() as i64).clamp(
        i64::from(TERMINAL_FONT_SIZE_MIN),
        i64::from(TERMINAL_FONT_SIZE_MAX),
    ) as u8
}

pub fn clamp_terminal_line_height(value: f32) -> f32 {
    if !value.is_finite() {
        return TERMINAL_LINE_HEIGHT_DEFAULT;
    }

    ((value * 10.0).round() / 10.0).clamp(TERMINAL_LINE_HEIGHT_MIN, TERMINAL_LINE_HEIGHT_MAX)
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

fn default_true() -> bool {
    true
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

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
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
            font_family: Some(Some("  JetBrains Mono; , 'Cascadia Mono' ".to_string())),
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
        assert_eq!(prefs.line_height, 1.4);
        assert_eq!(prefs.prompt_position, TerminalPromptPosition::Top);
        assert!(!prefs.command_blocks);
        assert!(!prefs.shell_integration);
        assert!(prefs.option_as_meta);
        assert_eq!(prefs.light_scheme_id, TERMINAL_COLOR_SCHEME_FOLLOW_APP);
        assert_eq!(prefs.dark_scheme_id, "builtin:dracula");
    }

    #[test]
    fn display_title_follows_priority_and_custom_title_truncates() {
        let mut record = TerminalRecord {
            id: TerminalId::from("term-1"),
            workspace_id: WorkspaceId::from("ws-1"),
            placement: TerminalPlacement::WorkspaceTab,
            profile_id: None,
            cwd: "/tmp".to_string(),
            shell: "zsh".to_string(),
            title: String::new(),
            custom_title: None,
            hibernated: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        assert_eq!(record.display_title(None), "zsh");
        assert_eq!(record.display_title(Some("PowerShell 7")), "PowerShell 7");

        record.title = "cargo test".to_string();

        assert_eq!(record.display_title(Some("PowerShell 7")), "cargo test");

        record.custom_title = Some("Build Shell".to_string());

        assert_eq!(record.display_title(Some("PowerShell 7")), "Build Shell");

        let long_title = "x".repeat(250);
        let normalized = normalize_terminal_custom_title(Some(&long_title)).unwrap();

        assert_eq!(normalized.chars().count(), TERMINAL_CUSTOM_TITLE_MAX_LEN);
        assert_eq!(normalize_terminal_custom_title(Some("   ")), None);
    }
}
