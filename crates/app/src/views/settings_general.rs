//! `Settings -> General` panel for messaging shortcuts, queue/steer behavior, workspace trust,
//! display frame rate, and Windows Explorer shell integration.

use std::time::Duration;

use gpui::{Context, Entity, IntoElement, Render, Subscription, Window, px};
#[cfg(windows)]
use gpui::{InteractiveElement, ParentElement, SharedString, div};
use nmd_i18n::tr;
#[cfg(windows)]
use nmd_platform::shell_integration::{
    is_shell_integration_registered, register_shell_integration, unregister_shell_integration,
};
use nmd_protocol::state::FrameRateLimit;
use nmd_storage::preferences::BusySubmitBehavior;
use nmd_ui::SelectOption;
#[cfg(windows)]
use nmd_ui::{Disableable, SettingRow, ToggleSwitch};
#[cfg(windows)]
use tracing::warn;

use super::ShellOverlayState;
use super::settings_dialog::SettingsSection;
#[cfg(windows)]
use super::settings_helpers::OverlayToastExt;
use super::settings_helpers::{
    AUTO_PRE_TRUST_PREF, MONITOR_EXTERNAL_SESSIONS_PREF, PrefsBinder, observe_settings_section,
    send_shortcut_row, settings_group,
};
#[cfg(windows)]
use crate::app_identity::APP_SHELL_INTEGRATION_SPEC;
use crate::app_state::AppState;

pub(crate) struct GeneralSettingsPanel {
    store: Entity<AppState>,
    #[cfg(windows)]
    overlays: Entity<ShellOverlayState>,
    #[cfg(windows)]
    windows_context_menu_enabled: bool,
    #[cfg(windows)]
    windows_context_menu_busy: bool,
    #[cfg(windows)]
    windows_context_menu_seq: u64,
    _subscriptions: Vec<Subscription>,
}

impl GeneralSettingsPanel {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = observe_settings_section(
            &store,
            &overlays,
            SettingsSection::General,
            cx,
            |_, _, _| {},
        );

        Self {
            store,
            #[cfg(windows)]
            overlays,
            #[cfg(windows)]
            windows_context_menu_enabled: false,
            #[cfg(windows)]
            windows_context_menu_busy: false,
            #[cfg(windows)]
            windows_context_menu_seq: 0,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn on_activated(&mut self, _cx: &mut Context<Self>) {
        #[cfg(windows)]
        self.refresh_windows_context_menu(_cx);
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
                .background_executor()
                .spawn(async move { is_shell_integration_registered(&APP_SHELL_INTEGRATION_SPEC) })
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
                .background_executor()
                .spawn(async move {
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
}

impl Render for GeneralSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store_ref = self.store.read(cx);

        let vsync_label = match store_ref
            .display_refresh_interval()
            .and_then(refresh_rate_hz)
        {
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

        let show_merge_provider_skills = store_ref
            .runtime()
            .harnesses()
            .all()
            .iter()
            .any(|h| h.capabilities().supports_slash_skill_merge);

        let bind = PrefsBinder::app(&self.store, store_ref.preferences());

        let group = settings_group! { bind, cx;
            row(send_shortcut_row(&bind, "settings-send-key", cx));
            segmented("settings-queued", busy_submit_behavior, "settings.queued_messages", [
                (BusySubmitBehavior::Queue, "settings.queue_option"),
                (BusySubmitBehavior::Steer, "settings.steer_option"),
            ], desc: "settings.queued_messages_desc");
            when (show_merge_provider_skills) => {
                toggle("settings-merge-provider-skills", merge_provider_skills_in_slash, "settings.merge_provider_skills",
                    desc: "settings.merge_provider_skills_desc", debug: "settings-merge-provider-skills");
            }
            toggle_spec("settings-auto-pre-trust", AUTO_PRE_TRUST_PREF);
            toggle_spec("settings-monitor-external-sessions", MONITOR_EXTERNAL_SESSIONS_PREF,
                debug: "settings-monitor-external-sessions");
            toggle("settings-auto-load-external-images", auto_load_external_images, "settings.auto_load_external_images",
                desc: "settings.auto_load_external_images_desc", debug: "settings-auto-load-external-images");
            toggle("settings-confirm-close-tab", confirm_before_close_tab, "settings.confirm_close_tab");
            toggle("settings-confirm-close-window", confirm_before_close_window, "settings.confirm_close_window");
            toggle("settings-reduce-motion", reduce_motion, "settings.reduce_motion", desc: "settings.reduce_motion_desc");
            select("settings-frame-rate-select", frame_rate_limit, "settings.frame_rate_limit",
                FrameRateLimit::ALL.to_vec(), frame_rate_options, min_width: px(164.0));
        };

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

        group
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
