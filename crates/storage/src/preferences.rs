//! Persisted desktop application preferences schema, defaults, and patch application.

use std::collections::{BTreeMap, HashSet};

use nmd_base::FieldPatch;
use nmd_base::id::{ProviderId, ThemeId};
use nmd_protocol::quota::QuotaDisplayMode;
use nmd_protocol::remote::{MobilePushQuietHours, MobilePushQuietHoursPatch};
use nmd_protocol::state::{
    CHAT_FONT_SIZE_DEFAULT, CHAT_FONT_SIZE_MAX, CHAT_FONT_SIZE_MIN, ChatWidthPreference,
    FrameRateLimit, TRANSCRIPT_FONT_SIZE_DEFAULT, TRANSCRIPT_FONT_SIZE_MAX,
    TRANSCRIPT_FONT_SIZE_MIN, UpdateChannel, normalize_font_family_preference,
};
use nmd_protocol::terminal::{TerminalPreferences, TerminalPreferencesPatch};
use serde::{Deserialize, Serialize};

use crate::mcp::McpSharedIdleShutdown;
use crate::provider::DEFAULT_PROVIDER_ID;
use crate::theme::{DEFAULT_THEME_ID, DiffPalettePreference};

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
#[serde(rename_all = "lowercase")]
pub enum ThemeContrastPreference {
    #[default]
    Default,
    Strong,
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
    pub default_provider_id: ProviderId,
    pub send_shortcut: SendShortcut,
    pub busy_submit_behavior: BusySubmitBehavior,
    #[serde(default, alias = "codexMergeSkillsInSlash")]
    pub merge_provider_skills_in_slash: bool,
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
    pub auto_pre_trust_workspaces: bool,
    #[serde(default)]
    pub monitor_external_session_changes: bool,
    #[serde(default)]
    pub auto_load_external_images: bool,
    pub notify_on_approval: bool,
    pub notify_on_turn_complete: bool,
    #[serde(default = "default_true")]
    pub notify_show_output_preview: bool,
    pub notify_mobile_push: bool,
    #[serde(default)]
    pub notify_mobile_push_quiet_hours: MobilePushQuietHours,
    pub auto_check_updates: bool,
    pub update_channel: UpdateChannel,
    pub keybindings: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub quota_display_mode: QuotaDisplayMode,
    #[serde(default)]
    pub mcp_shared_idle_shutdown: McpSharedIdleShutdown,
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
        default_provider_id: ProviderId::from(DEFAULT_PROVIDER_ID),
        send_shortcut: SendShortcut::Enter,
        busy_submit_behavior: BusySubmitBehavior::Queue,
        merge_provider_skills_in_slash: false,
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
        auto_pre_trust_workspaces: true,
        monitor_external_session_changes: false,
        auto_load_external_images: false,
        notify_on_approval: true,
        notify_on_turn_complete: false,
        notify_show_output_preview: true,
        notify_mobile_push: true,
        notify_mobile_push_quiet_hours: MobilePushQuietHours::default(),
        auto_check_updates: true,
        update_channel: UpdateChannel::Stable,
        keybindings: BTreeMap::new(),
        quota_display_mode: QuotaDisplayMode::Remaining,
        mcp_shared_idle_shutdown: McpSharedIdleShutdown::FiveMinutes,
        terminal: TerminalPreferences::default(),
    }
}

fn default_true() -> bool {
    true
}

fn default_transcript_font_size() -> f32 {
    TRANSCRIPT_FONT_SIZE_DEFAULT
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
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub accent_color: FieldPatch<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_theme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_palette: Option<DiffPalettePreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider_id: Option<ProviderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_shortcut: Option<SendShortcut>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_submit_behavior: Option<BusySubmitBehavior>,
    #[serde(
        default,
        alias = "codexMergeSkillsInSlash",
        skip_serializing_if = "Option::is_none"
    )]
    pub merge_provider_skills_in_slash: Option<bool>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub ui_font_family: FieldPatch<String>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub mono_font_family: FieldPatch<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_antialiasing: Option<FontAntialiasing>,
    #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
    pub chat_font_family: FieldPatch<String>,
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
    pub auto_pre_trust_workspaces: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_external_session_changes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_load_external_images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_approval: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on_turn_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_show_output_preview: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_mobile_push: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_mobile_push_quiet_hours: Option<MobilePushQuietHoursPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_check_updates: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_channel: Option<UpdateChannel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keybindings: Option<BTreeMap<String, Option<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_display_mode: Option<QuotaDisplayMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_shared_idle_shutdown: Option<McpSharedIdleShutdown>,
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

        patch.accent_color.apply_to(&mut self.accent_color);

        if let Some(code_theme) = patch.code_theme {
            self.code_theme = code_theme;
        }

        if let Some(diff_palette) = patch.diff_palette {
            self.diff_palette = diff_palette;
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

        if let Some(merge_provider_skills_in_slash) = patch.merge_provider_skills_in_slash {
            self.merge_provider_skills_in_slash = merge_provider_skills_in_slash;
        }

        match patch.ui_font_family {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => self.ui_font_family = None,
            FieldPatch::Set(value) => {
                self.ui_font_family = normalize_font_family_preference(Some(value.as_str()));
            }
        }

        match patch.mono_font_family {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => self.mono_font_family = None,
            FieldPatch::Set(value) => {
                self.mono_font_family = normalize_font_family_preference(Some(value.as_str()));
            }
        }

        if let Some(font_antialiasing) = patch.font_antialiasing {
            self.font_antialiasing = font_antialiasing;
        }

        match patch.chat_font_family {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => self.chat_font_family = None,
            FieldPatch::Set(value) => {
                self.chat_font_family = normalize_font_family_preference(Some(value.as_str()));
            }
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

        if let Some(auto_pre_trust_workspaces) = patch.auto_pre_trust_workspaces {
            self.auto_pre_trust_workspaces = auto_pre_trust_workspaces;
        }

        if let Some(monitor_external_session_changes) = patch.monitor_external_session_changes {
            self.monitor_external_session_changes = monitor_external_session_changes;
        }

        if let Some(auto_load_external_images) = patch.auto_load_external_images {
            self.auto_load_external_images = auto_load_external_images;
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

        if let Some(quiet_hours) = patch.notify_mobile_push_quiet_hours {
            self.notify_mobile_push_quiet_hours.apply_patch(quiet_hours);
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

        if let Some(quota_display_mode) = patch.quota_display_mode {
            self.quota_display_mode = quota_display_mode;
        }

        if let Some(mcp_shared_idle_shutdown) = patch.mcp_shared_idle_shutdown {
            self.mcp_shared_idle_shutdown = mcp_shared_idle_shutdown;
        }

        if let Some(terminal) = patch.terminal {
            self.terminal.apply_patch(terminal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AppPreferences, AppPreferencesPatch};

    #[test]
    fn merge_provider_skills_preference_defaults_false_patches_and_reads_legacy_alias() {
        let mut prefs = AppPreferences::default();

        assert!(!prefs.merge_provider_skills_in_slash);

        prefs.apply_patch(AppPreferencesPatch {
            merge_provider_skills_in_slash: Some(true),
            ..AppPreferencesPatch::default()
        });

        assert!(prefs.merge_provider_skills_in_slash);

        let mut legacy_json =
            serde_json::to_value(AppPreferences::default()).expect("serialize default preferences");

        let obj = legacy_json.as_object_mut().expect("preferences object");

        obj.remove("mergeProviderSkillsInSlash");

        obj.insert(
            "codexMergeSkillsInSlash".to_string(),
            serde_json::json!(true),
        );

        let legacy: AppPreferences =
            serde_json::from_value(legacy_json).expect("deserialize legacy preferences");

        assert!(legacy.merge_provider_skills_in_slash);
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
    fn quota_display_mode_defaults_remaining_and_patches() {
        use nmd_protocol::quota::QuotaDisplayMode;

        let mut prefs = AppPreferences::default();

        assert_eq!(prefs.quota_display_mode, QuotaDisplayMode::Remaining);

        prefs.apply_patch(AppPreferencesPatch {
            quota_display_mode: Some(QuotaDisplayMode::Used),
            ..AppPreferencesPatch::default()
        });

        assert_eq!(prefs.quota_display_mode, QuotaDisplayMode::Used);

        let mut legacy_json =
            serde_json::to_value(AppPreferences::default()).expect("serialize default preferences");

        legacy_json
            .as_object_mut()
            .expect("preferences object")
            .remove("quotaDisplayMode");

        let legacy: AppPreferences =
            serde_json::from_value(legacy_json).expect("deserialize legacy preferences");

        assert_eq!(legacy.quota_display_mode, QuotaDisplayMode::Remaining);
    }

    #[test]
    fn auto_load_external_images_defaults_false_and_patches() {
        let mut prefs = AppPreferences::default();

        assert!(!prefs.auto_load_external_images);

        prefs.apply_patch(AppPreferencesPatch {
            auto_load_external_images: Some(true),
            ..AppPreferencesPatch::default()
        });

        assert!(prefs.auto_load_external_images);

        let mut legacy_json =
            serde_json::to_value(AppPreferences::default()).expect("serialize default preferences");

        legacy_json
            .as_object_mut()
            .expect("preferences object")
            .remove("autoLoadExternalImages");

        let legacy: AppPreferences =
            serde_json::from_value(legacy_json).expect("deserialize legacy preferences");

        assert!(!legacy.auto_load_external_images);
    }

    #[test]
    fn mobile_push_quiet_hours_defaults_patches_and_loads_legacy_json() {
        use nmd_protocol::remote::{
            MobilePushQuietHours, MobilePushQuietHoursPatch, QUIET_HOURS_WEEKDAYS_WORKDAYS,
        };

        let mut prefs = AppPreferences::default();

        assert_eq!(
            prefs.notify_mobile_push_quiet_hours,
            MobilePushQuietHours::default()
        );

        prefs.apply_patch(AppPreferencesPatch {
            notify_mobile_push_quiet_hours: Some(MobilePushQuietHoursPatch {
                enabled: Some(true),
                start_minute: Some(22 * 60 + 45),
                end_minute: Some(7 * 60 + 15),
                weekdays: Some(QUIET_HOURS_WEEKDAYS_WORKDAYS),
            }),
            ..AppPreferencesPatch::default()
        });

        assert!(prefs.notify_mobile_push_quiet_hours.enabled);
        assert_eq!(
            prefs.notify_mobile_push_quiet_hours.start_minute,
            22 * 60 + 45
        );
        assert_eq!(prefs.notify_mobile_push_quiet_hours.end_minute, 7 * 60 + 15);
        assert_eq!(
            prefs.notify_mobile_push_quiet_hours.weekdays,
            QUIET_HOURS_WEEKDAYS_WORKDAYS
        );

        let mut legacy_json =
            serde_json::to_value(AppPreferences::default()).expect("serialize default preferences");

        legacy_json
            .as_object_mut()
            .expect("preferences object")
            .remove("notifyMobilePushQuietHours");

        let legacy: AppPreferences =
            serde_json::from_value(legacy_json).expect("deserialize legacy preferences");

        assert_eq!(
            legacy.notify_mobile_push_quiet_hours,
            MobilePushQuietHours::default()
        );
    }

    #[test]
    fn mcp_shared_idle_shutdown_defaults_five_minutes_patches_and_loads_legacy_json() {
        use crate::mcp::McpSharedIdleShutdown;

        let mut prefs = AppPreferences::default();

        assert_eq!(
            prefs.mcp_shared_idle_shutdown,
            McpSharedIdleShutdown::FiveMinutes
        );

        prefs.apply_patch(AppPreferencesPatch {
            mcp_shared_idle_shutdown: Some(McpSharedIdleShutdown::Immediate),
            ..AppPreferencesPatch::default()
        });

        assert_eq!(
            prefs.mcp_shared_idle_shutdown,
            McpSharedIdleShutdown::Immediate
        );

        let mut legacy_json =
            serde_json::to_value(AppPreferences::default()).expect("serialize default preferences");

        legacy_json
            .as_object_mut()
            .expect("preferences object")
            .remove("mcpSharedIdleShutdown");

        let legacy: AppPreferences =
            serde_json::from_value(legacy_json).expect("deserialize legacy preferences");

        assert_eq!(
            legacy.mcp_shared_idle_shutdown,
            McpSharedIdleShutdown::FiveMinutes
        );
    }
}
