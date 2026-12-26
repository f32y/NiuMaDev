//! Persisted desktop application preferences schema, defaults, and patch application.

use std::collections::{BTreeMap, HashSet};

use nmd_base::id::{ProviderId, ThemeId};
use nmd_base::utils::default_true;
use nmd_base::{FieldPatch, define_patch};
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
use crate::theme::{DEFAULT_THEME_ID, DiffPalettePreference, is_safe_css_color};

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

pub fn normalize_code_theme_preference(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        "follow-theme".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn normalize_accent_color_preference(raw: &str) -> Option<String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    if is_safe_css_color(trimmed) {
        return Some(trimmed.to_string());
    }

    if !trimmed.starts_with('#') {
        let prefixed = format!("#{trimmed}");
        if is_safe_css_color(&prefixed) {
            return Some(prefixed);
        }
    }

    None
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

fn default_transcript_font_size() -> f32 {
    TRANSCRIPT_FONT_SIZE_DEFAULT
}

define_patch! {
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct AppPreferencesPatch for AppPreferences {
        pub locale: opt LocalePreference,
        pub theme: opt ThemePreference,
        pub theme_contrast: opt ThemeContrastPreference,
        pub light_theme_id: opt ThemeId,
        pub dark_theme_id: opt ThemeId,
        pub accent_color: field String => |value: String| {
            normalize_accent_color_preference(&value)
        },
        pub code_theme: opt String => |value: String| {
            normalize_code_theme_preference(&value)
        },
        pub diff_palette: opt DiffPalettePreference,
        pub default_provider_id: opt ProviderId,
        pub send_shortcut: opt SendShortcut,
        pub busy_submit_behavior: opt BusySubmitBehavior,
        #[serde(alias = "codexMergeSkillsInSlash")]
        pub merge_provider_skills_in_slash: opt bool,
        pub ui_font_family: field String => |value: String| {
            normalize_font_family_preference(Some(value.as_str()))
        },
        pub mono_font_family: field String => |value: String| {
            normalize_font_family_preference(Some(value.as_str()))
        },
        pub font_antialiasing: opt FontAntialiasing,
        pub chat_font_family: field String => |value: String| {
            normalize_font_family_preference(Some(value.as_str()))
        },
        pub font_size: opt f32 => |value: f32| clamp_chat_font_size(f64::from(value)),
        pub transcript_font_size: opt f32 => |value: f32| {
            clamp_transcript_font_size(f64::from(value))
        },
        pub chat_width: opt ChatWidthPreference,
        pub status_bar_items: opt Vec<StatusBarItemConfig> => |items: Vec<StatusBarItemConfig>| {
            normalize_status_bar_items(&items)
        },
        pub reduce_motion: opt bool,
        pub frame_rate_limit: opt FrameRateLimit,
        pub confirm_before_close_tab: opt bool,
        pub confirm_before_close_window: opt bool,
        pub auto_pre_trust_workspaces: opt bool,
        pub monitor_external_session_changes: opt bool,
        pub auto_load_external_images: opt bool,
        pub notify_on_approval: opt bool,
        pub notify_on_turn_complete: opt bool,
        pub notify_show_output_preview: opt bool,
        pub notify_mobile_push: opt bool,
        pub notify_mobile_push_quiet_hours: nested MobilePushQuietHoursPatch,
        pub auto_check_updates: opt bool,
        pub update_channel: opt UpdateChannel,
        pub keybindings: opt BTreeMap<String, Option<String>>,
        pub quota_display_mode: opt QuotaDisplayMode,
        pub mcp_shared_idle_shutdown: opt McpSharedIdleShutdown,
        pub terminal: nested TerminalPreferencesPatch,
    }
}

impl AppPreferencesPatch {
    pub fn apply_to(self, target: &mut AppPreferences) {
        target.apply_patch(self);
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::FieldPatch;

    use super::{
        AppPreferences, AppPreferencesPatch, normalize_accent_color_preference,
        normalize_code_theme_preference,
    };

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

    #[test]
    fn preferences_patch_normalizes_code_theme_and_accent_color() {
        assert_eq!(normalize_code_theme_preference("   "), "follow-theme");
        assert_eq!(
            normalize_code_theme_preference("  github-dark  "),
            "github-dark"
        );
        assert_eq!(
            normalize_accent_color_preference(" 2563eb ").as_deref(),
            Some("#2563eb")
        );
        assert_eq!(
            normalize_accent_color_preference("#3b82f6").as_deref(),
            Some("#3b82f6")
        );
        assert_eq!(
            normalize_accent_color_preference("rgb(37, 99, 235)").as_deref(),
            Some("rgb(37, 99, 235)")
        );
        assert_eq!(normalize_accent_color_preference("not-a-color"), None);
        assert_eq!(normalize_accent_color_preference("   "), None);

        let mut prefs = AppPreferences::default();

        AppPreferencesPatch {
            code_theme: Some("  one-dark  ".to_string()),
            accent_color: FieldPatch::Set("0ea5e9".to_string()),
            ..AppPreferencesPatch::default()
        }
        .apply_to(&mut prefs);

        assert_eq!(prefs.code_theme, "one-dark");
        assert_eq!(prefs.accent_color.as_deref(), Some("#0ea5e9"));

        AppPreferencesPatch {
            code_theme: Some("   ".to_string()),
            accent_color: FieldPatch::Set("invalid".to_string()),
            ..AppPreferencesPatch::default()
        }
        .apply_to(&mut prefs);

        assert_eq!(prefs.code_theme, "follow-theme");
        assert_eq!(prefs.accent_color, None);
    }
}
