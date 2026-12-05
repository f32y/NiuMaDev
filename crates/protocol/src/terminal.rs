use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::id::{TerminalId, TerminalProfileId, WorkspaceId};
use crate::theme::ThemeAppearance;

pub const TERMINAL_COLOR_SCHEME_FOLLOW_APP: &str = "follow-app";
pub const DEFAULT_TERMINAL_PROMPT_POSITION: TerminalPromptPosition = TerminalPromptPosition::Bottom;
pub const DEFAULT_TERMINAL_COMMAND_BLOCKS: bool = true;
pub const DEFAULT_TERMINAL_SHELL_INTEGRATION: bool = true;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalRendererPreference {
    Webgpu,
    Webgl2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalPromptPosition {
    #[default]
    Bottom,
    Top,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedTerminalTab {
    pub id: TerminalId,
    pub workspace_id: WorkspaceId,
    pub profile_id: Option<TerminalProfileId>,
    pub cwd: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    pub shell: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hibernated: Option<bool>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedTerminalDrawer {
    pub id: TerminalId,
    pub workspace_id: WorkspaceId,
    pub profile_id: Option<TerminalProfileId>,
    pub cwd: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    pub shell: String,
    pub open: bool,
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
