//! Two-column modal Settings dialog backed by persisted `AppPreferences` and runtime diagnostics.

use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, deferred,
    div, px,
};
use nmt_profiling::memory::{MemorySnapshot, read_process_memory};
use nmt_protocol::state::{
    BusySubmitBehavior, FrameRateLimit, ResolvedLocale, SendShortcut, ThemePreference,
};
use nmt_ui::{
    ActiveLocale, ActiveTheme, Badge, Button, ColorSwatchPill, Icon, IconButton, IconName, Kbd,
    OVERLAY_PRIORITY_DIALOG, OverlayMotion, Scrollbar, SegmentOption, SegmentedControl, Select,
    SelectAlign, SelectOption, Selectable, SettingGroup, SettingRow, Theme, ThemeContrast,
    ToggleSwitch, UiLocale, UiSize, UiTone, overlay_backdrop_transition,
    overlay_surface_transition, tr,
};

use super::ShellOverlayState;
use super::settings_providers::ProvidersSettingsPanel;
use crate::app_store::AppStore;
use crate::memory::{format_mib, reclaim_unused_memory};
use crate::shortcuts::{ACTION_NAV_OPEN_SETTINGS, send_shortcut_label, shortcut_display_label};

const ACCENT_SWATCHES: &[&str] = &["#2F75C3", "#10B981", "#8B5CF6", "#F59E0B", "#F43F5E"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum SettingsSection {
    #[default]
    General,
    Appearance,
    Notifications,
    Workspaces,
    Providers,
    Diagnostics,
}

impl SettingsSection {
    const TOP_SECTIONS: &[Self] = &[
        Self::General,
        Self::Appearance,
        Self::Notifications,
        Self::Workspaces,
    ];

    const AGENT_SECTIONS: &[Self] = &[Self::Providers];

    const BOTTOM_SECTIONS: &[Self] = &[Self::Diagnostics];

    const fn is_agent_child(self) -> bool {
        matches!(self, Self::Providers)
    }

    const fn is_full_bleed(self) -> bool {
        matches!(self, Self::Providers)
    }

    const fn icon(self) -> IconName {
        match self {
            Self::General => IconName::SlidersHorizontal,
            Self::Appearance => IconName::Palette,
            Self::Notifications => IconName::Bell,
            Self::Workspaces => IconName::Folder,
            Self::Providers => IconName::Layers,
            Self::Diagnostics => IconName::Cpu,
        }
    }

    fn label(self, cx: &App) -> SharedString {
        match self {
            Self::General => tr!(cx, "settings.general"),
            Self::Appearance => tr!(cx, "settings.appearance"),
            Self::Notifications => tr!(cx, "settings.notifications"),
            Self::Workspaces => tr!(cx, "settings.workspaces"),
            Self::Providers => tr!(cx, "settings.providers"),
            Self::Diagnostics => tr!(cx, "settings.diagnostics"),
        }
    }
}

pub(crate) struct SettingsDialog {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    providers_panel: Entity<ProvidersSettingsPanel>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    section: SettingsSection,
    frame_rate_select_open: bool,
    applied_provider_request_seq: u64,
    was_open: bool,
    cold_start_duration: Duration,
    memory_snapshot: Option<MemorySnapshot>,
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
        cx: &mut Context<Self>,
    ) -> Self {
        let cold_start_duration = started_at.elapsed();
        let memory_snapshot = read_process_memory();

        let providers_panel =
            cx.new(|cx| ProvidersSettingsPanel::new(store.clone(), overlays.clone(), cx));

        let store_sub = cx.observe(&store, |_this, _store, cx| cx.notify());

        let overlay_sub = cx.observe(&overlays, |this, overlays, cx| {
            let (is_open, provider_request) = {
                let state = overlays.read(cx);

                (
                    state.is_settings_open(),
                    state
                        .settings_provider_request()
                        .map(|(seq, id)| (seq, id.clone())),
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

            if this.was_open != is_open {
                let was_open = this.was_open;

                this.was_open = is_open;

                if was_open && !is_open {
                    this.frame_rate_select_open = false;

                    this.providers_panel
                        .update(cx, |panel, cx| panel.flush_pending_saves(cx));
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
            providers_panel,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            section: SettingsSection::General,
            frame_rate_select_open: false,
            applied_provider_request_seq: 0,
            was_open: false,
            cold_start_duration,
            memory_snapshot,
            _subscriptions: vec![store_sub, overlay_sub, theme_sub, locale_sub],
        }
    }

    pub fn focus_on_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.memory_snapshot = read_process_memory();

        if self.section == SettingsSection::Providers {
            self.providers_panel
                .update(cx, |panel, cx| panel.on_activated(cx));
        }

        window.focus(&self.focus_handle, cx);

        cx.notify();
    }

    fn select_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if self.section == section {
            return;
        }

        if self.section == SettingsSection::Providers {
            self.providers_panel
                .update(cx, |panel, cx| panel.flush_pending_saves(cx));
        }

        self.frame_rate_select_open = false;
        self.section = section;

        if section == SettingsSection::Providers {
            self.providers_panel
                .update(cx, |panel, cx| panel.on_activated(cx));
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
    pub(crate) fn providers_panel_for_test(&self) -> &Entity<ProvidersSettingsPanel> {
        &self.providers_panel
    }

    #[cfg(test)]
    pub(crate) fn is_frame_rate_select_open_for_test(&self) -> bool {
        self.frame_rate_select_open
    }

    fn refresh_memory(&mut self, cx: &mut Context<Self>) {
        self.memory_snapshot = read_process_memory();

        cx.notify();
    }

    fn reclaim_and_refresh(&mut self, cx: &mut Context<Self>) {
        reclaim_unused_memory();

        self.memory_snapshot = read_process_memory();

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

        let auto_pre_trust = prefs.auto_pre_trust_workspaces;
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
        let store_trust = self.store.clone();
        let store_motion = self.store.clone();

        let send_mod_label = send_shortcut_label(SendShortcut::ModEnter, cx);

        SettingGroup::new()
            .row(
                SettingRow::new(tr!(cx, "settings.send_message"))
                    .description(tr!(cx, "settings.send_message_desc"))
                    .control(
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
                SettingRow::new(tr!(cx, "settings.frame_rate_limit"))
                    .description(tr!(cx, "settings.frame_rate_limit_desc"))
                    .control(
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
            )
            .into_any_element()
    }

    fn render_appearance(&self, cx: &Context<Self>) -> AnyElement {
        let locale = cx.ui_locale();
        let store = self.store.read(cx);
        let prefs = store.preferences();

        let appearance_index = match prefs.theme {
            ThemePreference::System => 0,
            ThemePreference::Light => 1,
            ThemePreference::Dark => 2,
        };

        let contrast_index = match store.contrast() {
            ThemeContrast::Default => 0,
            ThemeContrast::Strong => 1,
        };

        let preset_index = match prefs.light_theme_id.as_str() {
            "ocean" => 1,
            "grove" => 2,
            _ => 0,
        };

        let locale_index = match locale {
            ResolvedLocale::En => 0,
            ResolvedLocale::ZhCn => 1,
        };

        let active_accent = prefs.accent_color.as_deref();
        let has_custom_accent = active_accent.is_some();

        let store_appearance = self.store.clone();
        let store_preset = self.store.clone();
        let store_contrast = self.store.clone();
        let store_locale = self.store.clone();
        let store_reset_accent = self.store.clone();

        let mut swatch_row = div()
            .debug_selector(|| "settings-accent-swatches".to_string())
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .w_full();

        for (index, &hex_val) in ACCENT_SWATCHES.iter().enumerate() {
            let store_swatch = self.store.clone();
            let is_selected = active_accent.is_some_and(|val| val.eq_ignore_ascii_case(hex_val));

            swatch_row = swatch_row.child(
                ColorSwatchPill::new(("settings-accent-swatch", index), hex_val)
                    .selected(is_selected)
                    .on_click(move |_event, _window, cx| {
                        store_swatch.update(cx, |store, cx| {
                            store.set_accent_color(Some(hex_val), cx);
                        });
                    }),
            );
        }

        let mut accent_row = SettingRow::new(tr!(cx, "settings.accent"))
            .stacked()
            .control(swatch_row);

        if has_custom_accent {
            accent_row = accent_row.header_action(
                Button::new("settings-accent-reset", tr!(cx, "settings.accent_reset"))
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(move |_event, _window, cx| {
                        store_reset_accent.update(cx, |store, cx| {
                            store.set_accent_color(None, cx);
                        });
                    }),
            );
        }

        SettingGroup::new()
            .row(
                SettingRow::new(tr!(cx, "settings.theme")).control(
                    SegmentedControl::new(
                        "settings-modal-theme",
                        vec![
                            SegmentOption::icon(IconName::Monitor),
                            SegmentOption::icon(IconName::Sun),
                            SegmentOption::icon(IconName::Moon),
                        ],
                        appearance_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        store_appearance.update(cx, |store, cx| {
                            let next = match index {
                                1 => ThemePreference::Light,
                                2 => ThemePreference::Dark,
                                _ => ThemePreference::System,
                            };

                            store.set_theme_preference(next, cx);
                        });
                    }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.preset")).control(
                    SegmentedControl::new(
                        "settings-modal-preset",
                        vec![
                            SegmentOption::text(tr!(cx, "settings.preset_default")),
                            SegmentOption::text(tr!(cx, "settings.preset_ocean")),
                            SegmentOption::text(tr!(cx, "settings.preset_grove")),
                        ],
                        preset_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        store_preset.update(cx, |store, cx| {
                            let theme_id = match index {
                                1 => "ocean",
                                2 => "grove",
                                _ => "default",
                            };

                            store.set_accent_color(None, cx);
                            store.set_theme_id(theme_id, cx);
                        });
                    }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.contrast")).control(
                    SegmentedControl::new(
                        "settings-modal-contrast",
                        vec![
                            SegmentOption::text(tr!(cx, "settings.contrast_default")),
                            SegmentOption::text(tr!(cx, "settings.contrast_strong")),
                        ],
                        contrast_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        store_contrast.update(cx, |store, cx| {
                            let contrast = if index == 1 {
                                ThemeContrast::Strong
                            } else {
                                ThemeContrast::Default
                            };

                            store.set_contrast(contrast, cx);
                        });
                    }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.language")).control(
                    SegmentedControl::new(
                        "settings-modal-locale",
                        vec![SegmentOption::text("EN"), SegmentOption::text("中文")],
                        locale_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        let target = if index == 1 {
                            ResolvedLocale::ZhCn
                        } else {
                            ResolvedLocale::En
                        };

                        store_locale.update(cx, |store, cx| {
                            if store.resolved_locale() != target {
                                store.toggle_locale(cx);
                            }
                        });
                    }),
                ),
            )
            .row(
                div()
                    .debug_selector(|| "settings-accent-row".to_string())
                    .w_full()
                    .child(accent_row),
            )
            .into_any_element()
    }

    fn render_notifications(&self, cx: &Context<Self>) -> AnyElement {
        let prefs = self.store.read(cx).preferences();
        let notify_turn = prefs.notify_on_turn_complete;
        let notify_approval = prefs.notify_on_approval;

        let store_turn = self.store.clone();
        let store_approval = self.store.clone();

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
            .into_any_element()
    }

    fn render_workspaces(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let workspaces = self.store.read(cx).workspaces().to_vec();
        let overlays_add = self.overlays.clone();

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                Badge::new(tr!(cx, "workspace.count", count = workspaces.len()))
                    .tone(UiTone::Neutral),
            )
            .child(
                Button::new("settings-add-workspace", tr!(cx, "workspace.add"))
                    .size(UiSize::Sm)
                    .primary()
                    .icon(IconName::Plus)
                    .on_click(move |_event, _window, cx| {
                        overlays_add.update(cx, |overlays, cx| {
                            overlays.open_add_workspace(cx);
                        });
                    }),
            );

        if workspaces.is_empty() {
            return div()
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(header)
                .child(
                    div()
                        .py(px(28.0))
                        .text_size(px(13.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "settings.workspaces_empty")),
                )
                .into_any_element();
        }

        let mut group = SettingGroup::new();

        for (index, ws) in workspaces.into_iter().enumerate() {
            let overlays_del = self.overlays.clone();
            let ws_id = ws.id.clone();
            let ws_name = ws.name.clone();

            group = group.row(
                SettingRow::new(ws.name).description(ws.root_path).control(
                    IconButton::new(("settings-delete-ws", index), IconName::Trash)
                        .size(UiSize::Sm)
                        .ghost()
                        .on_click(move |_event, _window, cx| {
                            overlays_del.update(cx, |overlays, cx| {
                                overlays.confirm_delete_workspace(
                                    ws_id.clone(),
                                    ws_name.clone(),
                                    cx,
                                );
                            });
                        }),
                ),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(header)
            .child(group)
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

        let data_dir = store.bridge().data_dir().map_or_else(
            || tr!(cx, "settings.in_memory").to_string(),
            |path| path.display().to_string(),
        );

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                SettingGroup::new()
                    .row(
                        SettingRow::new(tr!(cx, "settings.window_bootstrap"))
                            .control(Badge::new(cold_start_ms).tone(UiTone::Neutral)),
                    )
                    .row(
                        SettingRow::new(tr!(cx, "settings.live_rss"))
                            .control(Badge::new(memory_text).tone(UiTone::Accent)),
                    )
                    .row(SettingRow::new(tr!(cx, "settings.tokio_runtime")).control(runtime_badge))
                    .row(SettingRow::new(tr!(cx, "settings.data_dir")).description(data_dir)),
            )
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
                                this.refresh_memory(cx);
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
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.select_section(section, cx);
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
            div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(self.providers_panel.clone())
                .into_any_element()
        } else {
            let section_body = match self.section {
                SettingsSection::General => self.render_general(cx),
                SettingsSection::Appearance => self.render_appearance(cx),
                SettingsSection::Notifications => self.render_notifications(cx),
                SettingsSection::Workspaces => self.render_workspaces(cx),
                SettingsSection::Diagnostics => self.render_diagnostics(cx),
                SettingsSection::Providers => div().into_any_element(),
            };

            div()
                .relative()
                .flex_1()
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

                        let handled = this.providers_panel.update(cx, |panel, cx| {
                            if panel.has_active_submodal() {
                                panel.dismiss_active_submodal(cx)
                            } else {
                                false
                            }
                        });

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
