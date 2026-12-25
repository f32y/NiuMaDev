//! Two-column modal Settings dialog backed by persisted `AppPreferences`, specialized section
//! panels, and runtime/storage diagnostics.

use std::any::Any;
use std::collections::HashMap;
use std::fmt::Display;
use std::future::Future;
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
    OVERLAY_PRIORITY_DIALOG, ScrollArea, SelectOption, SettingGroup, SettingRow, Theme, UiSize,
    UiTone, dismiss_active_select, ensure_system_fonts_loaded,
};
#[cfg(windows)]
use nmd_ui::{Disableable, ToggleSwitch};
#[cfg(windows)]
use tracing::warn;

use super::ShellOverlayState;
use super::settings_about::AboutSettingsPanel;
use super::settings_appearance::AppearanceSettingsPanel;
use super::settings_chat_recap::ChatRecapSettingsPanel;
use super::settings_helpers::{OverlayToastExt, PrefsBinder};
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

/// Type-erased registry entry owning a lazily allocated settings section panel.
struct SettingsPanelHandle {
    entity: Box<dyn Any>,
    render: fn(&dyn Any) -> AnyElement,
    activate: fn(&dyn Any, &mut App),
    deactivate: fn(&dyn Any, &mut App),
    flush: fn(&dyn Any, &mut App),
    close_popovers: fn(&dyn Any, &mut App),
    dismiss_submodal: fn(&dyn Any, &mut App) -> bool,
}

impl SettingsPanelHandle {
    fn new<T: SettingsPanel + Render>(entity: Entity<T>) -> Self {
        fn unwrap_entity<T: 'static>(any: &dyn Any) -> &Entity<T> {
            any.downcast_ref::<Entity<T>>()
                .expect("settings panel handle type matches registration")
        }

        Self {
            entity: Box::new(entity),
            render: |any| unwrap_entity::<T>(any).clone().into_any_element(),
            activate: |any, cx| {
                unwrap_entity::<T>(any).update(cx, |panel, cx| panel.on_panel_activated(cx));
            },
            deactivate: |any, cx| {
                unwrap_entity::<T>(any).update(cx, |panel, cx| panel.on_panel_deactivated(cx));
            },
            flush: |any, cx| {
                unwrap_entity::<T>(any).update(cx, |panel, cx| panel.flush_panel_pending_saves(cx));
            },
            close_popovers: |any, cx| {
                unwrap_entity::<T>(any)
                    .update(cx, |panel, cx| panel.close_panel_transient_popovers(cx));
            },
            dismiss_submodal: |any, cx| {
                unwrap_entity::<T>(any).update(cx, |panel, cx| panel.dismiss_panel_submodal(cx))
            },
        }
    }

    fn downcast<T: 'static>(&self) -> Entity<T> {
        self.entity
            .downcast_ref::<Entity<T>>()
            .expect("settings panel handle type matches section")
            .clone()
    }

    fn render(&self) -> AnyElement {
        (self.render)(self.entity.as_ref())
    }

    fn activate(&self, cx: &mut App) {
        (self.activate)(self.entity.as_ref(), cx);
    }

    fn deactivate(&self, cx: &mut App) {
        (self.deactivate)(self.entity.as_ref(), cx);
    }

    fn flush(&self, cx: &mut App) {
        (self.flush)(self.entity.as_ref(), cx);
    }

    fn close_popovers(&self, cx: &mut App) {
        (self.close_popovers)(self.entity.as_ref(), cx);
    }

    fn dismiss_submodal(&self, cx: &mut App) -> bool {
        (self.dismiss_submodal)(self.entity.as_ref(), cx)
    }
}

pub(crate) struct SettingsDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    updater: Entity<UpdaterController>,
    workspace: WeakEntity<WorkspaceView>,
    panels: HashMap<SettingsSection, SettingsPanelHandle>,
    notifications_panel_sub: Option<Subscription>,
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

        let overlay_sub = cx.observe(&overlays, |this, _overlays, cx| {
            this.sync_from_overlays(cx);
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
            panels: HashMap::new(),
            notifications_panel_sub: None,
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

    fn ensure_panel(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) -> Option<&SettingsPanelHandle> {
        if section == SettingsSection::General {
            return None;
        }

        if !self.panels.contains_key(&section) {
            let store = self.store.clone();
            let overlays = self.overlays.clone();

            let handle = match section {
                SettingsSection::General => return None,
                SettingsSection::Appearance => SettingsPanelHandle::new(
                    cx.new(|cx| AppearanceSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::Notifications => {
                    let panel = cx.new(|cx| NotificationsSettingsPanel::new(store, overlays, cx));

                    self.notifications_panel_sub =
                        Some(cx.subscribe(&panel, |this, _panel, event, cx| match event {
                            NotificationsPanelEvent::OpenRemoteSettings => {
                                this.select_section(SettingsSection::Remote, cx);
                            }
                        }));

                    SettingsPanelHandle::new(panel)
                }
                SettingsSection::Shortcuts => SettingsPanelHandle::new(
                    cx.new(|cx| ShortcutsSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::Workspaces => SettingsPanelHandle::new(
                    cx.new(|cx| WorkspacesSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::Terminal => SettingsPanelHandle::new(
                    cx.new(|cx| TerminalSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::Remote => SettingsPanelHandle::new(
                    cx.new(|cx| RemoteSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::Providers => SettingsPanelHandle::new(
                    cx.new(|cx| ProvidersSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::Usage => SettingsPanelHandle::new(
                    cx.new(|cx| UsageSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::ChatRecap => SettingsPanelHandle::new(
                    cx.new(|cx| ChatRecapSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::TokenStats => {
                    SettingsPanelHandle::new(cx.new(|cx| TokenStatsSettingsPanel::new(store, cx)))
                }
                SettingsSection::Sessions => SettingsPanelHandle::new(
                    cx.new(|cx| ExternalSessionsSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::Mcp => SettingsPanelHandle::new(
                    cx.new(|cx| McpSettingsPanel::new(store, overlays, cx)),
                ),
                SettingsSection::Diagnostics => {
                    let workspace = self.workspace.clone();
                    SettingsPanelHandle::new(
                        cx.new(|cx| MemoryDiagnosticsPanel::new(store, overlays, workspace, cx)),
                    )
                }
                SettingsSection::About => {
                    let updater = self.updater.clone();
                    SettingsPanelHandle::new(
                        cx.new(|cx| AboutSettingsPanel::new(store, overlays, updater, cx)),
                    )
                }
            };

            self.panels.insert(section, handle);
        }

        self.panels.get(&section)
    }

    fn panel_as<T: 'static>(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) -> Entity<T> {
        self.ensure_panel(section, cx)
            .expect("requested settings section hosts a panel")
            .downcast::<T>()
    }

    fn sync_from_overlays(&mut self, cx: &mut Context<Self>) {
        let (is_open, pending_target) = {
            let state = self.overlays.read(cx);
            let pending = state
                .settings_request()
                .filter(|(seq, _)| *seq != self.applied_settings_request_seq)
                .cloned();
            (state.is_settings_open(), pending)
        };

        if is_open {
            if let Some((seq, target)) = pending_target {
                self.applied_settings_request_seq = seq;
                self.navigate_to(target, cx);
            } else if !self.was_open {
                self.select_section(self.section, cx);
            }

            self.was_open = true;
        } else if self.was_open {
            self.was_open = false;
            self.close_all_transient_popovers(cx);

            if let Some(panel) = self.panels.get(&self.section) {
                panel.flush(cx);
            }

            for panel in self.panels.values() {
                panel.deactivate(cx);
            }

            cx.notify();
        }
    }

    pub fn focus_on_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_from_overlays(cx);
        ensure_system_fonts_loaded(cx, false);
        window.focus(&self.focus_handle, cx);
    }

    fn activate_section_panel(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        match section {
            SettingsSection::General => {
                #[cfg(windows)]
                self.refresh_windows_context_menu(cx);
            }
            SettingsSection::Sessions => {}
            SettingsSection::Diagnostics => {
                self.refresh_diagnostics(cx);
                let _ = self.ensure_panel(SettingsSection::Diagnostics, cx);
                if let Some(panel) = self.panels.get(&SettingsSection::Diagnostics) {
                    panel.activate(cx);
                }
            }
            section => {
                let _ = self.ensure_panel(section, cx);
                if let Some(panel) = self.panels.get(&section) {
                    panel.activate(cx);
                }
            }
        }
    }

    fn close_all_transient_popovers(&mut self, cx: &mut Context<Self>) {
        dismiss_active_select(cx);

        // The appearance panel commits font inputs on close. Hidden inputs can predate a zoom.
        for (&section, panel) in &self.panels {
            if section != SettingsSection::Appearance || self.section == SettingsSection::Appearance
            {
                panel.close_popovers(cx);
            }
        }
    }

    fn leave_section(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.panels.get(&self.section) {
            panel.flush(cx);
            panel.deactivate(cx);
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

            let panel: Entity<ExternalSessionsSettingsPanel> =
                self.panel_as(SettingsSection::Sessions, cx);
            panel.update(cx, |panel, cx| panel.activate(workspace, entering, cx));

            return;
        }

        if entering {
            self.activate_section_panel(section, cx);
        }

        match target {
            SettingsTarget::Provider(id) => {
                let panel: Entity<ProvidersSettingsPanel> =
                    self.panel_as(SettingsSection::Providers, cx);
                panel.update(cx, |panel, cx| panel.select_provider(id, cx));
            }
            SettingsTarget::Workspace(id) => {
                let panel: Entity<WorkspacesSettingsPanel> =
                    self.panel_as(SettingsSection::Workspaces, cx);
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
    pub(crate) fn section(&self) -> SettingsSection {
        self.section
    }

    #[cfg(test)]
    pub(crate) fn initialized_panel_count_for_test(&self) -> usize {
        self.panels.len()
    }

    #[cfg(test)]
    pub(crate) fn appearance_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<AppearanceSettingsPanel> {
        self.panel_as(SettingsSection::Appearance, cx)
    }

    #[cfg(test)]
    pub(crate) fn workspaces_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<WorkspacesSettingsPanel> {
        self.panel_as(SettingsSection::Workspaces, cx)
    }

    #[cfg(test)]
    pub(crate) fn providers_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ProvidersSettingsPanel> {
        self.panel_as(SettingsSection::Providers, cx)
    }

    #[cfg(test)]
    pub(crate) fn shortcuts_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ShortcutsSettingsPanel> {
        self.panel_as(SettingsSection::Shortcuts, cx)
    }

    #[cfg(test)]
    pub(crate) fn mcp_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<McpSettingsPanel> {
        self.panel_as(SettingsSection::Mcp, cx)
    }

    #[cfg(test)]
    pub(crate) fn terminal_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalSettingsPanel> {
        self.panel_as(SettingsSection::Terminal, cx)
    }

    #[cfg(test)]
    pub(crate) fn sessions_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ExternalSessionsSettingsPanel> {
        self.panel_as(SettingsSection::Sessions, cx)
    }

    #[cfg(test)]
    pub(crate) fn remote_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<RemoteSettingsPanel> {
        self.panel_as(SettingsSection::Remote, cx)
    }

    #[cfg(test)]
    pub(crate) fn notifications_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<NotificationsSettingsPanel> {
        self.panel_as(SettingsSection::Notifications, cx)
    }

    #[cfg(test)]
    pub(crate) fn chat_recap_panel_for_test(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ChatRecapSettingsPanel> {
        self.panel_as(SettingsSection::ChatRecap, cx)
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
        let memory_panel =
            self.panel_as::<MemoryDiagnosticsPanel>(SettingsSection::Diagnostics, cx);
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

    fn spawn_maintenance<T: 'static, E: Display + 'static>(
        &mut self,
        work: impl Future<Output = Result<T, E>> + 'static,
        ok_title: impl FnOnce(T, &App) -> SharedString + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = work.await;

            let _ = this.update(cx, |this, cx| match result {
                Ok(value) => {
                    this.refresh_diagnostics(cx);
                    let title = ok_title(value, cx);
                    this.overlays.toast_ok(title, None, cx);
                }
                Err(err) => {
                    this.overlays.toast_err(
                        tr!(cx, "settings.diagnostics_action_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn clear_transcript_cache(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        self.spawn_maintenance(
            async move { bridge.clear_transcript_cache().await },
            |cleared, cx| tr!(cx, "settings.cleared_transcript_cache", count = cleared),
            cx,
        );
    }

    fn clear_deleted_tombstones(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        self.spawn_maintenance(
            async move { bridge.clear_deleted_tombstones().await },
            |cleared, cx| tr!(cx, "settings.cleared_tombstones", count = cleared),
            cx,
        );
    }

    fn prune_orphan_blobs(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        let bg = cx.background_executor().clone();

        self.spawn_maintenance(
            async move { bridge.prune_orphan_blobs_on(&bg).await },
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

        let send_mod_label = send_shortcut_label(SendShortcut::ModEnter, cx);
        let bind = PrefsBinder::app(&self.store);

        let group = SettingGroup::new()
            .row(bind.segmented(
                "settings-send-key",
                tr!(cx, "settings.send_message"),
                None,
                &[
                    (SendShortcut::Enter, SharedString::new_static("Enter")),
                    (SendShortcut::ModEnter, send_mod_label),
                ],
                send_shortcut,
                None,
                false,
                |p, value| p.send_shortcut = Some(value),
            ))
            .row(bind.segmented(
                "settings-queued",
                tr!(cx, "settings.queued_messages"),
                Some(tr!(cx, "settings.queued_messages_desc")),
                &[
                    (BusySubmitBehavior::Queue, tr!(cx, "settings.queue_option")),
                    (BusySubmitBehavior::Steer, tr!(cx, "settings.steer_option")),
                ],
                busy_submit,
                None,
                false,
                |p, value| p.busy_submit_behavior = Some(value),
            ))
            .row(bind.toggle(
                "settings-codex-merge-skills",
                tr!(cx, "settings.codex_merge_skills"),
                Some(tr!(cx, "settings.codex_merge_skills_desc")),
                codex_merge_skills,
                Some("settings-codex-merge-skills"),
                |p, enabled| p.merge_provider_skills_in_slash = Some(enabled),
            ))
            .row(bind.toggle(
                "settings-auto-pre-trust",
                tr!(cx, "settings.auto_pre_trust"),
                Some(tr!(cx, "settings.auto_pre_trust_desc")),
                auto_pre_trust,
                None,
                |p, enabled| p.auto_pre_trust_workspaces = Some(enabled),
            ))
            .row(bind.toggle(
                "settings-monitor-external-sessions",
                tr!(cx, "settings.monitor_external_session_changes"),
                Some(tr!(cx, "settings.monitor_external_session_changes_desc")),
                monitor_external_sessions,
                Some("settings-monitor-external-sessions"),
                |p, enabled| p.monitor_external_session_changes = Some(enabled),
            ))
            .row(bind.toggle(
                "settings-auto-load-external-images",
                tr!(cx, "settings.auto_load_external_images"),
                Some(tr!(cx, "settings.auto_load_external_images_desc")),
                auto_load_external_images,
                Some("settings-auto-load-external-images"),
                |p, enabled| p.auto_load_external_images = Some(enabled),
            ))
            .row(bind.toggle(
                "settings-confirm-close-tab",
                tr!(cx, "settings.confirm_close_tab"),
                None,
                confirm_close_tab,
                None,
                |p, enabled| p.confirm_before_close_tab = Some(enabled),
            ))
            .row(bind.toggle(
                "settings-confirm-close-window",
                tr!(cx, "settings.confirm_close_window"),
                None,
                confirm_close_window,
                None,
                |p, enabled| p.confirm_before_close_window = Some(enabled),
            ))
            .row(bind.toggle(
                "settings-reduce-motion",
                tr!(cx, "settings.reduce_motion"),
                Some(tr!(cx, "settings.reduce_motion_desc")),
                reduce_motion,
                None,
                |p, enabled| p.reduce_motion = Some(enabled),
            ))
            .row(bind.select(
                "settings-frame-rate-select",
                tr!(cx, "settings.frame_rate_limit"),
                None,
                FrameRateLimit::ALL.to_vec(),
                frame_rate_options,
                &frame_rate_limit,
                px(164.0),
                |p, limit| p.frame_rate_limit = Some(limit),
            ));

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
        let memory_panel: Entity<MemoryDiagnosticsPanel> =
            self.panel_as(SettingsSection::Diagnostics, cx);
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
            let full_bleed_panel = self
                .ensure_panel(self.section, cx)
                .map_or_else(|| div().into_any_element(), SettingsPanelHandle::render);

            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(full_bleed_panel)
                .into_any_element()
        } else {
            let section_body: AnyElement = match self.section {
                SettingsSection::General => self.render_general(cx),
                SettingsSection::Diagnostics => self.render_diagnostics(cx),
                section => self
                    .ensure_panel(section, cx)
                    .map_or_else(|| div().into_any_element(), SettingsPanelHandle::render),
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

                self_entity.update(cx, |this, cx| {
                    this.panels
                        .get(&this.section)
                        .is_some_and(|panel| panel.dismiss_submodal(cx))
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

        let (overlays, dialog) = view.update(visual_cx, |v, cx| {
            (v.overlays().clone(), v.settings_dialog(cx))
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
