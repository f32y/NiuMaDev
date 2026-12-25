//! Narrow read-only projection slices derived from `AppState` for view-level redraw isolation.

use std::collections::BTreeMap;

use nmd_base::id::{BotId, ChatId, ProviderId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use nmd_protocol::terminal::{TerminalProfile, TerminalProfileIcon};
use nmd_protocol::workspace::ExternalChatSyncStatus;
use nmd_storage::preferences::{
    BusySubmitBehavior, SendShortcut, StatusBarItemConfig, normalize_status_bar_items,
};
use nmd_storage::records::WorkspaceConfig;
use nmd_terminal::{find_terminal_profile, resolve_effective_default_profile};

use super::AppState;
use super::models::{
    ActiveSurface, ChatSummary, TerminalRuntimeState, TerminalSummary,
    count_closable_workspace_tabs, terminal_display_title,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellLayoutSlice {
    pub sidebar_open: bool,
    pub sidebar_width_px: u32,
    pub active_surface: ActiveSurface,
}

/// Minimal terminal chrome metadata projected to `TopbarView` so OSC title/CWD/busy churn
/// does not trigger topbar re-renders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopbarTerminalSummary {
    pub id: TerminalId,
    pub hibernated: bool,
    pub state: TerminalRuntimeState,
    pub cols: u16,
    pub rows: u16,
    pub uses_conpty: bool,
}

/// Narrow projection observed by `TopbarView` so background chat/terminal updates cause zero topbar redraws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopbarSlice {
    pub sidebar_open: bool,
    pub sidebar_width_px: u32,
    pub workspace_id: Option<WorkspaceId>,
    pub workspace_name: Option<String>,
    pub chat_id: Option<ChatId>,
    pub chat_title: Option<String>,
    pub active_chat_bot_id: Option<BotId>,
    pub active_chat_hibernated: bool,
    pub active_chat_drawer_open: bool,
    pub active_chat_right_panel_open: bool,
    pub active_terminal: Option<TopbarTerminalSummary>,
    pub active_terminal_display_title: Option<String>,
    pub active_terminal_profile_icon: Option<TerminalProfileIcon>,
    pub active_surface: ActiveSurface,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

/// Lightweight provider visual metadata projected to `SidebarView` for row icons and `NewTabMenu`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarProviderSummary {
    pub id: ProviderId,
    pub name: String,
    pub ty: ProviderType,
    pub icon: String,
    pub accent_color: Option<String>,
    pub enabled: bool,
}

/// Narrow projection observed by `SidebarView`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarSlice {
    pub workspaces: Vec<WorkspaceConfig>,
    pub collapsed_workspaces: Vec<WorkspaceId>,
    pub chats: Vec<ChatSummary>,
    pub terminals: Vec<TerminalSummary>,
    pub workspace_tab_order: BTreeMap<WorkspaceId, Vec<String>>,
    pub providers: Vec<SidebarProviderSummary>,
    pub default_provider_id: ProviderId,
    pub terminal_profiles: Vec<TerminalProfile>,
    pub default_terminal_profile_id: Option<TerminalProfileId>,
    pub active_workspace_id: Option<WorkspaceId>,
    pub active_chat_id: Option<ChatId>,
    pub active_terminal_id: Option<TerminalId>,
    pub active_surface: ActiveSurface,
}

impl SidebarSlice {
    pub fn closable_tab_count(&self, workspace_id: &WorkspaceId) -> usize {
        count_closable_workspace_tabs(workspace_id, &self.chats, &self.terminals)
    }
}

/// Narrow projection observed by `WorkspaceView` so background chat/terminal status updates cause zero redraws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveContentSlice {
    pub active_surface: ActiveSurface,
    pub active_workspace: Option<WorkspaceConfig>,
    pub active_chat: Option<ChatSummary>,
    pub active_terminal: Option<TerminalSummary>,
    pub active_chat_drawer: Option<TerminalSummary>,
    pub terminal_drawer_height: u32,
    pub terminal_prefs_revision: u64,
    pub active_chat_external_sync: Option<ExternalChatSyncStatus>,
    pub monitor_external_session_changes: bool,
    pub auto_load_external_images: bool,
    pub parent_chat_title: Option<String>,
    pub parent_chat_available: bool,
    pub provider_name: Option<String>,
    pub providers_revision: u64,
    pub chat_width: ChatWidthPreference,
    pub frame_rate_limit: FrameRateLimit,
    pub runtime_ready: bool,
    pub runtime_error: Option<String>,
    pub cached_background_views: usize,
    pub pending_jump_revision: u64,
}

/// Narrow projection observed by `ComposerView` for user input preferences and provider list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerPrefsSlice {
    pub send_shortcut: SendShortcut,
    pub busy_submit_behavior: BusySubmitBehavior,
    pub merge_provider_skills_in_slash: bool,
    pub chat_width: ChatWidthPreference,
    pub providers_revision: u64,
}

/// Narrow projection observed by `StatusBar` for metric visibility toggles and column width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusBarPrefsSlice {
    pub items: Vec<StatusBarItemConfig>,
    pub chat_width: ChatWidthPreference,
}

impl AppState {
    pub fn shell_layout_slice(&self) -> ShellLayoutSlice {
        ShellLayoutSlice {
            sidebar_open: self.sidebar_open,
            sidebar_width_px: self.sidebar_width.round() as u32,
            active_surface: self.active_surface,
        }
    }

    pub fn topbar_slice(&self) -> TopbarSlice {
        let workspace_name = self.active_workspace().map(|ws| ws.name.clone());
        let active_chat = self.active_chat();
        let active_terminal = self.active_terminal();

        let (active_terminal_display_title, active_terminal_profile_icon) =
            if let Some(term) = active_terminal {
                let merged_profiles = self.merged_terminal_profiles();

                let title = terminal_display_title(term, &merged_profiles, "Terminal");
                let icon = find_terminal_profile(&merged_profiles, term.profile_id.as_deref())
                    .map(|profile| profile.icon);
                (Some(title), icon)
            } else {
                (None, None)
            };

        let active_chat_drawer_open = active_chat
            .and_then(|chat| self.chat_drawer(&chat.chat_id))
            .is_some_and(TerminalSummary::is_drawer_open);
        let active_chat_right_panel_open =
            active_chat.is_some_and(|chat| self.is_right_panel_open(&chat.chat_id));
        let active_chat_bot_id = active_chat.and_then(|chat| self.chat_bot_id(&chat.chat_id));

        TopbarSlice {
            sidebar_open: self.sidebar_open,
            sidebar_width_px: self.sidebar_width.round() as u32,
            workspace_id: self.active_workspace_id.clone(),
            workspace_name,
            chat_id: active_chat.map(|chat| chat.chat_id.clone()),
            chat_title: active_chat.map(|chat| chat.title.clone()),
            active_chat_bot_id,
            active_chat_hibernated: active_chat.is_some_and(|chat| chat.hibernated),
            active_chat_drawer_open,
            active_chat_right_panel_open,
            active_terminal: active_terminal.map(|term| TopbarTerminalSummary {
                id: term.id.clone(),
                hibernated: term.hibernated,
                state: term.state,
                cols: term.cols,
                rows: term.rows,
                uses_conpty: term.uses_conpty,
            }),
            active_terminal_display_title,
            active_terminal_profile_icon,
            active_surface: self.active_surface,
            can_go_back: self.nav_history.can_go_back(),
            can_go_forward: self.nav_history.can_go_forward(),
        }
    }

    pub fn sidebar_slice(&self) -> SidebarSlice {
        let providers: Vec<SidebarProviderSummary> = self
            .providers
            .iter()
            .map(|provider| SidebarProviderSummary {
                id: provider.id.clone(),
                name: provider.name.clone(),
                ty: provider.ty(),
                icon: provider.icon.clone(),
                accent_color: provider.accent_color.clone(),
                enabled: provider.enabled,
            })
            .collect();

        let terminals: Vec<TerminalSummary> = self
            .terminals
            .iter()
            .filter(|term| term.is_workspace_tab())
            .cloned()
            .collect();

        let terminal_profiles = self.merged_terminal_profiles();

        let default_terminal_profile_id = resolve_effective_default_profile(
            &terminal_profiles,
            self.preferences.terminal.default_profile_id.as_ref(),
        )
        .map(|profile| profile.id.clone());

        let chats: Vec<ChatSummary> = self
            .chats
            .iter()
            .filter(|chat| chat.bot_id.is_none() && !self.is_bot_home_workspace(&chat.workspace_id))
            .cloned()
            .collect();

        SidebarSlice {
            workspaces: self.workspaces.clone(),
            collapsed_workspaces: self.collapsed_workspaces.clone(),
            chats,
            terminals,
            workspace_tab_order: self.workspace_tab_order.clone(),
            providers,
            default_provider_id: self.preferences.default_provider_id.clone(),
            terminal_profiles,
            default_terminal_profile_id,
            active_workspace_id: self.active_workspace_id.clone(),
            active_chat_id: self.active_chat_id.clone(),
            active_terminal_id: self.active_terminal_id.clone(),
            active_surface: self.active_surface,
        }
    }

    pub fn active_content_slice(&self) -> ActiveContentSlice {
        let active_chat = self.active_chat().cloned();
        let active_terminal = self.active_terminal().cloned();
        let active_chat_drawer = active_chat
            .as_ref()
            .and_then(|chat| self.chat_drawer(&chat.chat_id))
            .cloned();

        let parent_chat = active_chat
            .as_ref()
            .and_then(|chat| chat.parent_chat_id.as_ref())
            .and_then(|parent_id| self.chats.iter().find(|chat| &chat.chat_id == parent_id));
        let parent_chat_available = parent_chat.is_some();
        let parent_chat_title = parent_chat.map(|chat| chat.title.clone());
        let provider_name = active_chat
            .as_ref()
            .and_then(|chat| self.provider_by_id(&chat.provider_id))
            .map(|provider| provider.name.clone());

        let active_chat_external_sync = if self.preferences.monitor_external_session_changes {
            active_chat
                .as_ref()
                .and_then(|chat| self.external_sync_statuses.get(&chat.chat_id))
                .cloned()
        } else {
            None
        };

        ActiveContentSlice {
            active_surface: self.active_surface,
            active_workspace: self.active_workspace().cloned(),
            active_chat,
            active_terminal,
            active_chat_drawer,
            terminal_drawer_height: self.terminal_drawer_height,
            terminal_prefs_revision: self.terminal_prefs_revision,
            active_chat_external_sync,
            monitor_external_session_changes: self.preferences.monitor_external_session_changes,
            auto_load_external_images: self.preferences.auto_load_external_images,
            parent_chat_title,
            parent_chat_available,
            provider_name,
            providers_revision: self.providers_revision,
            chat_width: self.preferences.chat_width,
            frame_rate_limit: self.preferences.frame_rate_limit,
            runtime_ready: self.runtime_ready,
            runtime_error: self.runtime_error.clone(),
            cached_background_views: self.background_views.len(),
            pending_jump_revision: self.pending_jump_revision,
        }
    }

    pub fn composer_prefs_slice(&self) -> ComposerPrefsSlice {
        ComposerPrefsSlice {
            send_shortcut: self.preferences.send_shortcut,
            busy_submit_behavior: self.preferences.busy_submit_behavior,
            merge_provider_skills_in_slash: self.preferences.merge_provider_skills_in_slash,
            chat_width: self.preferences.chat_width,
            providers_revision: self.providers_revision,
        }
    }

    pub fn status_bar_prefs_slice(&self) -> StatusBarPrefsSlice {
        StatusBarPrefsSlice {
            items: normalize_status_bar_items(&self.preferences.status_bar_items),
            chat_width: self.preferences.chat_width,
        }
    }
}
