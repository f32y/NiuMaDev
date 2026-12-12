//! Two-column modal Settings dialog backed by persisted `AppPreferences`, specialized section
//! panels, and runtime/storage diagnostics.

use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(test)]
use gpui::point;
use gpui::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, deferred,
    div, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_profiling::memory::{MemorySnapshot, read_process_memory};
use nmd_protocol::state::{BusySubmitBehavior, FrameRateLimit, SendShortcut};
use nmd_ui::{
    ActiveTheme, Badge, Button, Icon, IconButton, IconName, Kbd, OVERLAY_PRIORITY_DIALOG,
    OverlayMotion, Scrollbar, SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption,
    SettingGroup, SettingRow, Theme, ToastTone, ToggleSwitch, UiSize, UiTone,
    ensure_system_fonts_loaded, overlay_backdrop_transition, overlay_surface_transition,
};
#[cfg(windows)]
use tracing::warn;

use super::ShellOverlayState;
use super::settings_about::AboutSettingsPanel;
use super::settings_appearance::AppearanceSettingsPanel;
use super::settings_mcp::McpSettingsPanel;
use super::settings_providers::ProvidersSettingsPanel;
use super::settings_remote::RemoteSettingsPanel;
use super::settings_sessions::ExternalSessionsSettingsPanel;
use super::settings_shortcuts::ShortcutsSettingsPanel;
use super::settings_terminal::TerminalSettingsPanel;
use super::settings_workspaces::WorkspacesSettingsPanel;
use crate::app_store::AppStore;
use crate::memory::{format_mib, reclaim_unused_memory};
use crate::runtime_bridge::StorageDiagnosticsSnapshot;
#[cfg(windows)]
use crate::shell_integration::{
    is_shell_integration_registered, register_shell_integration, unregister_shell_integration,
};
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

    const AGENT_SECTIONS: &[Self] = &[Self::Providers, Self::Sessions, Self::Mcp];

    const BOTTOM_SECTIONS: &[Self] = &[Self::Diagnostics, Self::About];

    const fn is_agent_child(self) -> bool {
        matches!(self, Self::Providers | Self::Sessions | Self::Mcp)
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
            Self::Sessions => tr!(cx, "settings.sessions"),
            Self::Mcp => tr!(cx, "settings.mcp"),
            Self::Diagnostics => tr!(cx, "settings.diagnostics"),
            Self::About => tr!(cx, "settings.about"),
        }
    }
}

pub(crate) struct SettingsDialog {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    appearance_panel: Entity<AppearanceSettingsPanel>,
    shortcuts_panel: Entity<ShortcutsSettingsPanel>,
    workspaces_panel: Entity<WorkspacesSettingsPanel>,
    terminal_panel: Entity<TerminalSettingsPanel>,
    remote_panel: Entity<RemoteSettingsPanel>,
    providers_panel: Entity<ProvidersSettingsPanel>,
    sessions_panel: Entity<ExternalSessionsSettingsPanel>,
    mcp_panel: Entity<McpSettingsPanel>,
    about_panel: Entity<AboutSettingsPanel>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    section: SettingsSection,
    frame_rate_select_open: bool,
    applied_provider_request_seq: u64,
    applied_workspace_request_seq: u64,
    applied_sessions_request_seq: u64,
    applied_terminal_request_seq: u64,
    was_open: bool,
    #[cfg(windows)]
    windows_context_menu_enabled: bool,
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
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        updater: Entity<UpdaterController>,
        cx: &mut Context<Self>,
    ) -> Self {
        let cold_start_duration = started_at.elapsed();
        let memory_snapshot = read_process_memory();

        let storage_snapshot = store.read(cx).bridge().storage_diagnostics_snapshot().ok();

        let appearance_panel =
            cx.new(|cx| AppearanceSettingsPanel::new(store.clone(), overlays.clone(), cx));

        let shortcuts_panel = cx.new(|cx| ShortcutsSettingsPanel::new(store.clone(), cx));

        let workspaces_panel =
            cx.new(|cx| WorkspacesSettingsPanel::new(store.clone(), overlays.clone(), cx));

        let terminal_panel =
            cx.new(|cx| TerminalSettingsPanel::new(store.clone(), overlays.clone(), cx));

        let remote_panel =
            cx.new(|cx| RemoteSettingsPanel::new(store.clone(), overlays.clone(), cx));

        let providers_panel =
            cx.new(|cx| ProvidersSettingsPanel::new(store.clone(), overlays.clone(), cx));

        let sessions_panel =
            cx.new(|cx| ExternalSessionsSettingsPanel::new(store.clone(), overlays.clone(), cx));

        let mcp_panel = cx.new(|cx| McpSettingsPanel::new(store.clone(), overlays.clone(), cx));

        let about_panel =
            cx.new(|cx| AboutSettingsPanel::new(store.clone(), overlays.clone(), updater, cx));

        let store_sub = cx.observe(&store, |_this, _store, cx| cx.notify());

        let overlay_sub =
            cx.observe(&overlays, |this, overlays, cx| {
                let (
                    is_open,
                    provider_request,
                    workspace_request,
                    sessions_request,
                    terminal_request,
                ) = {
                    let state = overlays.read(cx);

                    (
                        state.is_settings_open(),
                        state
                            .settings_provider_request()
                            .map(|(seq, id)| (seq, id.clone())),
                        state
                            .settings_workspace_request()
                            .map(|(seq, id)| (seq, id.clone())),
                        state
                            .settings_sessions_request()
                            .map(|(seq, id)| (seq, id.cloned())),
                        state.settings_terminal_request(),
                    )
                };

                let mut applied_target = false;

                if is_open
                    && let Some((seq, provider_id)) = provider_request
                    && seq != this.applied_provider_request_seq
                {
                    this.applied_provider_request_seq = seq;

                    this.select_section(SettingsSection::Providers, cx);

                    this.providers_panel.update(cx, |panel, cx| {
                        panel.select_provider_by_id(provider_id, cx);
                    });

                    applied_target = true;
                }

                if is_open
                    && let Some((seq, workspace_id)) = workspace_request
                    && seq != this.applied_workspace_request_seq
                {
                    this.applied_workspace_request_seq = seq;

                    this.select_section(SettingsSection::Workspaces, cx);

                    this.workspaces_panel.update(cx, |panel, cx| {
                        panel.select_workspace_by_id(workspace_id, cx);
                    });

                    applied_target = true;
                }

                if is_open
                    && let Some((seq, workspace_id)) = sessions_request
                    && seq != this.applied_sessions_request_seq
                {
                    this.applied_sessions_request_seq = seq;

                    this.select_section(SettingsSection::Sessions, cx);

                    this.sessions_panel.update(cx, |panel, cx| {
                        panel.activate(workspace_id, cx);
                    });

                    applied_target = true;
                }

                if is_open
                    && let Some(seq) = terminal_request
                    && seq != this.applied_terminal_request_seq
                {
                    this.applied_terminal_request_seq = seq;

                    this.select_section(SettingsSection::Terminal, cx);

                    this.terminal_panel
                        .update(cx, |panel, cx| panel.on_activated(cx));

                    applied_target = true;
                }

                if this.was_open != is_open {
                    let was_open = this.was_open;

                    this.was_open = is_open;

                    if was_open && !is_open {
                        this.close_all_transient_popovers(cx);

                        this.providers_panel
                            .update(cx, |panel, cx| panel.flush_pending_saves(cx));

                        this.remote_panel
                            .update(cx, |panel, _cx| panel.on_deactivated());
                    }

                    cx.notify();
                } else if applied_target {
                    cx.notify();
                }
            });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            store,
            overlays,
            appearance_panel,
            shortcuts_panel,
            workspaces_panel,
            terminal_panel,
            remote_panel,
            providers_panel,
            sessions_panel,
            mcp_panel,
            about_panel,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            section: SettingsSection::General,
            frame_rate_select_open: false,
            applied_provider_request_seq: 0,
            applied_workspace_request_seq: 0,
            applied_sessions_request_seq: 0,
            applied_terminal_request_seq: 0,
            was_open: false,
            #[cfg(windows)]
            windows_context_menu_enabled: is_shell_integration_registered(),
            cold_start_duration,
            memory_snapshot,
            storage_snapshot,
            _subscriptions: vec![store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    pub fn focus_on_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_diagnostics(cx);

        #[cfg(windows)]
        {
            self.windows_context_menu_enabled = is_shell_integration_registered();
        }

        ensure_system_fonts_loaded(cx, false);

        match self.section {
            SettingsSection::Appearance => {
                self.appearance_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Providers => {
                self.providers_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Sessions => {
                self.sessions_panel
                    .update(cx, |panel, cx| panel.activate(None, cx));
            }
            SettingsSection::Workspaces => {
                self.workspaces_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Terminal => {
                self.terminal_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Remote => {
                self.remote_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Mcp => {
                self.mcp_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            _ => {}
        }

        window.focus(&self.focus_handle, cx);

        cx.notify();
    }

    fn close_all_transient_popovers(&mut self, cx: &mut Context<Self>) {
        self.frame_rate_select_open = false;

        self.appearance_panel
            .update(cx, |panel, cx| panel.close_transient_popovers(cx));

        self.shortcuts_panel
            .update(cx, |panel, cx| panel.close_transient_popovers(cx));

        self.workspaces_panel
            .update(cx, |panel, cx| panel.close_transient_popovers(cx));

        self.terminal_panel
            .update(cx, |panel, cx| panel.close_transient_popovers(cx));

        self.sessions_panel
            .update(cx, |panel, cx| panel.close_popovers(cx));

        self.mcp_panel
            .update(cx, |panel, cx| panel.close_transient_popovers(cx));
    }

    fn select_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if self.section == section {
            return;
        }

        if self.section == SettingsSection::Providers {
            self.providers_panel
                .update(cx, |panel, cx| panel.flush_pending_saves(cx));
        }

        if self.section == SettingsSection::Remote {
            self.remote_panel
                .update(cx, |panel, _cx| panel.on_deactivated());
        }

        self.close_all_transient_popovers(cx);

        self.section = section;

        match section {
            SettingsSection::General => {
                #[cfg(windows)]
                {
                    self.windows_context_menu_enabled = is_shell_integration_registered();
                }
            }
            SettingsSection::Appearance => {
                self.appearance_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Providers => {
                self.providers_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Sessions => {
                self.sessions_panel
                    .update(cx, |panel, cx| panel.activate(None, cx));
            }
            SettingsSection::Workspaces => {
                self.workspaces_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Terminal => {
                self.terminal_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Remote => {
                self.remote_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Mcp => {
                self.mcp_panel
                    .update(cx, |panel, cx| panel.on_activated(cx));
            }
            SettingsSection::Diagnostics => {
                self.refresh_diagnostics(cx);
            }
            _ => {}
        }

        cx.notify();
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
    pub(crate) fn appearance_panel_for_test(&self) -> &Entity<AppearanceSettingsPanel> {
        &self.appearance_panel
    }

    #[cfg(test)]
    pub(crate) fn workspaces_panel_for_test(&self) -> &Entity<WorkspacesSettingsPanel> {
        &self.workspaces_panel
    }

    #[cfg(test)]
    pub(crate) fn providers_panel_for_test(&self) -> &Entity<ProvidersSettingsPanel> {
        &self.providers_panel
    }

    #[cfg(test)]
    pub(crate) fn shortcuts_panel_for_test(&self) -> &Entity<ShortcutsSettingsPanel> {
        &self.shortcuts_panel
    }

    #[cfg(test)]
    pub(crate) fn mcp_panel_for_test(&self) -> &Entity<McpSettingsPanel> {
        &self.mcp_panel
    }

    #[cfg(test)]
    pub(crate) fn terminal_panel_for_test(&self) -> &Entity<TerminalSettingsPanel> {
        &self.terminal_panel
    }

    #[cfg(test)]
    pub(crate) fn remote_panel_for_test(&self) -> &Entity<RemoteSettingsPanel> {
        &self.remote_panel
    }

    #[cfg(test)]
    pub(crate) fn is_frame_rate_select_open_for_test(&self) -> bool {
        self.frame_rate_select_open
    }

    #[cfg(test)]
    pub(crate) fn scroll_to_bottom_for_test(&self, cx: &mut Context<Self>) {
        self.scroll_handle
            .set_offset(point(px(0.0), -self.scroll_handle.max_offset().y));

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
        self.memory_snapshot = read_process_memory();

        self.storage_snapshot = self
            .store
            .read(cx)
            .bridge()
            .storage_diagnostics_snapshot()
            .ok();

        cx.notify();
    }

    fn reclaim_and_refresh(&mut self, cx: &mut Context<Self>) {
        reclaim_unused_memory();

        self.refresh_diagnostics(cx);
    }

    fn clear_transcript_cache(&mut self, cx: &mut Context<Self>) {
        let res = self.store.read(cx).bridge().clear_transcript_cache();

        match res {
            Ok(cleared) => {
                self.refresh_diagnostics(cx);

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "settings.cleared_transcript_cache", count = cleared),
                        None,
                        cx,
                    );
                });
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "settings.diagnostics_action_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        }
    }

    fn clear_deleted_tombstones(&mut self, cx: &mut Context<Self>) {
        let res = self.store.read(cx).bridge().clear_deleted_tombstones();

        match res {
            Ok(cleared) => {
                self.refresh_diagnostics(cx);

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "settings.cleared_tombstones", count = cleared),
                        None,
                        cx,
                    );
                });
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "settings.diagnostics_action_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        }
    }

    fn prune_orphan_blobs(&mut self, cx: &mut Context<Self>) {
        let res = self.store.read(cx).bridge().prune_orphan_blobs();

        match res {
            Ok(result) => {
                self.refresh_diagnostics(cx);

                let freed = format_bytes(result.freed_bytes);

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(
                            cx,
                            "settings.pruned_blobs",
                            count = result.pruned_count,
                            size = freed.as_str()
                        ),
                        None,
                        cx,
                    );
                });
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "settings.diagnostics_action_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        }
    }

    #[cfg(windows)]
    fn toggle_windows_context_menu(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let result = if enabled {
            register_shell_integration()
        } else {
            unregister_shell_integration()
        };

        self.windows_context_menu_enabled = is_shell_integration_registered();

        if let Err(err) = result {
            warn!(?err, "failed to toggle Windows Explorer context menu");

            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    tr!(cx, "settings.windows_context_menu_failed"),
                    Some(SharedString::from(err.to_string())),
                    cx,
                );
            });
        }

        cx.notify();
    }

    fn render_general(&self, cx: &Context<Self>) -> AnyElement {
        let store_ref = self.store.read(cx);
        let prefs = store_ref.preferences();

        let send_index = match prefs.send_shortcut {
            SendShortcut::Enter => 0,
            SendShortcut::ModEnter => 1,
        };

        let queued_index = match prefs.busy_submit_behavior {
            BusySubmitBehavior::Queue => 0,
            BusySubmitBehavior::Steer => 1,
        };

        let codex_merge_skills = prefs.codex_merge_skills_in_slash;
        let auto_pre_trust = prefs.auto_pre_trust_workspaces;
        let monitor_external_sessions = prefs.monitor_external_session_changes;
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
        let store_codex_merge = self.store.clone();
        let store_trust = self.store.clone();
        let store_monitor_external = self.store.clone();
        let store_close_tab = self.store.clone();
        let store_close_window = self.store.clone();
        let store_motion = self.store.clone();

        let send_mod_label = send_shortcut_label(SendShortcut::ModEnter, cx);

        let group = SettingGroup::new()
            .row(
                SettingRow::new(tr!(cx, "settings.send_message")).control(
                    SegmentedControl::new(
                        "settings-send-key",
                        vec![
                            SegmentOption::text("Enter"),
                            SegmentOption::text(send_mod_label),
                        ],
                        send_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        store_send.update(cx, |store, cx| {
                            let next = if index == 1 {
                                SendShortcut::ModEnter
                            } else {
                                SendShortcut::Enter
                            };

                            store.set_send_shortcut(next, cx);
                        });
                    }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.queued_messages"))
                    .description(tr!(cx, "settings.queued_messages_desc"))
                    .control(
                        SegmentedControl::new(
                            "settings-queued",
                            vec![
                                SegmentOption::text(tr!(cx, "settings.queue_option")),
                                SegmentOption::text(tr!(cx, "settings.steer_option")),
                            ],
                            queued_index,
                        )
                        .on_select(move |&index, _window, cx| {
                            store_queued.update(cx, |store, cx| {
                                let next = if index == 1 {
                                    BusySubmitBehavior::Steer
                                } else {
                                    BusySubmitBehavior::Queue
                                };

                                store.set_busy_submit_behavior(next, cx);
                            });
                        }),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.codex_merge_skills"))
                    .description(tr!(cx, "settings.codex_merge_skills_desc"))
                    .control(
                        div()
                            .debug_selector(|| "settings-codex-merge-skills".to_string())
                            .child(
                                ToggleSwitch::new(
                                    "settings-codex-merge-skills",
                                    codex_merge_skills,
                                )
                                .on_toggle(
                                    move |&checked, _window, cx| {
                                        store_codex_merge.update(cx, |store, cx| {
                                            store.set_codex_merge_skills_in_slash(checked, cx);
                                        });
                                    },
                                ),
                            ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.auto_pre_trust"))
                    .description(tr!(cx, "settings.auto_pre_trust_desc"))
                    .control(
                        ToggleSwitch::new("settings-auto-pre-trust", auto_pre_trust).on_toggle(
                            move |&checked, _window, cx| {
                                store_trust.update(cx, |store, cx| {
                                    store.set_auto_pre_trust_workspaces(checked, cx);
                                });
                            },
                        ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.monitor_external_session_changes"))
                    .description(tr!(cx, "settings.monitor_external_session_changes_desc"))
                    .control(
                        div()
                            .debug_selector(|| "settings-monitor-external-sessions".to_string())
                            .child(
                                ToggleSwitch::new(
                                    "settings-monitor-external-sessions",
                                    monitor_external_sessions,
                                )
                                .on_toggle(
                                    move |&checked, _window, cx| {
                                        store_monitor_external.update(cx, |store, cx| {
                                            store.set_monitor_external_session_changes(checked, cx);
                                        });
                                    },
                                ),
                            ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.confirm_close_tab")).control(
                    ToggleSwitch::new("settings-confirm-close-tab", confirm_close_tab).on_toggle(
                        move |&checked, _window, cx| {
                            store_close_tab.update(cx, |store, cx| {
                                store.set_confirm_before_close_tab(checked, cx);
                            });
                        },
                    ),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.confirm_close_window")).control(
                    ToggleSwitch::new("settings-confirm-close-window", confirm_close_window)
                        .on_toggle(move |&checked, _window, cx| {
                            store_close_window.update(cx, |store, cx| {
                                store.set_confirm_before_close_window(checked, cx);
                            });
                        }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.reduce_motion"))
                    .description(tr!(cx, "settings.reduce_motion_desc"))
                    .control(
                        ToggleSwitch::new("settings-reduce-motion", reduce_motion).on_toggle(
                            move |&checked, _window, cx| {
                                store_motion.update(cx, |store, cx| {
                                    store.set_reduce_motion(checked, cx);
                                });
                            },
                        ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.frame_rate_limit")).control(
                    Select::new(
                        "settings-frame-rate-select",
                        frame_rate_options,
                        selected_frame_rate_index,
                        self.frame_rate_select_open,
                    )
                    .align(SelectAlign::Right)
                    .min_width(px(164.0))
                    .priority(OVERLAY_PRIORITY_DIALOG + 5)
                    .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                        this.frame_rate_select_open = open;

                        cx.notify();
                    }))
                    .on_select(cx.listener(
                        |this, &index: &usize, _window, cx| {
                            this.frame_rate_select_open = false;

                            if let Some(&limit) = FrameRateLimit::ALL.get(index) {
                                this.store.update(cx, |store, cx| {
                                    store.set_frame_rate_limit(limit, cx);
                                });
                            }

                            cx.notify();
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

    fn render_notifications(&self, cx: &Context<Self>) -> AnyElement {
        let store_ref = self.store.read(cx);
        let prefs = store_ref.preferences();
        let notify_turn = prefs.notify_on_turn_complete;
        let notify_approval = prefs.notify_on_approval;
        let notify_show_output = prefs.notify_show_output_preview;
        let notify_mobile_push = prefs.notify_mobile_push;
        let remote_status = store_ref.bridge().remote_host_status();

        let mobile_hint = match remote_status {
            Some(status) if status.enabled => {
                let push_count = status
                    .paired_devices
                    .iter()
                    .filter(|d| d.push_enabled)
                    .count();

                if push_count == 0 {
                    tr!(cx, "settings.notify_mobile_push_status_none")
                } else {
                    tr!(
                        cx,
                        "settings.notify_mobile_push_status_active",
                        count = push_count
                    )
                }
            }
            _ => tr!(cx, "settings.notify_mobile_push_status_disabled"),
        };

        let store_turn = self.store.clone();
        let store_approval = self.store.clone();
        let store_output = self.store.clone();
        let store_mobile = self.store.clone();

        SettingGroup::new()
            .row(
                SettingRow::new(tr!(cx, "settings.notify_turn_complete"))
                    .description(tr!(cx, "settings.notify_turn_complete_desc"))
                    .control(
                        ToggleSwitch::new("settings-notify-turn", notify_turn).on_toggle(
                            move |&checked, _window, cx| {
                                store_turn.update(cx, |store, cx| {
                                    store.set_notify_on_turn_complete(checked, cx);
                                });
                            },
                        ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.notify_approval"))
                    .description(tr!(cx, "settings.notify_approval_desc"))
                    .control(
                        ToggleSwitch::new("settings-notify-approval", notify_approval).on_toggle(
                            move |&checked, _window, cx| {
                                store_approval.update(cx, |store, cx| {
                                    store.set_notify_on_approval(checked, cx);
                                });
                            },
                        ),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.notify_show_output_preview"))
                    .description(tr!(cx, "settings.notify_show_output_preview_desc"))
                    .control(
                        ToggleSwitch::new("settings-notify-show-output", notify_show_output)
                            .on_toggle(move |&checked, _window, cx| {
                                store_output.update(cx, |store, cx| {
                                    store.set_notify_show_output_preview(checked, cx);
                                });
                            }),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.notify_mobile_push"))
                    .description(format!(
                        "{} {}",
                        tr!(cx, "settings.notify_mobile_push_desc"),
                        mobile_hint
                    ))
                    .control(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                Button::new(
                                    "settings-notify-open-remote",
                                    tr!(cx, "settings.notify_mobile_push_configure"),
                                )
                                .size(UiSize::Xs)
                                .secondary()
                                .on_click(cx.listener(
                                    |this, _event, _window, cx| {
                                        this.select_section(SettingsSection::Remote, cx);
                                    },
                                )),
                            )
                            .child(
                                ToggleSwitch::new(
                                    "settings-notify-mobile-push",
                                    notify_mobile_push,
                                )
                                .on_toggle(
                                    move |&checked, _window, cx| {
                                        store_mobile.update(cx, |store, cx| {
                                            store.set_notify_mobile_push(checked, cx);
                                        });
                                    },
                                ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_diagnostics(&self, cx: &Context<Self>) -> AnyElement {
        let store = self.store.read(cx);
        let cold_start_ms = format!("{:.1} ms", self.cold_start_duration.as_secs_f64() * 1000.0);

        let memory_text = self.memory_snapshot.map_or_else(
            || "N/A".to_string(),
            |sample| format_mib(sample.resident_bytes),
        );

        let runtime_badge = if store.runtime_ready() {
            Badge::new(tr!(cx, "settings.runtime_ready")).tone(UiTone::Ok)
        } else {
            Badge::new(tr!(cx, "settings.runtime_starting")).tone(UiTone::Warn)
        };

        let data_dir_path = store.bridge().data_dir().map(Path::to_path_buf);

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
                        cx.reveal_path(&path);
                    }),
            );
        }

        let mut storage_group = SettingGroup::new()
            .title(tr!(cx, "settings.diagnostics_storage"))
            .row(data_dir_row);

        if let Some(snapshot) = &self.storage_snapshot {
            let db_size = snapshot
                .db
                .db_size_bytes
                .map_or_else(|| tr!(cx, "settings.in_memory").to_string(), format_bytes);

            let chats_summary = format!(
                "{} / {}",
                snapshot.db.open_chat_count, snapshot.db.archived_chat_count
            );

            let blobs_summary = format!(
                "{} ({})",
                snapshot.blobs.count,
                format_bytes(snapshot.blobs.total_bytes)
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
            )
            .row(SettingRow::new(tr!(cx, "settings.tokio_runtime")).control(runtime_badge));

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
                        Badge::new(format_bytes(snapshot.terminal_blocks_bytes as u64))
                            .tone(UiTone::Neutral),
                    ),
                );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(storage_group)
            .child(runtime_group)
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
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;
        let overlays_backdrop = self.overlays.clone();
        let overlays_close = self.overlays.clone();
        let overlays_esc = self.overlays.clone();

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

        let content_body: AnyElement = if self.section.is_full_bleed() {
            let full_bleed_panel: AnyElement = match self.section {
                SettingsSection::Workspaces => self.workspaces_panel.clone().into_any_element(),
                SettingsSection::Sessions => self.sessions_panel.clone().into_any_element(),
                _ => self.providers_panel.clone().into_any_element(),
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
                SettingsSection::Appearance => self.appearance_panel.clone().into_any_element(),
                SettingsSection::Notifications => self.render_notifications(cx),
                SettingsSection::Shortcuts => self.shortcuts_panel.clone().into_any_element(),
                SettingsSection::Terminal => self.terminal_panel.clone().into_any_element(),
                SettingsSection::Remote => self.remote_panel.clone().into_any_element(),
                SettingsSection::Mcp => self.mcp_panel.clone().into_any_element(),
                SettingsSection::Diagnostics => self.render_diagnostics(cx),
                SettingsSection::About => self.about_panel.clone().into_any_element(),
                SettingsSection::Providers
                | SettingsSection::Sessions
                | SettingsSection::Workspaces => div().into_any_element(),
            };

            div()
                .relative()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(
                    div()
                        .id("settings-modal-scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll_handle)
                        .px(px(24.0))
                        .py(px(20.0))
                        .child(section_body),
                )
                .child(Scrollbar::vertical(self.scroll_handle.clone()))
                .into_any_element()
        };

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

        let card = div()
            .id("settings-modal-card")
            .debug_selector(|| "modal-card:settings-modal".to_string())
            .flex()
            .w(px(980.0))
            .max_w_full()
            .h(px(640.0))
            .max_h_full()
            .rounded(px(16.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_panel)
            .shadow(theme.shadow_dialog.clone())
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            })
            .child(sidebar)
            .child(content);

        let animated_card = overlay_surface_transition(
            "settings-modal-card-motion",
            is_open,
            OverlayMotion::dialog(),
            card,
        );

        let mut backdrop = div()
            .id("settings-modal-backdrop")
            .track_focus(&self.focus_handle)
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(28.0))
            .child(animated_card);

        if is_open {
            backdrop = backdrop
                .occlude()
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();

                        if this.frame_rate_select_open {
                            this.frame_rate_select_open = false;

                            cx.notify();

                            return;
                        }

                        let handled = match this.section {
                            SettingsSection::Appearance => {
                                this.appearance_panel.update(cx, |panel, cx| {
                                    panel.has_active_submodal(cx)
                                        && panel.dismiss_active_submodal(cx)
                                })
                            }
                            SettingsSection::Shortcuts => {
                                this.shortcuts_panel.update(cx, |panel, cx| {
                                    panel.has_active_submodal() && panel.dismiss_active_submodal(cx)
                                })
                            }
                            SettingsSection::Workspaces => {
                                this.workspaces_panel.update(cx, |panel, cx| {
                                    panel.has_active_submodal() && panel.dismiss_active_submodal(cx)
                                })
                            }
                            SettingsSection::Terminal => {
                                this.terminal_panel.update(cx, |panel, cx| {
                                    panel.has_active_submodal() && panel.dismiss_active_submodal(cx)
                                })
                            }
                            SettingsSection::Providers => {
                                this.providers_panel.update(cx, |panel, cx| {
                                    panel.has_active_submodal() && panel.dismiss_active_submodal(cx)
                                })
                            }
                            SettingsSection::Mcp => this.mcp_panel.update(cx, |panel, cx| {
                                panel.has_active_submodal() && panel.dismiss_active_submodal(cx)
                            }),
                            _ => false,
                        };

                        if !handled {
                            overlays_esc.update(cx, |overlays, cx| {
                                overlays.dismiss_dialogs(cx);
                            });
                        }
                    }
                }))
                .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
                    cx.stop_propagation();

                    overlays_backdrop.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });
                });
        }

        deferred(overlay_backdrop_transition(
            "settings-modal-backdrop-motion",
            is_open,
            theme.backdrop_dialog,
            backdrop,
        ))
        .with_priority(OVERLAY_PRIORITY_DIALOG)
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

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

    let value = bytes as f64;

    if value >= GIB {
        format!("{:.2} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.2} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}
