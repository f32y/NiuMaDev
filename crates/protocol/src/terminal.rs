use std::collections::BTreeMap;

use nmd_base::id::TerminalProfileId;
use nmd_base::utils::default_true;
use nmd_base::{FieldPatch, define_patch};
use serde::{Deserialize, Deserializer, Serialize};

use crate::json_de::{deserialize_with_map, take_req, take_req_string};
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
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

impl TerminalColorScheme {
    #[inline(never)]
    fn from_json_map(
        mut map: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Self, serde_json::Error> {
        let id = take_req_string(&mut map, "id")?;
        let name = take_req_string(&mut map, "name")?;
        let appearance = take_req(&mut map, "appearance")?;
        let source = take_req(&mut map, "source")?;
        let background = take_req_string(&mut map, "background")?;
        let foreground = take_req_string(&mut map, "foreground")?;
        let cursor_color = take_req_string(&mut map, "cursorColor")?;
        let selection_background = take_req_string(&mut map, "selectionBackground")?;

        let mut ansi_vec = Vec::with_capacity(Self::ANSI_COLOR_KEYS.len());

        for key in Self::ANSI_COLOR_KEYS {
            ansi_vec.push(take_req_string(&mut map, key)?);
        }

        let ansi: [String; 16] = ansi_vec
            .try_into()
            .expect("ANSI_COLOR_KEYS always has 16 entries");

        Ok(Self::from_ansi_palette(
            id,
            name,
            appearance,
            source,
            background,
            foreground,
            cursor_color,
            selection_background,
            ansi,
        ))
    }
}

impl<'de> Deserialize<'de> for TerminalColorScheme {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_map(deserializer, Self::from_json_map)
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

pub fn truncate_terminal_profile_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .take(TERMINAL_PROFILE_NAME_MAX_LEN)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalProfileValidationError {
    EmptyName,
    EmptyCommand,
}

#[allow(clippy::too_many_arguments)]
pub fn validate_terminal_profile_fields<'a>(
    id: &TerminalProfileId,
    source: TerminalProfileSource,
    name: &str,
    command: &str,
    args: Vec<String>,
    cwd: &str,
    icon: TerminalProfileIcon,
    color_scheme_id: Option<String>,
    hidden: bool,
    env_pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<TerminalProfile, TerminalProfileValidationError> {
    let raw_name = name.trim();

    if raw_name.is_empty() {
        return Err(TerminalProfileValidationError::EmptyName);
    }

    let raw_command = command.trim();

    if raw_command.is_empty() {
        return Err(TerminalProfileValidationError::EmptyCommand);
    }

    let raw_cwd = cwd.trim();
    let mut env = BTreeMap::new();

    for (key, value) in env_pairs {
        let key = key.trim();
        if !key.is_empty() {
            env.insert(key.to_string(), value.to_string());
        }
    }

    Ok(TerminalProfile {
        id: id.clone(),
        name: truncate_terminal_profile_name(raw_name),
        command: raw_command.to_string(),
        args,
        starting_directory: (!raw_cwd.is_empty()).then(|| raw_cwd.to_string()),
        env,
        icon,
        hidden,
        source,
        color_scheme_id,
    })
}

pub fn upsert_terminal_profile(
    prefs: &TerminalPreferences,
    profile: TerminalProfile,
) -> TerminalPreferencesPatch {
    let mut profiles = prefs.profiles.clone();

    if let Some(slot) = profiles
        .iter_mut()
        .find(|existing| existing.id == profile.id)
    {
        *slot = profile;
    } else {
        profiles.push(profile);
    }

    TerminalPreferencesPatch {
        profiles: Some(profiles),
        ..TerminalPreferencesPatch::default()
    }
}

pub fn delete_terminal_profile(
    prefs: &TerminalPreferences,
    profile_id: &TerminalProfileId,
) -> Option<TerminalPreferencesPatch> {
    let mut profiles = prefs.profiles.clone();
    let before = profiles.len();
    profiles.retain(|p| &p.id != profile_id);
    let clearing_default = prefs.default_profile_id.as_ref() == Some(profile_id);

    if profiles.len() == before && !clearing_default {
        return None;
    }

    Some(TerminalPreferencesPatch {
        profiles: (profiles.len() != before).then_some(profiles),
        default_profile_id: FieldPatch::clear_if(clearing_default),
        ..TerminalPreferencesPatch::default()
    })
}

pub fn duplicate_terminal_profile(
    prefs: &TerminalPreferences,
    source: &TerminalProfile,
    new_id: TerminalProfileId,
) -> (TerminalProfile, TerminalPreferencesPatch) {
    let mut cloned = source.clone();
    cloned.id = new_id;
    cloned.source = TerminalProfileSource::Custom;
    cloned.name = truncate_terminal_profile_name(&format!("{} (Copy)", cloned.name));
    let patch = upsert_terminal_profile(prefs, cloned.clone());
    (cloned, patch)
}

pub fn reset_detected_terminal_profile(
    prefs: &TerminalPreferences,
    profile_id: &TerminalProfileId,
) -> Option<TerminalPreferencesPatch> {
    let mut profiles = prefs.profiles.clone();
    let before = profiles.len();
    profiles.retain(|p| &p.id != profile_id);

    (profiles.len() != before).then_some(TerminalPreferencesPatch {
        profiles: Some(profiles),
        ..TerminalPreferencesPatch::default()
    })
}

pub fn upsert_terminal_color_scheme(
    prefs: &TerminalPreferences,
    scheme: TerminalColorScheme,
    activate_if_new: bool,
) -> TerminalPreferencesPatch {
    let mut schemes = prefs.color_schemes.clone();

    let existed = if let Some(slot) = schemes.iter_mut().find(|existing| existing.id == scheme.id) {
        *slot = scheme.clone();
        true
    } else {
        schemes.push(scheme.clone());
        false
    };

    let (light_scheme_id, dark_scheme_id) = if activate_if_new && !existed {
        match scheme.appearance {
            ThemeAppearance::Light => (Some(scheme.id), None),
            ThemeAppearance::Dark => (None, Some(scheme.id)),
        }
    } else {
        (None, None)
    };

    TerminalPreferencesPatch {
        color_schemes: Some(schemes),
        light_scheme_id,
        dark_scheme_id,
        ..TerminalPreferencesPatch::default()
    }
}

pub fn import_terminal_color_schemes(
    prefs: &TerminalPreferences,
    imported: Vec<TerminalColorScheme>,
) -> TerminalPreferencesPatch {
    let mut schemes = prefs.color_schemes.clone();
    let mut last_light = None;
    let mut last_dark = None;

    for scheme in imported {
        match scheme.appearance {
            ThemeAppearance::Light => last_light = Some(scheme.id.clone()),
            ThemeAppearance::Dark => last_dark = Some(scheme.id.clone()),
        }

        if let Some(slot) = schemes.iter_mut().find(|existing| existing.id == scheme.id) {
            *slot = scheme;
        } else {
            schemes.push(scheme);
        }
    }

    TerminalPreferencesPatch {
        color_schemes: Some(schemes),
        light_scheme_id: last_light,
        dark_scheme_id: last_dark,
        ..TerminalPreferencesPatch::default()
    }
}

pub fn delete_terminal_color_scheme(
    prefs: &TerminalPreferences,
    scheme_id: &str,
) -> Option<TerminalPreferencesPatch> {
    let mut schemes = prefs.color_schemes.clone();
    let before = schemes.len();
    schemes.retain(|scheme| scheme.id != scheme_id);

    let light_scheme_id =
        (prefs.light_scheme_id == scheme_id).then(|| TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string());
    let dark_scheme_id =
        (prefs.dark_scheme_id == scheme_id).then(|| TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string());

    let mut profiles = prefs.profiles.clone();
    let mut profiles_changed = false;

    for profile in &mut profiles {
        if profile.color_scheme_id.as_deref() == Some(scheme_id) {
            profile.color_scheme_id = None;
            profiles_changed = true;
        }
    }

    if schemes.len() == before
        && light_scheme_id.is_none()
        && dark_scheme_id.is_none()
        && !profiles_changed
    {
        return None;
    }

    Some(TerminalPreferencesPatch {
        color_schemes: Some(schemes),
        light_scheme_id,
        dark_scheme_id,
        profiles: profiles_changed.then_some(profiles),
        ..TerminalPreferencesPatch::default()
    })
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

    fn sample_scheme(id: &str, appearance: ThemeAppearance) -> TerminalColorScheme {
        use std::array;

        TerminalColorScheme::from_ansi_palette(
            id.to_string(),
            format!("Scheme {id}"),
            appearance,
            TerminalColorSchemeSource::Custom,
            "#111111".to_string(),
            "#eeeeee".to_string(),
            "#ffffff".to_string(),
            "#333333".to_string(),
            array::from_fn(|_| "#000000".to_string()),
        )
    }

    #[test]
    fn terminal_profile_validation_and_crud_work_end_to_end() {
        let id = TerminalProfileId::from("custom-zsh");

        assert_eq!(
            validate_terminal_profile_fields(
                &id,
                TerminalProfileSource::Custom,
                "   ",
                "/bin/zsh",
                vec![],
                "",
                TerminalProfileIcon::Zsh,
                None,
                false,
                [],
            ),
            Err(TerminalProfileValidationError::EmptyName)
        );
        assert_eq!(
            validate_terminal_profile_fields(
                &id,
                TerminalProfileSource::Custom,
                "Zsh",
                "   ",
                vec![],
                "",
                TerminalProfileIcon::Zsh,
                None,
                false,
                [],
            ),
            Err(TerminalProfileValidationError::EmptyCommand)
        );

        let profile = validate_terminal_profile_fields(
            &id,
            TerminalProfileSource::Custom,
            "  My Zsh  ",
            " /bin/zsh ",
            vec!["-l".to_string()],
            " /tmp ",
            TerminalProfileIcon::Zsh,
            Some("custom-dark".to_string()),
            false,
            [("FOO", "bar"), ("   ", "ignored")],
        )
        .expect("valid profile");

        assert_eq!(profile.name, "My Zsh");
        assert_eq!(profile.command, "/bin/zsh");
        assert_eq!(profile.starting_directory.as_deref(), Some("/tmp"));
        assert_eq!(profile.env.len(), 1);
        assert_eq!(profile.env.get("FOO").map(String::as_str), Some("bar"));

        let mut prefs = TerminalPreferences::default();
        prefs.apply_patch(upsert_terminal_profile(&prefs, profile.clone()));
        assert_eq!(prefs.profiles.len(), 1);

        let (dup, dup_patch) =
            duplicate_terminal_profile(&prefs, &profile, TerminalProfileId::from("custom-copy"));
        assert_eq!(dup.name, "My Zsh (Copy)");
        assert_eq!(dup.source, TerminalProfileSource::Custom);
        prefs.apply_patch(dup_patch);
        assert_eq!(prefs.profiles.len(), 2);

        prefs.default_profile_id = Some(id.clone());
        let del_patch = delete_terminal_profile(&prefs, &id).expect("delete patch");
        prefs.apply_patch(del_patch);
        assert_eq!(prefs.profiles.len(), 1);
        assert_eq!(prefs.default_profile_id, None);

        let detected_id = TerminalProfileId::from("detected-bash");
        let mut detected_override = profile;
        detected_override.id = detected_id.clone();
        detected_override.source = TerminalProfileSource::Detected;
        prefs.apply_patch(upsert_terminal_profile(&prefs, detected_override));
        let reset_patch =
            reset_detected_terminal_profile(&prefs, &detected_id).expect("reset patch");
        prefs.apply_patch(reset_patch);
        assert!(prefs.profiles.iter().all(|p| p.id != detected_id));
    }

    #[test]
    fn terminal_color_scheme_crud_cascades_reference_resets_on_delete() {
        let mut prefs = TerminalPreferences::default();
        let dark = sample_scheme("custom-dark", ThemeAppearance::Dark);
        prefs.apply_patch(upsert_terminal_color_scheme(&prefs, dark.clone(), true));
        assert_eq!(prefs.color_schemes.len(), 1);
        assert_eq!(prefs.dark_scheme_id, "custom-dark");

        let profile = TerminalProfile {
            id: TerminalProfileId::from("p1"),
            name: "Zsh".to_string(),
            command: "/bin/zsh".to_string(),
            args: vec![],
            starting_directory: None,
            env: BTreeMap::new(),
            icon: TerminalProfileIcon::Zsh,
            hidden: false,
            source: TerminalProfileSource::Custom,
            color_scheme_id: Some("custom-dark".to_string()),
        };
        prefs.apply_patch(upsert_terminal_profile(&prefs, profile));

        let del = delete_terminal_color_scheme(&prefs, "custom-dark").expect("delete scheme");
        prefs.apply_patch(del);
        assert!(prefs.color_schemes.is_empty());
        assert_eq!(prefs.dark_scheme_id, TERMINAL_COLOR_SCHEME_FOLLOW_APP);
        assert_eq!(prefs.profiles[0].color_scheme_id, None);
    }

    #[test]
    fn terminal_color_scheme_serde_roundtrip() {
        let scheme = sample_scheme("solarized-dark", ThemeAppearance::Dark);
        let json = serde_json::to_string(&scheme).expect("serialize color scheme");
        let decoded: TerminalColorScheme =
            serde_json::from_str(&json).expect("deserialize color scheme");
        assert_eq!(decoded, scheme);
    }
}
