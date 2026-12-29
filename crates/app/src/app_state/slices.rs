//! Narrow read-only projection slices derived from `AppState` for view-level redraw isolation.

use std::collections::BTreeMap;

use nmd_base::id::{BotId, ChatId, ProviderId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::state::ChatWidthPreference;
use nmd_protocol::terminal::{TerminalProfile, TerminalProfileIcon};
use nmd_protocol::workspace::ExternalChatSyncStatus;
use nmd_storage::preferences::{
    BusySubmitBehavior, SendShortcut, StatusBarItemConfig, normalize_status_bar_items,
};
use nmd_storage::records::WorkspaceConfig;
use nmd_terminal::{find_terminal_profile, resolve_effective_default_profile};

use crate::app_state::AppState;
use crate::app_state::models::{
    ActiveSurface, ChatSummary, FeedBadgeCounts, TerminalRuntimeState, TerminalSummary,
    count_closable_workspace_tabs, count_hibernatable_workspace_tabs, terminal_display_title,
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
    pub feed_badges: FeedBadgeCounts,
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
    pub bots_enabled: bool,
}

impl SidebarSlice {
    pub fn closable_tab_count(&self, workspace_id: &WorkspaceId) -> usize {
        count_closable_workspace_tabs(workspace_id, &self.chats, &self.terminals)
    }

    pub fn hibernatable_tab_count(&self, workspace_id: &WorkspaceId) -> usize {
        count_hibernatable_workspace_tabs(workspace_id, &self.chats, &self.terminals)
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
            sidebar_open: self.layout.sidebar_open,
            sidebar_width_px: self.layout.sidebar_width.round() as u32,
            active_surface: self.sel.surface,
        }
    }

    pub fn topbar_slice(&self) -> TopbarSlice {
        let active_chat = self.active_chat();
        let active_terminal = self.active_terminal();

        let (active_terminal_display_title, active_terminal_profile_icon) =
            active_terminal.map_or((None, None), |term| {
                let merged = self.merged_terminal_profiles();
                let resolved = terminal_display_title(term, &merged, "");
                let title = (!resolved.trim().is_empty()).then_some(resolved);
                let icon =
                    find_terminal_profile(&merged, term.profile_id.as_deref()).map(|p| p.icon);
                (title, icon)
            });

        TopbarSlice {
            sidebar_open: self.layout.sidebar_open,
            sidebar_width_px: self.layout.sidebar_width.round() as u32,
            workspace_id: self.sel.workspace_id.clone(),
            workspace_name: self.active_workspace().map(|ws| ws.name.clone()),
            chat_id: active_chat.map(|chat| chat.chat_id.clone()),
            chat_title: active_chat.map(|chat| chat.title.clone()),
            active_chat_bot_id: if self.cfg.prefs.bots_enabled {
                active_chat.and_then(|chat| self.chat_bot_id(&chat.chat_id))
            } else {
                None
            },
            active_chat_hibernated: active_chat.is_some_and(|chat| chat.hibernated),
            active_chat_drawer_open: active_chat
                .and_then(|chat| self.chat_drawer(&chat.chat_id))
                .is_some_and(TerminalSummary::is_drawer_open),
            active_chat_right_panel_open: active_chat
                .is_some_and(|chat| self.is_right_panel_open(&chat.chat_id)),
            active_terminal: active_terminal.map(|t| TopbarTerminalSummary {
                id: t.id.clone(),
                hibernated: t.is_hibernated(),
                state: t.state.clone(),
                cols: t.cols,
                rows: t.rows,
                uses_conpty: t.uses_conpty,
            }),
            active_terminal_display_title,
            active_terminal_profile_icon,
            active_surface: self.sel.surface,
            can_go_back: self.sel.nav.can_go_back(),
            can_go_forward: self.sel.nav.can_go_forward(),
        }
    }

    /// Returns whether `chat` belongs in the standard workspace Sidebar and Task Feed surfaces.
    pub fn is_feed_visible_chat(&self, chat: &ChatSummary) -> bool {
        chat.bot_id.is_none() && !self.is_bot_home_workspace(&chat.workspace_id)
    }

    /// Iterates open main chats visible in both the Sidebar Workspaces tree and the Task Feed.
    pub fn feed_visible_chats(&self) -> impl Iterator<Item = &ChatSummary> {
        self.chats
            .iter()
            .filter(|chat| self.is_feed_visible_chat(chat))
    }

    /// Computes unified Task Feed badge counts from [`Self::feed_visible_chats`].
    pub fn feed_badge_counts(&self) -> FeedBadgeCounts {
        FeedBadgeCounts::from_chats(self.feed_visible_chats())
    }

    pub fn sidebar_slice(&self) -> SidebarSlice {
        let providers = self
            .cfg
            .providers
            .iter()
            .map(|p| SidebarProviderSummary {
                id: p.id.clone(),
                name: p.name.clone(),
                ty: p.ty(),
                icon: p.icon.clone(),
                accent_color: p.accent_color.clone(),
                enabled: p.enabled,
            })
            .collect();

        let terminals = self
            .terminals
            .iter()
            .filter(|t| t.is_workspace_tab())
            .cloned()
            .collect();

        let terminal_profiles = self.merged_terminal_profiles();

        let default_terminal_profile_id = resolve_effective_default_profile(
            &terminal_profiles,
            self.cfg.prefs.terminal.default_profile_id.as_ref(),
        )
        .map(|p| p.id.clone());

        let chats: Vec<ChatSummary> = self.feed_visible_chats().cloned().collect();
        let feed_badges = self.feed_badge_counts();

        SidebarSlice {
            workspaces: self.workspaces.clone(),
            collapsed_workspaces: self.layout.collapsed_ws.clone(),
            chats,
            feed_badges,
            terminals,
            workspace_tab_order: self.layout.tab_order.clone(),
            providers,
            default_provider_id: self.cfg.prefs.default_provider_id.clone(),
            terminal_profiles,
            default_terminal_profile_id,
            active_workspace_id: self.sel.workspace_id.clone(),
            active_chat_id: self.sel.chat_id.clone(),
            active_terminal_id: self.sel.terminal_id.clone(),
            active_surface: self.sel.surface,
            bots_enabled: self.cfg.prefs.bots_enabled,
        }
    }

    pub fn active_content_slice(&self) -> ActiveContentSlice {
        let active_chat = self.active_chat().cloned();
        let active_chat_drawer = active_chat
            .as_ref()
            .and_then(|c| self.chat_drawer(&c.chat_id))
            .cloned();
        let parent_chat = active_chat
            .as_ref()
            .and_then(|c| c.parent_chat_id.as_ref())
            .and_then(|id| self.chat_ref(id));
        let prefs = &self.cfg.prefs;

        let active_chat_external_sync = prefs
            .monitor_external_session_changes
            .then(|| {
                active_chat
                    .as_ref()
                    .and_then(|c| self.external_sync_statuses.get(&c.chat_id))
                    .cloned()
            })
            .flatten();

        ActiveContentSlice {
            active_surface: self.sel.surface,
            active_workspace: self.active_workspace().cloned(),
            provider_name: active_chat
                .as_ref()
                .and_then(|c| self.provider_by_id(&c.provider_id))
                .map(|p| p.name.clone()),
            active_chat,
            active_terminal: self.active_terminal().cloned(),
            active_chat_drawer,
            terminal_drawer_height: self.layout.drawer_height,
            terminal_prefs_revision: self.revs.terminal_prefs,
            active_chat_external_sync,
            monitor_external_session_changes: prefs.monitor_external_session_changes,
            auto_load_external_images: prefs.auto_load_external_images,
            parent_chat_title: parent_chat.map(|c| c.title.clone()),
            parent_chat_available: parent_chat.is_some(),
            providers_revision: self.revs.providers,
            chat_width: prefs.chat_width,
            runtime_ready: self.host.runtime_ready,
            runtime_error: self.host.runtime_error.clone(),
            cached_background_views: self.sel.bg_views.len(),
            pending_jump_revision: self.revs.pending_jump,
        }
    }

    pub fn composer_prefs_slice(&self) -> ComposerPrefsSlice {
        let prefs = &self.cfg.prefs;

        ComposerPrefsSlice {
            send_shortcut: prefs.send_shortcut,
            busy_submit_behavior: prefs.busy_submit_behavior,
            merge_provider_skills_in_slash: prefs.merge_provider_skills_in_slash,
            chat_width: prefs.chat_width,
            providers_revision: self.revs.providers,
        }
    }

    pub fn status_bar_prefs_slice(&self) -> StatusBarPrefsSlice {
        StatusBarPrefsSlice {
            items: normalize_status_bar_items(&self.cfg.prefs.status_bar_items),
            chat_width: self.cfg.prefs.chat_width,
        }
    }
}
