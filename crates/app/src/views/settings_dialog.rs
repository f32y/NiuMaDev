//! Two-column modal Settings dialog backed by persisted `AppPreferences`, specialized section
//! panels, and runtime/storage diagnostics.

use std::fmt::Display;
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(test)]
use gpui::point;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, div, px,
};
use nmd_base::format::format_iec_bytes;
use nmd_i18n::{UiLocale, tr};
use nmd_platform::memory::MemorySnapshot;
#[cfg(windows)]
use nmd_platform::shell_integration::{
    is_shell_integration_registered, register_shell_integration, unregister_shell_integration,
};
use nmd_protocol::state::FrameRateLimit;
use nmd_storage::preferences::{BusySubmitBehavior, SendShortcut};
use nmd_ui::{
    ActiveTheme, Badge, Button, Icon, IconButton, IconName, Kbd, ModalDialog,
    OVERLAY_PRIORITY_DIALOG, ScrollArea, Select, SelectAlign, SelectOption, SettingGroup,
    SettingRow, Theme, UiSize, UiTone, dismiss_active_select, ensure_system_fonts_loaded,
};
#[cfg(windows)]
use nmd_ui::{Disableable, ToggleSwitch};
#[cfg(windows)]
use tracing::warn;

use super::ShellOverlayState;
use super::settings_about::AboutSettingsPanel;
use super::settings_appearance::AppearanceSettingsPanel;
use super::settings_chat_recap::ChatRecapSettingsPanel;
use super::settings_helpers::{OverlayToastExt, enum_segmented_control, pref_toggle_row};
use super::settings_mcp::McpSettingsPanel;
use super::settings_memory_panel::MemoryDiagnosticsPanel;
use super::settings_notifications::{NotificationsPanelEvent, NotificationsSettingsPanel};
use super::settings_providers::ProvidersSettingsPanel;
use super::settings_remote::RemoteSettingsPanel;
use super::settings_sessions::ExternalSessionsSettingsPanel;
use super::settings_shortcuts::ShortcutsSettingsPanel;
use super::settings_terminal::TerminalSettingsPanel;
use super::settings_token_stats::TokenStatsSettingsPanel;
use super::settings_usage::UsageSettingsPanel;
use super::settings_workspaces::WorkspacesSettingsPanel;
use super::shell_overlays::SettingsTarget;
use super::workspace_view::WorkspaceView;
#[cfg(windows)]
use crate::app_identity::APP_SHELL_INTEGRATION_SPEC;
use crate::app_runtime::StorageDiagnosticsSnapshot;
use crate::app_state::AppState;
use crate::memory::{format_mib, reclaim_unused_memory};
use crate::shortcuts::{ACTION_NAV_OPEN_SETTINGS, send_shortcut_label, shortcut_display_label};
use crate::update::UpdaterController;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum SettingsSection {
    #[default]
    General,
    Appearance,
    Notifications,
    Shortcuts,
    Workspaces,
    Terminal,
    Remote,
    Providers,
    Sessions,
    Mcp,
    ChatRecap,
    TokenStats,
    Usage,
    Diagnostics,
    About,
}

impl SettingsSection {
    const TOP_SECTIONS: &[Self] = &[
        Self::General,
        Self::Appearance,
        Self::Notifications,
        Self::Shortcuts,
        Self::Workspaces,
        Self::Terminal,
        Self::Remote,
    ];

    const AGENT_SECTIONS: &[Self] = &[
        Self::Providers,
        Self::Sessions,
        Self::Mcp,
        Self::ChatRecap,
        Self::TokenStats,
        Self::Usage,
    ];

    const BOTTOM_SECTIONS: &[Self] = &[Self::Diagnostics, Self::About];

    const fn is_agent_child(self) -> bool {
        matches!(
            self,
            Self::Providers
                | Self::Sessions
                | Self::Mcp
                | Self::ChatRecap
                | Self::TokenStats
                | Self::Usage
        )
    }

    const fn is_full_bleed(self) -> bool {
        matches!(self, Self::Providers | Self::Sessions | Self::Workspaces)
    }

    const fn icon(self) -> IconName {
        match self {
            Self::General => IconName::SlidersHorizontal,
            Self::Appearance => IconName::Palette,
            Self::Notifications => IconName::Bell,
            Self::Shortcuts => IconName::Keyboard,
            Self::Workspaces => IconName::Folder,
            Self::Terminal => IconName::Terminal,
            Self::Remote => IconName::Globe,
            Self::Providers => IconName::Layers,
            Self::Usage => IconName::Gauge,
            Self::ChatRecap => IconName::CalendarDays,
            Self::TokenStats => IconName::BarChart3,
            Self::Sessions => IconName::History,
            Self::Mcp => IconName::Wrench,
            Self::Diagnostics => IconName::Cpu,
            Self::About => IconName::Info,
        }
    }

    fn label(self, cx: &App) -> SharedString {
        match self {
            Self::General => tr!(cx, "settings.general"),
            Self::Appearance => tr!(cx, "settings.appearance"),
            Self::Notifications => tr!(cx, "settings.notifications"),
            Self::Shortcuts => tr!(cx, "settings.shortcuts"),
            Self::Workspaces => tr!(cx, "settings.workspaces"),
            Self::Terminal => tr!(cx, "settings.terminal"),
            Self::Remote => tr!(cx, "settings.remote"),
            Self::Providers => tr!(cx, "settings.providers"),
            Self::Usage => tr!(cx, "settings.usage"),
            Self::ChatRecap => tr!(cx, "settings.chat_recap"),
            Self::TokenStats => tr!(cx, "settings.token_stats"),
            Self::Sessions => tr!(cx, "settings.sessions"),
            Self::Mcp => tr!(cx, "settings.mcp"),
            Self::Diagnostics => tr!(cx, "settings.diagnostics"),
            Self::About => tr!(cx, "settings.about"),
        }
    }
}

/// Uniform lifecycle hooks implemented by every section panel hosted in `SettingsDialog`.
trait SettingsPanel: Sized + 'static {
    fn on_panel_activated(&mut self, _cx: &mut Context<Self>) {}

    fn on_panel_deactivated(&mut self, _cx: &mut Context<Self>) {}

    fn flush_panel_pending_saves(&mut self, _cx: &mut Context<Self>) {}

    fn close_panel_transient_popovers(&mut self, _cx: &mut Context<Self>) {}

    fn dismiss_panel_submodal(&mut self, _cx: &mut Context<Self>) -> bool {
        false
    }
}

impl SettingsPanel for AppearanceSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn close_panel_transient_popovers(&mut self, cx: &mut Context<Self>) {
        self.close_transient_popovers(cx);
    }

    fn dismiss_panel_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        self.has_active_submodal(cx) && self.dismiss_active_submodal(cx)
    }
}

impl SettingsPanel for NotificationsSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn flush_panel_pending_saves(&mut self, cx: &mut Context<Self>) {
        self.flush_pending_saves(cx);
    }
}

impl SettingsPanel for ShortcutsSettingsPanel {
    fn close_panel_transient_popovers(&mut self, cx: &mut Context<Self>) {
        self.close_transient_popovers(cx);
    }

    fn dismiss_panel_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        self.has_active_submodal() && self.dismiss_active_submodal(cx)
    }
}

impl SettingsPanel for WorkspacesSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn close_panel_transient_popovers(&mut self, cx: &mut Context<Self>) {
        self.close_transient_popovers(cx);
    }

    fn dismiss_panel_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        self.has_active_submodal() && self.dismiss_active_submodal(cx)
    }
}

impl SettingsPanel for TerminalSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }
}

impl SettingsPanel for RemoteSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn on_panel_deactivated(&mut self, _cx: &mut Context<Self>) {
        self.on_deactivated();
    }
}

impl SettingsPanel for ProvidersSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn flush_panel_pending_saves(&mut self, cx: &mut Context<Self>) {
        self.flush_pending_saves(cx);
    }

    fn dismiss_panel_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        self.has_active_submodal() && self.dismiss_active_submodal(cx)
    }
}

impl SettingsPanel for UsageSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn on_panel_deactivated(&mut self, _cx: &mut Context<Self>) {
        self.on_deactivated();
    }
}

impl SettingsPanel for ChatRecapSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn on_panel_deactivated(&mut self, _cx: &mut Context<Self>) {
        self.on_deactivated();
    }
}

impl SettingsPanel for TokenStatsSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn on_panel_deactivated(&mut self, _cx: &mut Context<Self>) {
        self.on_deactivated();
    }
}

impl SettingsPanel for ExternalSessionsSettingsPanel {}

impl SettingsPanel for McpSettingsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn dismiss_panel_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        self.has_active_submodal() && self.dismiss_active_submodal(cx)
    }
}

impl SettingsPanel for MemoryDiagnosticsPanel {
    fn on_panel_activated(&mut self, cx: &mut Context<Self>) {
        self.on_activated(cx);
    }

    fn on_panel_deactivated(&mut self, _cx: &mut Context<Self>) {
        self.on_deactivated();
    }
}

impl SettingsPanel for AboutSettingsPanel {}

/// Lazy entity container that defers allocating a settings panel until its section is visited.
struct LazyPanelSlot<T>(Option<Entity<T>>);

impl<T: SettingsPanel> LazyPanelSlot<T> {
    const fn empty() -> Self {
        Self(None)
    }

    #[cfg(test)]
    fn is_initialized(&self) -> bool {
        self.0.is_some()
    }

    fn get_or_init<V: 'static>(
        &mut self,
        cx: &mut Context<V>,
        build: impl FnOnce(&mut Context<T>) -> T,
    ) -> Entity<T> {
        self.0.get_or_insert_with(|| cx.new(build)).clone()
    }

    fn activate<V: 'static>(
        &mut self,
        cx: &mut Context<V>,
        build: impl FnOnce(&mut Context<T>) -> T,
    ) {
        let entity = self.get_or_init(cx, build);
        entity.update(cx, |panel, cx| panel.on_panel_activated(cx));
    }

    fn deactivate_if_init<V: 'static>(&self, cx: &mut Context<V>) {
        if let Some(entity) = &self.0 {
            entity.update(cx, |panel, cx| panel.on_panel_deactivated(cx));
        }
    }

    fn flush_if_init<V: 'static>(&self, cx: &mut Context<V>) {
        if let Some(entity) = &self.0 {
            entity.update(cx, |panel, cx| panel.flush_panel_pending_saves(cx));
        }
    }

    fn close_popovers_if_init<V: 'static>(&self, cx: &mut Context<V>) {
        if let Some(entity) = &self.0 {
            entity.update(cx, |panel, cx| panel.close_panel_transient_popovers(cx));
        }
    }

    fn dismiss_submodal_if_init<V: 'static>(&self, cx: &mut Context<V>) -> bool {
        self.0
            .as_ref()
            .is_some_and(|entity| entity.update(cx, |panel, cx| panel.dismiss_panel_submodal(cx)))
    }
}

pub(crate) struct SettingsDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    updater: Entity<UpdaterController>,
    workspace: WeakEntity<WorkspaceView>,
    appearance_panel: LazyPanelSlot<AppearanceSettingsPanel>,
    notifications_panel: LazyPanelSlot<NotificationsSettingsPanel>,
    notifications_panel_sub: Option<Subscription>,
    shortcuts_panel: LazyPanelSlot<ShortcutsSettingsPanel>,
    workspaces_panel: LazyPanelSlot<WorkspacesSettingsPanel>,
    terminal_panel: LazyPanelSlot<TerminalSettingsPanel>,
    remote_panel: LazyPanelSlot<RemoteSettingsPanel>,
    providers_panel: LazyPanelSlot<ProvidersSettingsPanel>,
    usage_panel: LazyPanelSlot<UsageSettingsPanel>,
    chat_recap_panel: LazyPanelSlot<ChatRecapSettingsPanel>,
    token_stats_panel: LazyPanelSlot<TokenStatsSettingsPanel>,
    sessions_panel: LazyPanelSlot<ExternalSessionsSettingsPanel>,
    mcp_panel: LazyPanelSlot<McpSettingsPanel>,
    memory_panel: LazyPanelSlot<MemoryDiagnosticsPanel>,
    about_panel: LazyPanelSlot<AboutSettingsPanel>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    section: SettingsSection,
    applied_settings_request_seq: u64,
    was_open: bool,
    #[cfg(windows)]
    windows_context_menu_enabled: bool,
    #[cfg(windows)]
    windows_context_menu_busy: bool,
    #[cfg(windows)]
    windows_context_menu_seq: u64,
    cold_start_duration: Duration,
    memory_snapshot: Option<MemorySnapshot>,
    storage_snapshot: Option<StorageDiagnosticsSnapshot>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsDialog {
    pub fn new(
        started_at: Instant,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        updater: Entity<UpdaterController>,
        workspace: WeakEntity<WorkspaceView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let cold_start_duration = started_at.elapsed();
        let memory_snapshot = None;
        let storage_snapshot = None;
        let mut last_data_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            let data_rev = store.read(cx).settings_revision();

            if data_rev == last_data_revision {
                return;
            }

            last_data_revision = data_rev;

            if this.was_open {
                cx.notify();
            }
        });

        let overlay_sub = cx.observe(&overlays, |this, overlays, cx| {
            let state = overlays.read(cx);

            if state.is_settings_open() {
                if let Some((seq, target)) = state.settings_request()
                    && *seq != this.applied_settings_request_seq
                {
                    this.applied_settings_request_seq = *seq;
                    this.navigate_to(target.clone(), cx);
                } else if !this.was_open {
                    this.select_section(this.section, cx);
                }

                this.was_open = true;
            } else if this.was_open {
                this.was_open = false;
                this.close_all_transient_popovers(cx);

                if this.section == SettingsSection::Providers {
                    this.providers_panel.flush_if_init(cx);
                }
                if this.section == SettingsSection::Notifications {
                    this.notifications_panel.flush_if_init(cx);
                }

                this.remote_panel.deactivate_if_init(cx);
                this.memory_panel.deactivate_if_init(cx);
                this.usage_panel.deactivate_if_init(cx);
                this.chat_recap_panel.deactivate_if_init(cx);
                this.token_stats_panel.deactivate_if_init(cx);
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.was_open {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            if this.was_open {
                cx.notify();
            }
        });

        Self {
            store,
            overlays,
            updater,
            workspace,
            appearance_panel: LazyPanelSlot::empty(),
            notifications_panel: LazyPanelSlot::empty(),
            notifications_panel_sub: None,
            shortcuts_panel: LazyPanelSlot::empty(),
            workspaces_panel: LazyPanelSlot::empty(),
            terminal_panel: LazyPanelSlot::empty(),
            remote_panel: LazyPanelSlot::empty(),
            providers_panel: LazyPanelSlot::empty(),
            usage_panel: LazyPanelSlot::empty(),
            chat_recap_panel: LazyPanelSlot::empty(),
            token_stats_panel: LazyPanelSlot::empty(),
            sessions_panel: LazyPanelSlot::empty(),
            mcp_panel: LazyPanelSlot::empty(),
            memory_panel: LazyPanelSlot::empty(),
            about_panel: LazyPanelSlot::empty(),
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            section: SettingsSection::General,
            applied_settings_request_seq: 0,
            was_open: false,
            #[cfg(windows)]
            windows_context_menu_enabled: false,
            #[cfg(windows)]
            windows_context_menu_busy: false,
            #[cfg(windows)]
            windows_context_menu_seq: 0,
            cold_start_duration,
            memory_snapshot,
            storage_snapshot,
            _subscriptions: vec![store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    fn ensure_appearance_panel(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<AppearanceSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.appearance_panel
            .get_or_init(cx, |cx| AppearanceSettingsPanel::new(store, overlays, cx))
    }

    fn ensure_notifications_panel(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<NotificationsSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let panel = self.notifications_panel.get_or_init(cx, |cx| {
            NotificationsSettingsPanel::new(store, overlays, cx)
        });

        if self.notifications_panel_sub.is_none() {
            self.notifications_panel_sub =
                Some(cx.subscribe(&panel, |this, _panel, event, cx| match event {
                    NotificationsPanelEvent::OpenRemoteSettings => {
                        this.select_section(SettingsSection::Remote, cx);
                    }
                }));
        }

        panel
    }

    fn ensure_shortcuts_panel(&mut self, cx: &mut Context<Self>) -> Entity<ShortcutsSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.shortcuts_panel
            .get_or_init(cx, |cx| ShortcutsSettingsPanel::new(store, overlays, cx))
    }

    fn ensure_workspaces_panel(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<WorkspacesSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.workspaces_panel
            .get_or_init(cx, |cx| WorkspacesSettingsPanel::new(store, overlays, cx))
    }

    fn ensure_terminal_panel(&mut self, cx: &mut Context<Self>) -> Entity<TerminalSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.terminal_panel
            .get_or_init(cx, |cx| TerminalSettingsPanel::new(store, overlays, cx))
    }

    fn ensure_remote_panel(&mut self, cx: &mut Context<Self>) -> Entity<RemoteSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.remote_panel
            .get_or_init(cx, |cx| RemoteSettingsPanel::new(store, overlays, cx))
    }

    fn ensure_providers_panel(&mut self, cx: &mut Context<Self>) -> Entity<ProvidersSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.providers_panel
            .get_or_init(cx, |cx| ProvidersSettingsPanel::new(store, overlays, cx))
    }

    fn ensure_usage_panel(&mut self, cx: &mut Context<Self>) -> Entity<UsageSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.usage_panel
            .get_or_init(cx, |cx| UsageSettingsPanel::new(store, overlays, cx))
    }

    fn ensure_chat_recap_panel(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ChatRecapSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.chat_recap_panel
            .get_or_init(cx, |cx| ChatRecapSettingsPanel::new(store, overlays, cx))
    }

    fn ensure_token_stats_panel(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<TokenStatsSettingsPanel> {
        let store = self.store.clone();
        self.token_stats_panel
            .get_or_init(cx, |cx| TokenStatsSettingsPanel::new(store, cx))
    }

    fn ensure_sessions_panel(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ExternalSessionsSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.sessions_panel.get_or_init(cx, |cx| {
            ExternalSessionsSettingsPanel::new(store, overlays, cx)
        })
    }

    fn ensure_mcp_panel(&mut self, cx: &mut Context<Self>) -> Entity<McpSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.mcp_panel
            .get_or_init(cx, |cx| McpSettingsPanel::new(store, overlays, cx))
    }

    fn ensure_memory_panel(&mut self, cx: &mut Context<Self>) -> Entity<MemoryDiagnosticsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let workspace = self.workspace.clone();
        self.memory_panel.get_or_init(cx, |cx| {
            MemoryDiagnosticsPanel::new(store, overlays, workspace, cx)
        })
    }

    fn ensure_about_panel(&mut self, cx: &mut Context<Self>) -> Entity<AboutSettingsPanel> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let updater = self.updater.clone();
        self.about_panel.get_or_init(cx, |cx| {
            AboutSettingsPanel::new(store, overlays, updater, cx)
        })
    }

    pub fn focus_on_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        ensure_system_fonts_loaded(cx, false);
        window.focus(&self.focus_handle, cx);
    }

    fn activate_section_panel(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let overlays = self.overlays.clone();

        match section {
            SettingsSection::General => {
                #[cfg(windows)]
                self.refresh_windows_context_menu(cx);
            }
            SettingsSection::Appearance => {
                self.appearance_panel
                    .activate(cx, |cx| AppearanceSettingsPanel::new(store, overlays, cx));
            }
            SettingsSection::Providers => {
                self.providers_panel
                    .activate(cx, |cx| ProvidersSettingsPanel::new(store, overlays, cx));
            }
            SettingsSection::Usage => {
                self.usage_panel
                    .activate(cx, |cx| UsageSettingsPanel::new(store, overlays, cx));
            }
            SettingsSection::ChatRecap => {
                self.chat_recap_panel
                    .activate(cx, |cx| ChatRecapSettingsPanel::new(store, overlays, cx));
            }
            SettingsSection::TokenStats => {
                self.token_stats_panel
                    .activate(cx, |cx| TokenStatsSettingsPanel::new(store, cx));
            }
            SettingsSection::Workspaces => {
                self.workspaces_panel
                    .activate(cx, |cx| WorkspacesSettingsPanel::new(store, overlays, cx));
            }
            SettingsSection::Terminal => {
                self.terminal_panel
                    .activate(cx, |cx| TerminalSettingsPanel::new(store, overlays, cx));
            }
            SettingsSection::Remote => {
                self.remote_panel
                    .activate(cx, |cx| RemoteSettingsPanel::new(store, overlays, cx));
            }
            SettingsSection::Mcp => {
                self.mcp_panel
                    .activate(cx, |cx| McpSettingsPanel::new(store, overlays, cx));
            }
            SettingsSection::Notifications => {
                let panel = self.ensure_notifications_panel(cx);
                panel.update(cx, |panel, cx| panel.on_panel_activated(cx));
            }
            SettingsSection::Diagnostics => {
                self.refresh_diagnostics(cx);
                let panel = self.ensure_memory_panel(cx);
                panel.update(cx, |panel, cx| panel.on_panel_activated(cx));
            }
            SettingsSection::Shortcuts => {
                let _ = self.ensure_shortcuts_panel(cx);
            }
            SettingsSection::About => {
                let _ = self.ensure_about_panel(cx);
            }
            SettingsSection::Sessions => {}
        }
    }

    fn close_all_transient_popovers(&mut self, cx: &mut Context<Self>) {
        dismiss_active_select(cx);

        // The appearance panel commits font inputs on close. Hidden inputs can predate a zoom.
        if self.section == SettingsSection::Appearance {
            self.appearance_panel.close_popovers_if_init(cx);
        }

        self.shortcuts_panel.close_popovers_if_init(cx);
        self.workspaces_panel.close_popovers_if_init(cx);
    }

    fn leave_section(&mut self, cx: &mut Context<Self>) {
        match self.section {
            SettingsSection::Providers => self.providers_panel.flush_if_init(cx),
            SettingsSection::Notifications => self.notifications_panel.flush_if_init(cx),
            SettingsSection::Remote => self.remote_panel.deactivate_if_init(cx),
            SettingsSection::Diagnostics => self.memory_panel.deactivate_if_init(cx),
            SettingsSection::Usage => self.usage_panel.deactivate_if_init(cx),
            SettingsSection::ChatRecap => self.chat_recap_panel.deactivate_if_init(cx),
            SettingsSection::TokenStats => self.token_stats_panel.deactivate_if_init(cx),
            _ => {}
        }

        self.close_all_transient_popovers(cx);
    }

    fn select_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if self.was_open && self.section == section {
            return;
        }
        self.navigate_to(SettingsTarget::Section(section), cx);
    }

    fn navigate_to(&mut self, target: SettingsTarget, cx: &mut Context<Self>) {
        let section = match &target {
            SettingsTarget::Section(section) => *section,
            SettingsTarget::Provider(_) => SettingsSection::Providers,
            SettingsTarget::Workspace(_) => SettingsSection::Workspaces,
            SettingsTarget::Sessions(_) => SettingsSection::Sessions,
        };

        let entering = !self.was_open || self.section != section;

        if entering {
            if self.was_open {
                self.leave_section(cx);
            }
            self.section = section;
            self.overlays.read(cx).set_active_settings_section(section);
            cx.notify();
        }

        // Resolve the workspace before starting the single scan for this navigation.
        if section == SettingsSection::Sessions {
            let workspace = match target {
                SettingsTarget::Sessions(id) => id,
                _ => None,
            };

            let panel = self.ensure_sessions_panel(cx);
            panel.update(cx, |panel, cx| panel.activate(workspace, entering, cx));

            return;
        }

        if entering {
            self.activate_section_panel(section, cx);
        }

        match target {
            SettingsTarget::Provider(id) => {
                let panel = self.ensure_providers_panel(cx);
                panel.update(cx, |panel, cx| panel.select_provider(id, cx));
            }
            SettingsTarget::Workspace(id) => {
                let panel = self.ensure_workspaces_panel(cx);
                panel.update(cx, |panel, cx| panel.select_workspace(id, cx));
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn set_section_for_test(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) {
        self.select_section(section, cx);
    }

    #[cfg(test)]
    pub(crate) fn is_providers_section_for_test(&self) -> bool {
        self.section == SettingsSection::Providers
    }

    #[cfg(test)]
    pub(crate) fn is_workspaces_section_for_test(&self) -> bool {
        self.section == SettingsSection::Workspaces
    }

    #[cfg(test)]
    pub(crate) fn initialized_panel_count_for_test(&self) -> usize {
        [
            self.appearance_panel.is_initialized(),
            self.notifications_panel.is_initialized(),
            self.shortcuts_panel.is_initialized(),
            self.workspaces_panel.is_initialized(),
            self.terminal_panel.is_initialized(),
            self.remote_panel.is_initialized(),
            self.providers_panel.is_initialized(),
            self.usage_panel.is_initialized(),
            self.chat_recap_panel.is_initialized(),
            self.token_stats_panel.is_initialized(),
            self.sessions_panel.is_initialized(),
            self.mcp_panel.is_initialized(),
            self.memory_panel.is_initialized(),
            self.about_panel.is_initialized(),
        ]
        .into_iter()
        .filter(|&init| init)
        .count()
    }

    #[cfg(test)]
    pub(crate) fn appearance_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<AppearanceSettingsPanel> {
        self.ensure_appearance_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn workspaces_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<WorkspacesSettingsPanel> {
        self.ensure_workspaces_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn providers_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ProvidersSettingsPanel> {
        self.ensure_providers_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn shortcuts_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ShortcutsSettingsPanel> {
        self.ensure_shortcuts_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn mcp_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<McpSettingsPanel> {
        self.ensure_mcp_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn terminal_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalSettingsPanel> {
        self.ensure_terminal_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn sessions_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ExternalSessionsSettingsPanel> {
        self.ensure_sessions_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn remote_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<RemoteSettingsPanel> {
        self.ensure_remote_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn notifications_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<NotificationsSettingsPanel> {
        self.ensure_notifications_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn chat_recap_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ChatRecapSettingsPanel> {
        self.ensure_chat_recap_panel(cx)
    }

    #[cfg(test)]
    pub(crate) fn scroll_to_bottom_for_test(&self, cx: &mut Context<Self>) {
        self.scroll_handle
            .set_offset(point(px(0.0), -self.scroll_handle.max_offset().y));
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn scroll_to_offset_y_for_test(&self, y: gpui::Pixels, cx: &mut Context<Self>) {
        self.scroll_handle.set_offset(point(px(0.0), -y));
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn scroll_offset_y_for_test(&self) -> f32 {
        f32::from(self.scroll_handle.offset().y)
    }

    #[cfg(test)]
    pub(crate) fn scroll_max_y_for_test(&self) -> f32 {
        f32::from(self.scroll_handle.max_offset().y)
    }

    fn refresh_diagnostics(&mut self, cx: &mut Context<Self>) {
        let memory_panel = self.ensure_memory_panel(cx);
        memory_panel.update(cx, |panel, cx| panel.refresh(cx));
        let bridge = self.store.read(cx).runtime().clone();

        cx.spawn(async move |this, cx| {
            let snapshot = bridge
                .storage_diagnostics_snapshot(cx.background_executor())
                .await
                .ok();

            let _ = this.update(cx, |this, cx| {
                this.memory_snapshot = snapshot.as_ref().and_then(|s| s.memory);
                this.storage_snapshot = snapshot;
                cx.notify();
            });
        })
        .detach();
    }

    fn reclaim_and_refresh(&mut self, cx: &mut Context<Self>) {
        reclaim_unused_memory();
        self.refresh_diagnostics(cx);
    }

    fn run_maintenance_action<T, E: Display>(
        &mut self,
        result: Result<T, E>,
        ok_title: impl FnOnce(T, &App) -> SharedString,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(value) => {
                self.refresh_diagnostics(cx);
                let title = ok_title(value, cx);
                self.overlays.toast_ok(title, None, cx);
            }
            Err(err) => {
                self.overlays.toast_err(
                    tr!(cx, "settings.diagnostics_action_failed"),
                    Some(SharedString::from(err.to_string())),
                    cx,
                );
            }
        }
    }

    fn clear_transcript_cache(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();

        cx.spawn(async move |this, cx| {
            let res = bridge.clear_transcript_cache().await;

            let _ = this.update(cx, |this, cx| {
                this.run_maintenance_action(
                    res,
                    |cleared, cx| tr!(cx, "settings.cleared_transcript_cache", count = cleared),
                    cx,
                );
            });
        })
        .detach();
    }

    fn clear_deleted_tombstones(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();

        cx.spawn(async move |this, cx| {
            let res = bridge.clear_deleted_tombstones().await;

            let _ = this.update(cx, |this, cx| {
                this.run_maintenance_action(
                    res,
                    |cleared, cx| tr!(cx, "settings.cleared_tombstones", count = cleared),
                    cx,
                );
            });
        })
        .detach();
    }

    fn prune_orphan_blobs(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();

        cx.spawn(async move |this, cx| {
            let res = bridge.prune_orphan_blobs_on(cx.background_executor()).await;

            let _ = this.update(cx, |this, cx| {
                this.run_maintenance_action(
                    res,
                    |result, cx| {
                        let freed = format_iec_bytes(result.freed_bytes);

                        tr!(
                            cx,
                            "settings.pruned_blobs",
                            count = result.pruned_count,
                            size = freed.as_str()
                        )
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    #[cfg(windows)]
    fn refresh_windows_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.windows_context_menu_busy {
            return;
        }

        self.windows_context_menu_seq = self.windows_context_menu_seq.wrapping_add(1);
        let seq = self.windows_context_menu_seq;

        cx.spawn(async move |this, cx| {
            let registered = cx
                .background_spawn(async move {
                    is_shell_integration_registered(&APP_SHELL_INTEGRATION_SPEC)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.windows_context_menu_seq != seq {
                    return;
                }
                if this.windows_context_menu_enabled != registered {
                    this.windows_context_menu_enabled = registered;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(windows)]
    fn toggle_windows_context_menu(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.windows_context_menu_busy {
            return;
        }

        self.windows_context_menu_busy = true;
        self.windows_context_menu_seq = self.windows_context_menu_seq.wrapping_add(1);
        let seq = self.windows_context_menu_seq;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let (result, registered) = cx
                .background_spawn(async move {
                    let result = if enabled {
                        register_shell_integration(&APP_SHELL_INTEGRATION_SPEC)
                    } else {
                        unregister_shell_integration(&APP_SHELL_INTEGRATION_SPEC)
                    };

                    let registered = is_shell_integration_registered(&APP_SHELL_INTEGRATION_SPEC);
                    (result, registered)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.windows_context_menu_seq != seq {
                    return;
                }

                this.windows_context_menu_busy = false;
                this.windows_context_menu_enabled = registered;

                if let Err(err) = result {
                    warn!(?err, "failed to toggle Windows Explorer context menu");
                    this.overlays.toast_err(
                        tr!(cx, "settings.windows_context_menu_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                }

                cx.notify();
            });
        })
        .detach();
    }

    fn render_general(&self, cx: &Context<Self>) -> AnyElement {
        let store_ref = self.store.read(cx);
        let prefs = store_ref.preferences();

        let send_shortcut = prefs.send_shortcut;
        let busy_submit = prefs.busy_submit_behavior;
        let codex_merge_skills = prefs.merge_provider_skills_in_slash;
        let auto_pre_trust = prefs.auto_pre_trust_workspaces;
        let monitor_external_sessions = prefs.monitor_external_session_changes;
        let auto_load_external_images = prefs.auto_load_external_images;
        let confirm_close_tab = prefs.confirm_before_close_tab;
        let confirm_close_window = prefs.confirm_before_close_window;
        let reduce_motion = prefs.reduce_motion;
        let frame_rate_limit = prefs.frame_rate_limit;
        let refresh_interval = store_ref.display_refresh_interval();

        let selected_frame_rate_index = FrameRateLimit::ALL
            .iter()
            .position(|&candidate| candidate == frame_rate_limit)
            .unwrap_or(0);

        let vsync_label = match refresh_interval.and_then(refresh_rate_hz) {
            Some(hz) => tr!(cx, "settings.frame_rate_vsync_hz", hz = hz),
            None => tr!(cx, "settings.frame_rate_vsync"),
        };

        let frame_rate_options: Vec<SelectOption> = FrameRateLimit::ALL
            .iter()
            .map(|&option| match option {
                FrameRateLimit::Vsync => SelectOption::new(vsync_label.clone()),
                FrameRateLimit::Fps144 => SelectOption::new("144 fps"),
                FrameRateLimit::Fps120 => SelectOption::new("120 fps"),
                FrameRateLimit::Fps60 => SelectOption::new("60 fps"),
                FrameRateLimit::Fps30 => SelectOption::new("30 fps"),
            })
            .collect();

        let store_send = self.store.clone();
        let store_queued = self.store.clone();
        let send_mod_label = send_shortcut_label(SendShortcut::ModEnter, cx);

        let group = SettingGroup::new()
            .row(
                SettingRow::new(tr!(cx, "settings.send_message")).control(enum_segmented_control(
                    "settings-send-key",
                    &[
                        (SendShortcut::Enter, SharedString::new_static("Enter")),
                        (SendShortcut::ModEnter, send_mod_label),
                    ],
                    send_shortcut,
                    move |next, _window, cx| {
                        store_send.update(cx, |store, cx| store.set_send_shortcut(next, cx));
                    },
                )),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.queued_messages"))
                    .description(tr!(cx, "settings.queued_messages_desc"))
                    .control(enum_segmented_control(
                        "settings-queued",
                        &[
                            (BusySubmitBehavior::Queue, tr!(cx, "settings.queue_option")),
                            (BusySubmitBehavior::Steer, tr!(cx, "settings.steer_option")),
                        ],
                        busy_submit,
                        move |next, _window, cx| {
                            store_queued
                                .update(cx, |store, cx| store.set_busy_submit_behavior(next, cx));
                        },
                    )),
            )
            .row(pref_toggle_row(
                "settings-codex-merge-skills",
                tr!(cx, "settings.codex_merge_skills"),
                Some(tr!(cx, "settings.codex_merge_skills_desc")),
                codex_merge_skills,
                Some("settings-codex-merge-skills"),
                &self.store,
                AppState::set_merge_provider_skills_in_slash,
            ))
            .row(pref_toggle_row(
                "settings-auto-pre-trust",
                tr!(cx, "settings.auto_pre_trust"),
                Some(tr!(cx, "settings.auto_pre_trust_desc")),
                auto_pre_trust,
                None,
                &self.store,
                AppState::set_auto_pre_trust_workspaces,
            ))
            .row(pref_toggle_row(
                "settings-monitor-external-sessions",
                tr!(cx, "settings.monitor_external_session_changes"),
                Some(tr!(cx, "settings.monitor_external_session_changes_desc")),
                monitor_external_sessions,
                Some("settings-monitor-external-sessions"),
                &self.store,
                AppState::set_monitor_external_session_changes,
            ))
            .row(pref_toggle_row(
                "settings-auto-load-external-images",
                tr!(cx, "settings.auto_load_external_images"),
                Some(tr!(cx, "settings.auto_load_external_images_desc")),
                auto_load_external_images,
                Some("settings-auto-load-external-images"),
                &self.store,
                AppState::set_auto_load_external_images,
            ))
            .row(pref_toggle_row(
                "settings-confirm-close-tab",
                tr!(cx, "settings.confirm_close_tab"),
                None,
                confirm_close_tab,
                None,
                &self.store,
                AppState::set_confirm_before_close_tab,
            ))
            .row(pref_toggle_row(
                "settings-confirm-close-window",
                tr!(cx, "settings.confirm_close_window"),
                None,
                confirm_close_window,
                None,
                &self.store,
                AppState::set_confirm_before_close_window,
            ))
            .row(pref_toggle_row(
                "settings-reduce-motion",
                tr!(cx, "settings.reduce_motion"),
                Some(tr!(cx, "settings.reduce_motion_desc")),
                reduce_motion,
                None,
                &self.store,
                AppState::set_reduce_motion,
            ))
            .row(
                SettingRow::new(tr!(cx, "settings.frame_rate_limit")).control(
                    Select::auto(
                        "settings-frame-rate-select",
                        frame_rate_options,
                        selected_frame_rate_index,
                    )
                    .align(SelectAlign::Right)
                    .min_width(px(164.0))
                    .priority(OVERLAY_PRIORITY_DIALOG + 5)
                    .on_select(cx.listener(
                        |this, &index: &usize, _window, cx| {
                            if let Some(&limit) = FrameRateLimit::ALL.get(index) {
                                this.store.update(cx, |store, cx| {
                                    store.set_frame_rate_limit(limit, cx);
                                });
                            }
                        },
                    )),
                ),
            );

        #[cfg(windows)]
        let group = group.row(
            SettingRow::new(tr!(cx, "settings.windows_context_menu"))
                .description(tr!(cx, "settings.windows_context_menu_desc"))
                .control(
                    div()
                        .debug_selector(|| "settings-windows-context-menu".to_string())
                        .child(
                            ToggleSwitch::new(
                                "settings-windows-context-menu",
                                self.windows_context_menu_enabled,
                            )
                            .disabled(self.windows_context_menu_busy)
                            .on_toggle(cx.listener(
                                |this, &checked: &bool, _window, cx| {
                                    this.toggle_windows_context_menu(checked, cx);
                                },
                            )),
                        ),
                ),
        );

        group.into_any_element()
    }

    fn render_diagnostics(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let memory_panel = self.ensure_memory_panel(cx);
        let store = self.store.read(cx);
        let cold_start_ms = format!("{:.1} ms", self.cold_start_duration.as_secs_f64() * 1000.0);
        let memory_text = self.memory_snapshot.map_or_else(
            || "N/A".to_string(),
            |sample| format_mib(sample.resident_bytes),
        );

        let data_dir_path = store.runtime().data_dir().map(Path::to_path_buf);
        let data_dir_text = data_dir_path.as_ref().map_or_else(
            || tr!(cx, "settings.in_memory").to_string(),
            |path| path.display().to_string(),
        );
        let mut data_dir_row =
            SettingRow::new(tr!(cx, "settings.data_dir")).description(data_dir_text);

        if let Some(path) = data_dir_path {
            data_dir_row = data_dir_row.control(
                Button::new("settings-open-data-dir", tr!(cx, "settings.open_data_dir"))
                    .size(UiSize::Xs)
                    .secondary()
                    .icon(IconName::FolderOpen)
                    .on_click(move |_event, _window, cx| {
                        cx.open_with_system(&path);
                    }),
            );
        }

        let mut storage_group = SettingGroup::new()
            .title(tr!(cx, "settings.diagnostics_storage"))
            .row(data_dir_row);

        if let Some(snapshot) = &self.storage_snapshot {
            let db_size = snapshot.db.db_size_bytes.map_or_else(
                || tr!(cx, "settings.in_memory").to_string(),
                format_iec_bytes,
            );
            let chats_summary = format!(
                "{} / {}",
                snapshot.db.open_chat_count, snapshot.db.archived_chat_count
            );

            let blobs_summary = format!(
                "{} ({})",
                snapshot.blobs.count,
                format_iec_bytes(snapshot.blobs.total_bytes)
            );

            storage_group = storage_group
                .row(
                    SettingRow::new(tr!(cx, "settings.storage_db_size"))
                        .control(Badge::new(db_size).tone(UiTone::Neutral)),
                )
                .row(
                    SettingRow::new(tr!(cx, "settings.storage_workspaces_chats")).control(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Badge::new(format!("{}", snapshot.db.workspace_count))
                                    .tone(UiTone::Neutral),
                            )
                            .child(Badge::new(chats_summary).tone(UiTone::Accent)),
                    ),
                )
                .row(
                    SettingRow::new(tr!(cx, "settings.storage_transcript_rows")).control(
                        Badge::new(format!("{}", snapshot.db.transcript_item_count))
                            .tone(UiTone::Neutral),
                    ),
                )
                .row(
                    SettingRow::new(tr!(cx, "settings.storage_tombstones")).control(
                        Badge::new(format!("{}", snapshot.db.deleted_tombstone_count))
                            .tone(UiTone::Neutral),
                    ),
                )
                .row(
                    SettingRow::new(tr!(cx, "settings.storage_blobs"))
                        .control(Badge::new(blobs_summary).tone(UiTone::Neutral)),
                );
        }

        let maintenance_bar = div()
            .flex()
            .items_center()
            .justify_end()
            .flex_wrap()
            .gap(px(8.0))
            .px(px(16.0))
            .py(px(10.0))
            .child(
                Button::new(
                    "settings-clear-transcript-cache",
                    tr!(cx, "settings.clear_transcript_cache"),
                )
                .size(UiSize::Xs)
                .secondary()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.clear_transcript_cache(cx);
                })),
            )
            .child(
                Button::new(
                    "settings-clear-tombstones",
                    tr!(cx, "settings.clear_tombstones"),
                )
                .size(UiSize::Xs)
                .secondary()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.clear_deleted_tombstones(cx);
                })),
            )
            .child(
                Button::new("settings-prune-blobs", tr!(cx, "settings.prune_blobs"))
                    .size(UiSize::Xs)
                    .secondary()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.prune_orphan_blobs(cx);
                    })),
            );
        storage_group = storage_group.row(maintenance_bar);

        let mut runtime_group = SettingGroup::new()
            .title(tr!(cx, "settings.diagnostics_runtime"))
            .row(
                SettingRow::new(tr!(cx, "settings.window_bootstrap"))
                    .control(Badge::new(cold_start_ms).tone(UiTone::Neutral)),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.live_rss"))
                    .control(Badge::new(memory_text).tone(UiTone::Accent)),
            );

        if let Some(snapshot) = &self.storage_snapshot {
            runtime_group = runtime_group
                .row(
                    SettingRow::new(tr!(cx, "settings.diagnostics_terminal_ptys")).control(
                        Badge::new(format!("{}", snapshot.active_terminal_ptys))
                            .tone(UiTone::Neutral),
                    ),
                )
                .row(
                    SettingRow::new(tr!(cx, "settings.diagnostics_terminal_blocks")).control(
                        Badge::new(format_iec_bytes(snapshot.terminal_blocks_bytes as u64))
                            .tone(UiTone::Neutral),
                    ),
                );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(memory_panel)
            .child(runtime_group)
            .child(storage_group)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        Button::new("settings-refresh-rss", tr!(cx, "settings.refresh_rss"))
                            .size(UiSize::Md)
                            .secondary()
                            .icon(IconName::RefreshCw)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.refresh_diagnostics(cx);
                            })),
                    )
                    .child(
                        Button::new(
                            "settings-reclaim-memory",
                            tr!(cx, "settings.reclaim_memory"),
                        )
                        .size(UiSize::Md)
                        .primary()
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.reclaim_and_refresh(cx);
                            },
                        )),
                    ),
            )
            .into_any_element()
    }
}

impl Render for SettingsDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_open = self.overlays.read(cx).is_settings_open();

        let content_body: AnyElement = if !is_open {
            div().into_any_element()
        } else if self.section.is_full_bleed() {
            let full_bleed_panel: AnyElement = match self.section {
                SettingsSection::Workspaces => self.ensure_workspaces_panel(cx).into_any_element(),
                SettingsSection::Sessions => self.ensure_sessions_panel(cx).into_any_element(),
                _ => self.ensure_providers_panel(cx).into_any_element(),
            };

            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(full_bleed_panel)
                .into_any_element()
        } else {
            let section_body: AnyElement = match self.section {
                SettingsSection::General => self.render_general(cx),
                SettingsSection::Appearance => self.ensure_appearance_panel(cx).into_any_element(),
                SettingsSection::Notifications => {
                    self.ensure_notifications_panel(cx).into_any_element()
                }
                SettingsSection::Shortcuts => self.ensure_shortcuts_panel(cx).into_any_element(),
                SettingsSection::Terminal => self.ensure_terminal_panel(cx).into_any_element(),
                SettingsSection::Remote => self.ensure_remote_panel(cx).into_any_element(),
                SettingsSection::Usage => self.ensure_usage_panel(cx).into_any_element(),
                SettingsSection::ChatRecap => self.ensure_chat_recap_panel(cx).into_any_element(),
                SettingsSection::TokenStats => self.ensure_token_stats_panel(cx).into_any_element(),
                SettingsSection::Mcp => self.ensure_mcp_panel(cx).into_any_element(),
                SettingsSection::Diagnostics => self.render_diagnostics(cx),
                SettingsSection::About => self.ensure_about_panel(cx).into_any_element(),
                SettingsSection::Providers
                | SettingsSection::Sessions
                | SettingsSection::Workspaces => div().into_any_element(),
            };

            ScrollArea::new("settings-modal-scroll", self.scroll_handle.clone())
                .px(px(24.0))
                .py(px(20.0))
                .child(section_body)
                .into_any_element()
        };

        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;
        let overlays_dismiss = self.overlays.clone();
        let overlays_close = self.overlays.clone();
        let self_entity = cx.entity().clone();

        let shortcut_key = shortcut_display_label(ACTION_NAV_OPEN_SETTINGS, cx);
        let mut nav_list = div().flex().flex_col().gap(px(2.0)).flex_1().px(px(10.0));

        let build_nav_item = |section: SettingsSection, compact: bool, cx: &Context<Self>| {
            let active = self.section == section;

            let fg = if active {
                theme.fg_primary
            } else {
                theme.fg_muted
            };

            let mut item = div()
                .id(("settings-nav-item", section as usize))
                .debug_selector(move || format!("settings-nav-item:{section:?}"))
                .flex()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .h(px(if compact { 29.0 } else { 32.0 }))
                .px(px(10.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    this.select_section(section, cx);

                    window.focus(&this.focus_handle, cx);
                }))
                .child(
                    Icon::new(section.icon())
                        .size(px(if compact { 14.0 } else { 15.0 }))
                        .color(fg),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(if compact { 12.5 } else { 13.0 }))
                        .font_weight(if active {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(fg)
                        .child(section.label(cx)),
                );

            if active {
                item = item.bg(theme.bg_control);
            }

            item
        };

        for &section in SettingsSection::TOP_SECTIONS {
            nav_list = nav_list.child(build_nav_item(section, false, cx));
        }

        let agent_active = self.section.is_agent_child();

        let agent_header_fg = if agent_active {
            theme.fg_primary
        } else {
            theme.fg_muted
        };

        let mut agent_children = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .ml(px(14.0))
            .pl(px(8.0))
            .border_l_1()
            .border_color(theme.border_subtle);

        for &section in SettingsSection::AGENT_SECTIONS {
            agent_children = agent_children.child(build_nav_item(section, true, cx));
        }

        nav_list = nav_list.child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .pt(px(4.0))
                .pb(px(2.0))
                .child(
                    div()
                        .debug_selector(|| "settings-nav-group:Agent".to_string())
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .h(px(28.0))
                        .px(px(10.0))
                        .child(
                            Icon::new(IconName::Bot)
                                .size(px(15.0))
                                .color(agent_header_fg),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(agent_header_fg)
                                .child(tr!(cx, "settings.agent")),
                        ),
                )
                .child(agent_children),
        );

        for &section in SettingsSection::BOTTOM_SECTIONS {
            nav_list = nav_list.child(build_nav_item(section, false, cx));
        }

        let mut sidebar_footer = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(14.0))
            .py(px(12.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "nav.settings")),
            );

        if let Some(key_label) = shortcut_key {
            sidebar_footer = sidebar_footer.child(Kbd::new(key_label));
        }

        let sidebar = div()
            .flex()
            .flex_col()
            .w(px(200.0))
            .flex_shrink_0()
            .h_full()
            .rounded_l(px(15.0))
            .bg(theme.bg_frame)
            .border_r_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(16.0))
                    .pt(px(18.0))
                    .pb(px(14.0))
                    .child(
                        Icon::new(IconName::Settings)
                            .size(px(15.0))
                            .color(theme.fg_muted),
                    )
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "nav.settings")),
                    ),
            )
            .child(nav_list)
            .child(sidebar_footer);

        let content = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .rounded_r(px(15.0))
            .bg(theme.bg_panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .px(px(24.0))
                    .py(px(14.0))
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(self.section.label(cx)),
                    )
                    .child(
                        IconButton::new("settings-modal-close", IconName::X)
                            .size(UiSize::Sm)
                            .outline()
                            .rounded_full()
                            .on_click(move |_event, _window, cx| {
                                overlays_close.update(cx, |overlays, cx| {
                                    overlays.dismiss_dialogs(cx);
                                });
                            }),
                    ),
            )
            .child(content_body);

        let shell = div()
            .flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(sidebar)
            .child(content);

        ModalDialog::new("settings-modal")
            .width(px(980.0))
            .height(px(640.0))
            .backdrop_padding(px(28.0))
            .show_close_button(false)
            .bleed_body()
            .priority(OVERLAY_PRIORITY_DIALOG)
            .focus_handle(self.focus_handle.clone())
            .open(is_open)
            .body(shell)
            .on_escape(move |_window, cx| {
                if dismiss_active_select(cx) {
                    return true;
                }

                self_entity.update(cx, |this, cx| match this.section {
                    SettingsSection::Appearance => {
                        this.appearance_panel.dismiss_submodal_if_init(cx)
                    }
                    SettingsSection::Shortcuts => this.shortcuts_panel.dismiss_submodal_if_init(cx),
                    SettingsSection::Workspaces => {
                        this.workspaces_panel.dismiss_submodal_if_init(cx)
                    }
                    SettingsSection::Providers => this.providers_panel.dismiss_submodal_if_init(cx),
                    SettingsSection::Mcp => this.mcp_panel.dismiss_submodal_if_init(cx),
                    _ => false,
                })
            })
            .on_close(move |_window, cx| {
                overlays_dismiss.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            })
    }
}

fn refresh_rate_hz(interval: Duration) -> Option<u32> {
    let secs = interval.as_secs_f64();

    if secs <= 0.0 || !secs.is_finite() {
        return None;
    }

    let hz = (1.0 / secs).round();

    if (1.0..=1000.0).contains(&hz) {
        Some(hz as u32)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use tempfile::TempDir;

    use super::SettingsSection;
    use crate::app_runtime::AppRuntime;
    use crate::views::test_support::{init_test_app, mount_main_view};

    #[gpui::test]
    async fn settings_dialog_instantiates_panels_lazily_on_first_visit(cx: &mut TestAppContext) {
        init_test_app(cx);
        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, visual_cx) = mount_main_view(runtime, cx);

        let (overlays, dialog) = view.read_with(visual_cx, |v, _| {
            (v.overlays().clone(), v.settings_dialog().clone())
        });

        // Cold start must allocate zero section panels before Settings is visited.
        assert_eq!(
            dialog.read_with(visual_cx, |d, _| d.initialized_panel_count_for_test()),
            0
        );

        // Opening General does not instantiate any secondary panel entity.
        overlays.update(visual_cx, |o, cx| o.open_settings(cx));
        visual_cx.run_until_parked();
        assert_eq!(
            dialog.read_with(visual_cx, |d, _| d.initialized_panel_count_for_test()),
            0
        );

        // Visiting Providers allocates only ProvidersSettingsPanel.
        dialog.update(visual_cx, |d, cx| {
            d.set_section_for_test(SettingsSection::Providers, cx);
        });
        visual_cx.run_until_parked();
        assert_eq!(
            dialog.read_with(visual_cx, |d, _| d.initialized_panel_count_for_test()),
            1
        );

        // Visiting MCP allocates only McpSettingsPanel.
        dialog.update(visual_cx, |d, cx| {
            d.set_section_for_test(SettingsSection::Mcp, cx);
        });
        visual_cx.run_until_parked();
        assert_eq!(
            dialog.read_with(visual_cx, |d, _| d.initialized_panel_count_for_test()),
            2
        );
    }
}
