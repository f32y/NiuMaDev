pub use crate::terminal::{
    DEFAULT_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT, MIN_TERMINAL_DRAWER_HEIGHT,
    TERMINAL_FONT_SIZE_DEFAULT, TERMINAL_FONT_SIZE_MAX, TERMINAL_FONT_SIZE_MIN,
    TERMINAL_LINE_HEIGHT_DEFAULT, TERMINAL_LINE_HEIGHT_MAX, TERMINAL_LINE_HEIGHT_MIN,
    clamp_terminal_font_size, clamp_terminal_line_height,
};

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};

use crate::chat::StoredComposerDraft;
use crate::id::{ChatId, ProviderId, TerminalId, ThemeId, WorkspaceId};
use crate::provider::DEFAULT_PROVIDER_ID;
use crate::terminal::{TerminalPreferences, TerminalPreferencesPatch};
use crate::theme::{DEFAULT_THEME_ID, DiffPalettePreference};

pub const CHAT_FONT_SIZE_MIN: f32 = 10.0;
pub const CHAT_FONT_SIZE_MAX: f32 = 24.0;
pub const CHAT_FONT_SIZE_DEFAULT: f32 = 14.0;
pub const CHAT_FONT_SIZE_STEP: f32 = 0.5;

pub const TRANSCRIPT_FONT_SIZE_MIN: f32 = CHAT_FONT_SIZE_MIN;
pub const TRANSCRIPT_FONT_SIZE_MAX: f32 = CHAT_FONT_SIZE_MAX;
pub const TRANSCRIPT_FONT_SIZE_DEFAULT: f32 = CHAT_FONT_SIZE_DEFAULT;
pub const TRANSCRIPT_FONT_SIZE_STEP: f32 = CHAT_FONT_SIZE_STEP;

pub const MAX_FONT_FAMILY_LENGTH: usize = 240;

pub const DEFAULT_SIDEBAR_WIDTH: u32 = 268;
pub const MIN_SIDEBAR_WIDTH: u32 = 160;
pub const MAX_SIDEBAR_WIDTH: u32 = 640;

pub const CHAT_WIDTH_COMFORTABLE_PX: u32 = 768;
pub const CHAT_WIDTH_WIDE_PX: u32 = 1024;
pub const HIDDEN_PUBLISHER_COALESCE_MS: u64 = 150;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResolvedLocale {
    #[serde(rename = "en")]
    En,
    #[serde(rename = "zh-CN")]
    ZhCn,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LocalePreference {
    #[default]
    #[serde(rename = "system")]
    System,
    #[serde(rename = "en")]
    En,
    #[serde(rename = "zh-CN")]
    ZhCn,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowBackdrop {
    #[default]
    None,
    Mica,
    MicaAlt,
    Acrylic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SendShortcut {
    #[default]
    Enter,
    ModEnter,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BusySubmitBehavior {
    #[default]
    Queue,
    Steer,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FontAntialiasing {
    #[default]
    Subpixel,
    Grayscale,
    Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrameRateLimit {
    #[default]
    #[serde(rename = "vsync")]
    Vsync,
    #[serde(rename = "144")]
    Fps144,
    #[serde(rename = "120")]
    Fps120,
    #[serde(rename = "60")]
    Fps60,
    #[serde(rename = "30")]
    Fps30,
}

impl FrameRateLimit {
    pub const ALL: &'static [Self] = &[
        Self::Vsync,
        Self::Fps144,
        Self::Fps120,
        Self::Fps60,
        Self::Fps30,
    ];

    pub fn resolve_effective(self, on_battery: bool) -> Self {
        if on_battery && matches!(self, Self::Vsync | Self::Fps144 | Self::Fps120) {
            Self::Fps60
        } else {
            self
        }
    }

    pub fn frame_interval(self, display_refresh_interval: Option<Duration>) -> Duration {
        match self {
            Self::Vsync => display_refresh_interval
                .unwrap_or(Duration::from_micros(16_667))
                .clamp(Duration::from_millis(4), Duration::from_millis(33)),
            Self::Fps144 => Duration::from_micros(6_944),
            Self::Fps120 => Duration::from_micros(8_333),
            Self::Fps60 => Duration::from_micros(16_667),
            Self::Fps30 => Duration::from_micros(33_333),
        }
    }

    pub fn publisher_coalesce_ms(self) -> u64 {
        match self {
            Self::Vsync => 8,
            Self::Fps144 => 6,
            Self::Fps120 => 8,
            Self::Fps60 => 16,
            Self::Fps30 => 33,
        }
    }

    pub fn publisher_coalesce_ms_for_display(
        self,
        display_refresh_interval: Option<Duration>,
    ) -> u64 {
        match self {
            Self::Vsync => display_refresh_interval
                .map_or(16, |interval| interval.as_millis() as u64)
                .clamp(4, 16),
            Self::Fps144 => 6,
            Self::Fps120 => 8,
            Self::Fps60 => 16,
            Self::Fps30 => 33,
        }
    }

    pub fn effective_coalesce_ms(
        self,
        window_visible: bool,
        display_refresh_interval: Option<Duration>,
    ) -> u64 {
        if !window_visible {
            HIDDEN_PUBLISHER_COALESCE_MS
        } else {
            self.publisher_coalesce_ms_for_display(display_refresh_interval)
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeContrastPreference {
    #[default]
    Default,
    Strong,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatWidthPreference {
    #[default]
    Comfortable,
    Wide,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusBarItemId {
    GitBranch,
    Ttft,
    CacheHitRate,
    TokensPerSec,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusBarItemConfig {
    pub id: StatusBarItemId,
    pub visible: bool,
}

pub const DEFAULT_STATUS_BAR_ITEMS: &[StatusBarItemConfig] = &[
    StatusBarItemConfig {
        id: StatusBarItemId::GitBranch,
        visible: true,
    },
    StatusBarItemConfig {
        id: StatusBarItemId::Ttft,
        visible: true,
    },
    StatusBarItemConfig {
        id: StatusBarItemId::CacheHitRate,
        visible: true,
    },
    StatusBarItemConfig {
        id: StatusBarItemId::TokensPerSec,
        visible: true,
    },
];

pub fn create_default_status_bar_items() -> Vec<StatusBarItemConfig> {
    DEFAULT_STATUS_BAR_ITEMS.to_vec()
}

pub fn normalize_status_bar_items(raw: &[StatusBarItemConfig]) -> Vec<StatusBarItemConfig> {
    if raw.is_empty() {
        return create_default_status_bar_items();
    }

    let mut seen = HashSet::new();
    let mut normalized = Vec::with_capacity(DEFAULT_STATUS_BAR_ITEMS.len());

    for entry in raw {
        if seen.insert(entry.id) {
            normalized.push(*entry);
        }
    }

    for fallback in DEFAULT_STATUS_BAR_ITEMS {
        if seen.insert(fallback.id) {
            normalized.push(*fallback);
        }
    }

    normalized
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Nightly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppUpdateStatus {
    Disabled,
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Downloaded,
    Installing,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateReleaseInfo {
    pub version: String,
    pub release_tag: String,
    pub release_page_url: String,
    pub release_notes: String,
    pub release_date: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateDownloadProgress {
    pub percent: f64,
    pub bytes_per_second: f64,
    pub transferred: f64,
    pub total: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppUpdateState {
    pub status: AppUpdateStatus,
    pub enabled: bool,
    pub disabled_reason: Option<String>,
    pub current_version: String,
    pub channel: UpdateChannel,
    pub auto_check: bool,
    pub checked_at_ms: Option<u64>,
    pub release: Option<UpdateReleaseInfo>,
    pub progress: Option<UpdateDownloadProgress>,
    pub error_message: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalEditorPreference {
    #[default]
    Auto,
    Vscode,
    Cursor,
    Antigravity,
    Windsurf,
    Zed,
    Vscodium,
    Sublime,
    Webstorm,
    Idea,
    Custom,
}

pub fn clamp_chat_font_size(value: f64) -> f32 {
    if !value.is_finite() {
        return CHAT_FONT_SIZE_DEFAULT;
    }

    let snapped = (value * 2.0).round() / 2.0;

    (snapped as f32).clamp(CHAT_FONT_SIZE_MIN, CHAT_FONT_SIZE_MAX)
}

pub fn clamp_transcript_font_size(value: f64) -> f32 {
    if !value.is_finite() {
        return TRANSCRIPT_FONT_SIZE_DEFAULT;
    }

    let snapped = (value * 2.0).round() / 2.0;

    (snapped as f32).clamp(TRANSCRIPT_FONT_SIZE_MIN, TRANSCRIPT_FONT_SIZE_MAX)
}

fn sanitize_font_token(raw_token: &str) -> String {
    let mut stripped = String::with_capacity(raw_token.len());

    for ch in raw_token.chars() {
        let code = ch as u32;

        if code < 0x20 || code == 0x7f {
            continue;
        }

        if matches!(ch, ';' | '{' | '}' | '\\' | '<' | '>' | '\'' | '"') {
            continue;
        }

        stripped.push(ch);
    }

    let mut collapsed = String::with_capacity(stripped.len());
    let mut last_space = true;

    for ch in stripped.trim().chars() {
        if ch.is_whitespace() {
            if !last_space {
                collapsed.push(' ');

                last_space = true;
            }
        } else {
            collapsed.push(ch);

            last_space = false;
        }
    }

    collapsed.trim().to_string()
}

pub fn normalize_font_family_preference(raw: Option<&str>) -> Option<String> {
    let input = raw?;

    let mut seen = HashSet::new();
    let mut tokens = Vec::new();
    let mut total_len = 0usize;

    for part in input.split(',') {
        let token = sanitize_font_token(part);

        if token.is_empty() {
            continue;
        }

        let dedupe_key = token.to_ascii_lowercase();

        if !seen.insert(dedupe_key) {
            continue;
        }

        let separator_len = if tokens.is_empty() { 0 } else { 2 };

        if total_len + separator_len + token.len() > MAX_FONT_FAMILY_LENGTH {
            if tokens.is_empty() {
                let mut end = token.len().min(MAX_FONT_FAMILY_LENGTH);

                while end > 0 && !token.is_char_boundary(end) {
                    end -= 1;
                }

                let sliced = token[..end].trim();

                if !sliced.is_empty() {
                    tokens.push(sliced.to_string());
                }
            }

            break;
        }

        total_len += separator_len + token.len();

        tokens.push(token);
    }

    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(", "))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPreferences {
    pub locale: LocalePreference,
    pub theme: ThemePreference,
    #[serde(default)]
    pub theme_contrast: ThemeContrastPreference,
    pub light_theme_id: ThemeId,
    pub dark_theme_id: ThemeId,
    pub accent_color: Option<String>,
    pub code_theme: String,
    pub diff_palette: DiffPalettePreference,
    pub window_backdrop: WindowBackdrop,
    pub default_provider_id: ProviderId,
    pub send_shortcut: SendShortcut,
    pub busy_submit_behavior: BusySubmitBehavior,
    #[serde(default)]
    pub codex_merge_skills_in_slash: bool,
    #[serde(default)]
    pub ui_font_family: Option<String>,
    #[serde(default)]
    pub mono_font_family: Option<String>,
    #[serde(default)]
    pub font_antialiasing: FontAntialiasing,
    pub chat_font_family: Option<String>,
    pub font_size: f32,
    #[serde(default = "default_transcript_font_size")]
    pub transcript_font_size: f32,
    pub chat_width: ChatWidthPreference,
    pub status_bar_items: Vec<StatusBarItemConfig>,
    pub reduce_motion: bool,
    pub frame_rate_limit: FrameRateLimit,
    pub confirm_before_close_tab: bool,
    pub confirm_before_close_window: bool,
    pub external_editor: ExternalEditorPreference,
    pub external_editor_custom_path: Option<String>,
    pub auto_pre_trust_workspaces: bool,
    #[serde(default)]
    pub monitor_external_session_changes: bool,
    pub notify_on_approval: bool,
    pub notify_on_turn_complete: bool,
    #[serde(default = "default_true")]
    pub notify_show_output_preview: bool,
    pub notify_mobile_push: bool,
    pub auto_check_updates: bool,
    pub update_channel: UpdateChannel,
    pub keybindings: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub terminal: TerminalPreferences,
}

impl Default for AppPreferences {
    fn default() -> Self {
        create_default_preferences()
    }
}

pub fn create_default_preferences() -> AppPreferences {
    AppPreferences {
        locale: LocalePreference::System,
        theme: ThemePreference::System,
        theme_contrast: ThemeContrastPreference::Default,
        light_theme_id: ThemeId::from(DEFAULT_THEME_ID),
        dark_theme_id: ThemeId::from(DEFAULT_THEME_ID),
        accent_color: None,
        code_theme: "follow-theme".to_string(),
        diff_palette: DiffPalettePreference::FollowTheme,
        window_backdrop: WindowBackdrop::None,
        default_provider_id: ProviderId::from(DEFAULT_PROVIDER_ID),
        send_shortcut: SendShortcut::Enter,
        busy_submit_behavior: BusySubmitBehavior::Queue,
        codex_merge_skills_in_slash: false,
        ui_font_family: None,
        mono_font_family: None,
        font_antialiasing: FontAntialiasing::Subpixel,
        chat_font_family: None,
        font_size: CHAT_FONT_SIZE_DEFAULT,
        transcript_font_size: TRANSCRIPT_FONT_SIZE_DEFAULT,
        chat_width: ChatWidthPreference::Comfortable,
        status_bar_items: create_default_status_bar_items(),
        reduce_motion: false,
        frame_rate_limit: FrameRateLimit::Vsync,
        confirm_before_close_tab: false,
        confirm_before_close_window: false,
        external_editor: ExternalEditorPreference::Auto,
        external_editor_custom_path: None,
        auto_pre_trust_workspaces: true,
        monitor_external_session_changes: false,
        notify_on_approval: true,
        notify_on_turn_complete: false,
        notify_show_output_preview: true,
        notify_mobile_push: true,
        auto_check_updates: true,
        update_channel: UpdateChannel::Stable,
        keybindings: BTreeMap::new(),
        terminal: TerminalPreferences::default(),
    }
}

fn default_true() -> bool {
    true
}

fn default_transcript_font_size() -> f32 {
    TRANSCRIPT_FONT_SIZE_DEFAULT
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPreferencesPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<LocalePreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<ThemePreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_contrast: Option<ThemeContrastPreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_theme_id: Option<ThemeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dark_theme_id: Option<ThemeId>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub accent_color: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_palette: Option<DiffPalettePreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_backdrop: Option<WindowBackdrop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider_id: Option<ProviderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_shortcut: Option<SendShortcut>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_submit_behavior: Option<BusySubmitBehavior>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_merge_skills_in_slash: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub ui_font_family: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mono_font_family: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_antialiasing: Option<FontAntialiasing>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub chat_font_family: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_font_size: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_width: Option<ChatWidthPreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_bar_items: Option<Vec<StatusBarItemConfig>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduce_motion: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_rate_limit: Option<FrameRateLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_before_close_tab: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_before_close_window: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_editor: Option<ExternalEditorPreference>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub external_editor_custom_path: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_pre_trust_workspaces: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_external_session_changes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_approval: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_turn_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_show_output_preview: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_mobile_push: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_check_updates: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_channel: Option<UpdateChannel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keybindings: Option<BTreeMap<String, Option<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalPreferencesPatch>,
}

impl AppPreferences {
    pub fn apply_patch(&mut self, patch: AppPreferencesPatch) {
        if let Some(locale) = patch.locale {
            self.locale = locale;
        }

        if let Some(theme) = patch.theme {
            self.theme = theme;
        }

        if let Some(theme_contrast) = patch.theme_contrast {
            self.theme_contrast = theme_contrast;
        }

        if let Some(light_theme_id) = patch.light_theme_id {
            self.light_theme_id = light_theme_id;
        }

        if let Some(dark_theme_id) = patch.dark_theme_id {
            self.dark_theme_id = dark_theme_id;
        }

        if let Some(accent_color) = patch.accent_color {
            self.accent_color = accent_color;
        }

        if let Some(code_theme) = patch.code_theme {
            self.code_theme = code_theme;
        }

        if let Some(diff_palette) = patch.diff_palette {
            self.diff_palette = diff_palette;
        }

        if let Some(window_backdrop) = patch.window_backdrop {
            self.window_backdrop = window_backdrop;
        }

        if let Some(default_provider_id) = patch.default_provider_id {
            self.default_provider_id = default_provider_id;
        }

        if let Some(send_shortcut) = patch.send_shortcut {
            self.send_shortcut = send_shortcut;
        }

        if let Some(busy_submit_behavior) = patch.busy_submit_behavior {
            self.busy_submit_behavior = busy_submit_behavior;
        }

        if let Some(codex_merge_skills_in_slash) = patch.codex_merge_skills_in_slash {
            self.codex_merge_skills_in_slash = codex_merge_skills_in_slash;
        }

        if let Some(ui_font_family) = patch.ui_font_family {
            self.ui_font_family = normalize_font_family_preference(ui_font_family.as_deref());
        }

        if let Some(mono_font_family) = patch.mono_font_family {
            self.mono_font_family = normalize_font_family_preference(mono_font_family.as_deref());
        }

        if let Some(font_antialiasing) = patch.font_antialiasing {
            self.font_antialiasing = font_antialiasing;
        }

        if let Some(chat_font_family) = patch.chat_font_family {
            self.chat_font_family = normalize_font_family_preference(chat_font_family.as_deref());
        }

        if let Some(font_size) = patch.font_size {
            self.font_size = clamp_chat_font_size(f64::from(font_size));
        }

        if let Some(transcript_font_size) = patch.transcript_font_size {
            self.transcript_font_size = clamp_transcript_font_size(f64::from(transcript_font_size));
        }

        if let Some(chat_width) = patch.chat_width {
            self.chat_width = chat_width;
        }

        if let Some(status_bar_items) = patch.status_bar_items {
            self.status_bar_items = normalize_status_bar_items(&status_bar_items);
        }

        if let Some(reduce_motion) = patch.reduce_motion {
            self.reduce_motion = reduce_motion;
        }

        if let Some(frame_rate_limit) = patch.frame_rate_limit {
            self.frame_rate_limit = frame_rate_limit;
        }

        if let Some(confirm_before_close_tab) = patch.confirm_before_close_tab {
            self.confirm_before_close_tab = confirm_before_close_tab;
        }

        if let Some(confirm_before_close_window) = patch.confirm_before_close_window {
            self.confirm_before_close_window = confirm_before_close_window;
        }

        if let Some(external_editor) = patch.external_editor {
            self.external_editor = external_editor;
        }

        if let Some(external_editor_custom_path) = patch.external_editor_custom_path {
            self.external_editor_custom_path = external_editor_custom_path;
        }

        if let Some(auto_pre_trust_workspaces) = patch.auto_pre_trust_workspaces {
            self.auto_pre_trust_workspaces = auto_pre_trust_workspaces;
        }

        if let Some(monitor_external_session_changes) = patch.monitor_external_session_changes {
            self.monitor_external_session_changes = monitor_external_session_changes;
        }

        if let Some(notify_on_approval) = patch.notify_on_approval {
            self.notify_on_approval = notify_on_approval;
        }

        if let Some(notify_on_turn_complete) = patch.notify_on_turn_complete {
            self.notify_on_turn_complete = notify_on_turn_complete;
        }

        if let Some(notify_show_output_preview) = patch.notify_show_output_preview {
            self.notify_show_output_preview = notify_show_output_preview;
        }

        if let Some(notify_mobile_push) = patch.notify_mobile_push {
            self.notify_mobile_push = notify_mobile_push;
        }

        if let Some(auto_check_updates) = patch.auto_check_updates {
            self.auto_check_updates = auto_check_updates;
        }

        if let Some(update_channel) = patch.update_channel {
            self.update_channel = update_channel;
        }

        if let Some(keybindings) = patch.keybindings {
            self.keybindings = keybindings;
        }

        if let Some(terminal) = patch.terminal {
            self.terminal.apply_patch(terminal);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedWindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopUiState {
    pub sidebar_collapsed: bool,
    pub sidebar_width: u32,
    #[serde(default)]
    pub collapsed_workspace_ids: Vec<WorkspaceId>,
    #[serde(default)]
    pub workspace_tab_order: BTreeMap<WorkspaceId, Vec<String>>,
    pub active_workspace_id: Option<WorkspaceId>,
    #[serde(rename = "activeSessionId")]
    pub active_chat_id: Option<ChatId>,
    #[serde(default)]
    pub active_terminal_id: Option<TerminalId>,
    #[serde(default = "default_terminal_drawer_height")]
    pub terminal_drawer_height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bounds: Option<PersistedWindowBounds>,
    #[serde(default)]
    pub onboarding_completed: bool,
}

impl Default for DesktopUiState {
    fn default() -> Self {
        create_default_desktop_ui_state()
    }
}

pub fn create_default_desktop_ui_state() -> DesktopUiState {
    DesktopUiState {
        sidebar_collapsed: false,
        sidebar_width: DEFAULT_SIDEBAR_WIDTH,
        collapsed_workspace_ids: Vec::new(),
        workspace_tab_order: BTreeMap::new(),
        active_workspace_id: None,
        active_chat_id: None,
        active_terminal_id: None,
        terminal_drawer_height: DEFAULT_TERMINAL_DRAWER_HEIGHT,
        window_bounds: None,
        onboarding_completed: false,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopUiStatePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_collapsed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapsed_workspace_ids: Option<Vec<WorkspaceId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_tab_order: Option<BTreeMap<WorkspaceId, Vec<String>>>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_workspace_id: Option<Option<WorkspaceId>>,
    #[serde(
        rename = "activeSessionId",
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_chat_id: Option<Option<ChatId>>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_terminal_id: Option<Option<TerminalId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_drawer_height: Option<u32>,
    #[serde(
        default,
        deserialize_with = "deserialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub window_bounds: Option<Option<PersistedWindowBounds>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarding_completed: Option<bool>,
}

impl DesktopUiState {
    pub fn apply_patch(&mut self, patch: DesktopUiStatePatch) {
        if let Some(sidebar_collapsed) = patch.sidebar_collapsed {
            self.sidebar_collapsed = sidebar_collapsed;
        }

        if let Some(sidebar_width) = patch.sidebar_width {
            self.sidebar_width = sidebar_width.clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
        }

        if let Some(collapsed_workspace_ids) = patch.collapsed_workspace_ids {
            self.collapsed_workspace_ids = collapsed_workspace_ids;
        }

        if let Some(workspace_tab_order) = patch.workspace_tab_order {
            self.workspace_tab_order = workspace_tab_order;
        }

        if let Some(active_workspace_id) = patch.active_workspace_id {
            self.active_workspace_id = active_workspace_id;
        }

        if let Some(active_chat_id) = patch.active_chat_id {
            self.active_chat_id = active_chat_id;
        }

        if let Some(active_terminal_id) = patch.active_terminal_id {
            self.active_terminal_id = active_terminal_id;
        }

        if let Some(terminal_drawer_height) = patch.terminal_drawer_height {
            self.terminal_drawer_height = terminal_drawer_height
                .clamp(MIN_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT);
        }

        if let Some(window_bounds) = patch.window_bounds {
            self.window_bounds = window_bounds;
        }

        if let Some(onboarding_completed) = patch.onboarding_completed {
            self.onboarding_completed = onboarding_completed;
        }
    }
}

fn default_terminal_drawer_height() -> u32 {
    DEFAULT_TERMINAL_DRAWER_HEIGHT
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchedAppState {
    pub preferences: AppPreferences,
    pub desktop_ui: DesktopUiState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedAppState {
    pub preferences: AppPreferences,
    pub desktop_ui: DesktopUiState,
    pub drafts: BTreeMap<ChatId, StoredComposerDraft>,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        AppPreferences, AppPreferencesPatch, DesktopUiState, DesktopUiStatePatch, FrameRateLimit,
        HIDDEN_PUBLISHER_COALESCE_MS,
    };

    #[test]
    fn codex_merge_skills_preference_defaults_false_and_patches() {
        let mut prefs = AppPreferences::default();

        assert!(!prefs.codex_merge_skills_in_slash);

        prefs.apply_patch(AppPreferencesPatch {
            codex_merge_skills_in_slash: Some(true),
            ..AppPreferencesPatch::default()
        });

        assert!(prefs.codex_merge_skills_in_slash);

        let mut legacy_json =
            serde_json::to_value(AppPreferences::default()).expect("serialize default preferences");

        legacy_json
            .as_object_mut()
            .expect("preferences object")
            .remove("codexMergeSkillsInSlash");

        let legacy: AppPreferences =
            serde_json::from_value(legacy_json).expect("deserialize legacy preferences");

        assert!(!legacy.codex_merge_skills_in_slash);
    }

    #[test]
    fn monitor_external_session_changes_defaults_false_and_patches() {
        let mut prefs = AppPreferences::default();

        assert!(!prefs.monitor_external_session_changes);

        prefs.apply_patch(AppPreferencesPatch {
            monitor_external_session_changes: Some(true),
            ..AppPreferencesPatch::default()
        });

        assert!(prefs.monitor_external_session_changes);

        let mut legacy_json =
            serde_json::to_value(AppPreferences::default()).expect("serialize default preferences");

        legacy_json
            .as_object_mut()
            .expect("preferences object")
            .remove("monitorExternalSessionChanges");

        let legacy: AppPreferences =
            serde_json::from_value(legacy_json).expect("deserialize legacy preferences");

        assert!(!legacy.monitor_external_session_changes);
    }

    #[test]
    fn notify_show_output_preview_defaults_true_and_patches() {
        let mut prefs = AppPreferences::default();

        assert!(prefs.notify_show_output_preview);

        prefs.apply_patch(AppPreferencesPatch {
            notify_show_output_preview: Some(false),
            ..AppPreferencesPatch::default()
        });

        assert!(!prefs.notify_show_output_preview);

        let mut legacy_json =
            serde_json::to_value(AppPreferences::default()).expect("serialize default preferences");

        legacy_json
            .as_object_mut()
            .expect("preferences object")
            .remove("notifyShowOutputPreview");

        let legacy: AppPreferences =
            serde_json::from_value(legacy_json).expect("deserialize legacy preferences");

        assert!(legacy.notify_show_output_preview);
    }

    #[test]
    fn frame_rate_limit_intervals_and_coalesce_cover_display_rates_and_hidden_state() {
        assert_eq!(
            FrameRateLimit::ALL,
            [
                FrameRateLimit::Vsync,
                FrameRateLimit::Fps144,
                FrameRateLimit::Fps120,
                FrameRateLimit::Fps60,
                FrameRateLimit::Fps30,
            ]
        );

        let pairs = [
            (FrameRateLimit::Vsync, "\"vsync\""),
            (FrameRateLimit::Fps144, "\"144\""),
            (FrameRateLimit::Fps120, "\"120\""),
            (FrameRateLimit::Fps60, "\"60\""),
            (FrameRateLimit::Fps30, "\"30\""),
        ];

        for (variant, expected_json) in pairs {
            let encoded = serde_json::to_string(&variant).expect("serialize frame rate limit");

            assert_eq!(encoded, expected_json);

            let decoded: FrameRateLimit =
                serde_json::from_str(&encoded).expect("deserialize frame rate limit");

            assert_eq!(decoded, variant);
        }

        let hz_144 = Some(Duration::from_secs(1) / 144);
        let hz_120 = Some(Duration::from_secs(1) / 120);
        let hz_60 = Some(Duration::from_secs(1) / 60);
        let hz_240 = Some(Duration::from_secs(1) / 240);

        assert_eq!(
            FrameRateLimit::Vsync.publisher_coalesce_ms_for_display(hz_144),
            6
        );
        assert_eq!(
            FrameRateLimit::Vsync.publisher_coalesce_ms_for_display(hz_120),
            8
        );
        assert_eq!(
            FrameRateLimit::Vsync.publisher_coalesce_ms_for_display(hz_60),
            16
        );
        assert_eq!(
            FrameRateLimit::Vsync.publisher_coalesce_ms_for_display(hz_240),
            4
        );
        assert_eq!(
            FrameRateLimit::Vsync.publisher_coalesce_ms_for_display(None),
            16
        );

        assert_eq!(
            FrameRateLimit::Fps144.publisher_coalesce_ms_for_display(hz_60),
            6
        );
        assert_eq!(
            FrameRateLimit::Fps120.publisher_coalesce_ms_for_display(hz_60),
            8
        );
        assert_eq!(
            FrameRateLimit::Fps60.publisher_coalesce_ms_for_display(hz_144),
            16
        );
        assert_eq!(
            FrameRateLimit::Fps30.publisher_coalesce_ms_for_display(hz_144),
            33
        );

        for variant in FrameRateLimit::ALL {
            assert_eq!(
                variant.effective_coalesce_ms(false, hz_144),
                HIDDEN_PUBLISHER_COALESCE_MS
            );
            assert_eq!(
                variant.effective_coalesce_ms(true, hz_144),
                variant.publisher_coalesce_ms_for_display(hz_144)
            );
        }
    }

    #[test]
    fn desktop_ui_onboarding_completed_defaults_false_and_patches() {
        let mut ui = DesktopUiState::default();

        assert!(!ui.onboarding_completed);

        ui.apply_patch(DesktopUiStatePatch {
            onboarding_completed: Some(true),
            ..DesktopUiStatePatch::default()
        });

        assert!(ui.onboarding_completed);

        let mut legacy_json =
            serde_json::to_value(DesktopUiState::default()).expect("serialize desktop ui");

        legacy_json
            .as_object_mut()
            .expect("desktop ui object")
            .remove("onboardingCompleted");

        let legacy: DesktopUiState =
            serde_json::from_value(legacy_json).expect("deserialize legacy desktop ui");

        assert!(!legacy.onboarding_completed);
    }
}
