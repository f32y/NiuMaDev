//! Desktop-only persisted UI layout state and frame-rate stream coalescing policy.

use std::collections::BTreeMap;
use std::time::Duration;

use nmd_protocol::chat::StoredComposerDraft;
use nmd_protocol::id::{ChatId, TerminalId, WorkspaceId};
use nmd_protocol::state::{AppPreferences, AppPreferencesPatch, FrameRateLimit};
use nmd_protocol::terminal::{
    DEFAULT_TERMINAL_DRAWER_HEIGHT, MAX_TERMINAL_DRAWER_HEIGHT, MIN_TERMINAL_DRAWER_HEIGHT,
};
use nmd_protocol::utils::deserialize_double_option;
use nmd_storage::{DbRead, DbWrite, StorageError};
use serde::{Deserialize, Serialize};

pub const DESKTOP_UI_STATE_KEY: &str = "desktop_ui";

pub const DEFAULT_SIDEBAR_WIDTH: u32 = 268;
pub const MIN_SIDEBAR_WIDTH: u32 = 160;
pub const MAX_SIDEBAR_WIDTH: u32 = 640;

pub const HIDDEN_PUBLISHER_COALESCE_MS: u64 = 150;

pub fn publisher_coalesce_ms_for_display(
    limit: FrameRateLimit,
    display_refresh_interval: Option<Duration>,
) -> u64 {
    match limit {
        FrameRateLimit::Vsync => display_refresh_interval
            .map_or(16, |interval| interval.as_millis() as u64)
            .clamp(4, 16),
        FrameRateLimit::Fps144 => 6,
        FrameRateLimit::Fps120 => 8,
        FrameRateLimit::Fps60 => 16,
        FrameRateLimit::Fps30 => 33,
    }
}

pub fn effective_coalesce_ms(
    limit: FrameRateLimit,
    window_visible: bool,
    display_refresh_interval: Option<Duration>,
) -> u64 {
    if !window_visible {
        HIDDEN_PUBLISHER_COALESCE_MS
    } else {
        publisher_coalesce_ms_for_display(limit, display_refresh_interval)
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
pub struct PersistedAppState {
    pub preferences: AppPreferences,
    pub desktop_ui: DesktopUiState,
    pub drafts: BTreeMap<ChatId, StoredComposerDraft>,
}

pub fn load_desktop_ui_state(db: &DbRead<'_>) -> Result<DesktopUiState, StorageError> {
    db.get_app_state_merged(DESKTOP_UI_STATE_KEY, create_default_desktop_ui_state())
}

pub fn load_persisted_app_state(db: &DbRead<'_>) -> Result<PersistedAppState, StorageError> {
    Ok(PersistedAppState {
        preferences: db.get_preferences()?,
        desktop_ui: load_desktop_ui_state(db)?,
        drafts: db.list_drafts()?,
    })
}

pub fn patch_persisted_app_state(
    db: &mut DbWrite<'_>,
    preferences_patch: Option<AppPreferencesPatch>,
    desktop_ui_patch: Option<DesktopUiStatePatch>,
    updated_at_ms: u64,
) -> Result<(), StorageError> {
    db.transaction(|tx| {
        if let Some(patch) = preferences_patch {
            let _ = tx.patch_preferences(patch, updated_at_ms)?;
        }

        if let Some(patch) = desktop_ui_patch {
            let _ = tx.update_app_state_json(
                DESKTOP_UI_STATE_KEY,
                create_default_desktop_ui_state(),
                updated_at_ms,
                |ui| ui.apply_patch(patch),
            )?;
        }

        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nmd_protocol::state::FrameRateLimit;

    use super::{
        DesktopUiState, DesktopUiStatePatch, HIDDEN_PUBLISHER_COALESCE_MS, effective_coalesce_ms,
        publisher_coalesce_ms_for_display,
    };

    #[test]
    fn frame_rate_limit_coalesce_covers_display_rates_and_hidden_state() {
        let hz_144 = Some(Duration::from_secs(1) / 144);
        let hz_120 = Some(Duration::from_secs(1) / 120);
        let hz_60 = Some(Duration::from_secs(1) / 60);
        let hz_240 = Some(Duration::from_secs(1) / 240);

        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, hz_144),
            6
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, hz_120),
            8
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, hz_60),
            16
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, hz_240),
            4
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Vsync, None),
            16
        );

        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Fps144, hz_60),
            6
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Fps120, hz_60),
            8
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Fps60, hz_144),
            16
        );
        assert_eq!(
            publisher_coalesce_ms_for_display(FrameRateLimit::Fps30, hz_144),
            33
        );

        for variant in FrameRateLimit::ALL {
            assert_eq!(
                effective_coalesce_ms(*variant, false, hz_144),
                HIDDEN_PUBLISHER_COALESCE_MS
            );
            assert_eq!(
                effective_coalesce_ms(*variant, true, hz_144),
                publisher_coalesce_ms_for_display(*variant, hz_144)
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
