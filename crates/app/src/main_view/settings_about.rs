//! `Settings -> About` panel presenting app identity, system information, and software update
//! controls backed by `UpdaterController`.

use std::env::consts::{ARCH, OS};
use std::path::Path;

use chrono::{Local, TimeZone};
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, Styled, Subscription, Window, div, img, px,
};
use nmd_chat_ui::APP_ICON_ASSET_PATH;
use nmd_i18n::tr;
use nmd_protocol::state::{AppUpdateState, AppUpdateStatus, UpdateChannel, UpdateDownloadProgress};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconName, ProgressBar, SegmentOption,
    SegmentedControl, SettingGroup, SettingRow, ToastTone, ToggleSwitch, UiSize, UiTone,
};
use nmd_updater::GITHUB_RELEASES_URL;

use super::ShellOverlayState;
use super::onboarding_dialog::OnboardingMode;
use crate::app_store::AppStore;
use crate::update::UpdaterController;

pub(crate) struct AboutSettingsPanel {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    updater: Entity<UpdaterController>,
    release_notes_expanded: bool,
    _subscriptions: Vec<Subscription>,
}

impl AboutSettingsPanel {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        updater: Entity<UpdaterController>,
        cx: &mut Context<Self>,
    ) -> Self {
        let store_sub = cx.observe(&store, |_this, _store, cx| cx.notify());
        let updater_sub = cx.observe(&updater, |_this, _updater, cx| cx.notify());

        Self {
            store,
            overlays,
            updater,
            release_notes_expanded: false,
            _subscriptions: vec![store_sub, updater_sub],
        }
    }

    fn copy_system_info(&self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        let update_state = self.updater.read(cx).state().clone();

        let data_dir = store
            .bridge()
            .data_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_else(|| "in-memory".to_string());

        let channel = match update_state.channel {
            UpdateChannel::Stable => "stable",
            UpdateChannel::Nightly => "nightly",
        };

        let summary = format!(
            "NiuMaDev {}\nPlatform: {}/{}\nUpdate Channel: {}\nData Directory: {}",
            update_state.current_version, OS, ARCH, channel, data_dir
        );

        cx.write_to_clipboard(ClipboardItem::new_string(summary));

        self.overlays.update(cx, |overlays, cx| {
            overlays.push_toast(
                ToastTone::Success,
                tr!(cx, "about.system_info_copied"),
                None,
                cx,
            );
        });
    }

    fn render_identity_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let update_state = self.updater.read(cx).state().clone();
        let data_dir_path = store.bridge().data_dir().map(Path::to_path_buf);

        let channel_label = match update_state.channel {
            UpdateChannel::Stable => tr!(cx, "updates.channel_stable"),
            UpdateChannel::Nightly => tr!(cx, "updates.channel_nightly"),
        };

        let channel_tone = match update_state.channel {
            UpdateChannel::Stable => UiTone::Accent,
            UpdateChannel::Nightly => UiTone::Warn,
        };

        let mut actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(8.0))
            .child(
                div()
                    .debug_selector(|| "about-copy-system-info".to_string())
                    .child(
                        Button::new(
                            "about-copy-system-info-btn",
                            tr!(cx, "about.copy_system_info"),
                        )
                        .size(UiSize::Sm)
                        .secondary()
                        .icon(IconName::Copy)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.copy_system_info(cx);
                            },
                        )),
                    ),
            )
            .child(
                Button::new("about-view-releases-btn", tr!(cx, "about.view_releases"))
                    .size(UiSize::Sm)
                    .secondary()
                    .icon(IconName::ExternalLink)
                    .on_click(|_event, _window, cx| {
                        cx.open_url(GITHUB_RELEASES_URL);
                    }),
            );

        if let Some(path) = data_dir_path {
            actions = actions.child(
                Button::new("about-open-data-dir-btn", tr!(cx, "about.open_data_dir"))
                    .size(UiSize::Sm)
                    .secondary()
                    .icon(IconName::FolderOpen)
                    .on_click(move |_event, _window, cx| {
                        cx.reveal_path(&path);
                    }),
            );
        }

        let overlays_onboarding = self.overlays.clone();

        actions = actions.child(
            div()
                .debug_selector(|| "about-rerun-onboarding".to_string())
                .child(
                    Button::new(
                        "about-rerun-onboarding-btn",
                        tr!(cx, "about.rerun_onboarding"),
                    )
                    .size(UiSize::Sm)
                    .secondary()
                    .icon(IconName::Sparkles)
                    .on_click(move |_event, _window, cx| {
                        overlays_onboarding.update(cx, |overlays, cx| {
                            overlays.open_onboarding(OnboardingMode::Rerun, cx);
                        });
                    }),
                ),
        );

        div()
            .debug_selector(|| "settings-about-identity".to_string())
            .flex()
            .flex_col()
            .gap(px(14.0))
            .p(px(18.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(img(APP_ICON_ASSET_PATH).size(px(40.0)).flex_shrink_0())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(16.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.fg_primary)
                                            .child("NiuMaDev"),
                                    )
                                    .child(
                                        Badge::new(format!("v{}", update_state.current_version))
                                            .tone(UiTone::Neutral),
                                    )
                                    .child(Badge::new(channel_label).tone(channel_tone)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme.fg_muted)
                                    .child(tr!(cx, "about.subtitle")),
                            ),
                    ),
            )
            .child(actions)
            .into_any_element()
    }

    fn render_updates_group(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let prefs = store.preferences();
        let auto_check = prefs.auto_check_updates;
        let channel = prefs.update_channel;
        let busy_count = store.busy_chat_count();

        let (
            update_state,
            is_sparkle,
            can_check,
            waiting_for_idle,
            is_not_writable,
            release_page_url,
        ) = {
            let controller = self.updater.read(cx);

            (
                controller.state().clone(),
                controller.is_sparkle_managed(),
                controller.can_trigger_check(),
                controller.waiting_for_idle(),
                controller.is_not_writable_error(),
                controller.release_page_url(),
            )
        };

        let store_auto = self.store.clone();
        let store_channel = self.store.clone();

        let channel_index = match channel {
            UpdateChannel::Stable => 0,
            UpdateChannel::Nightly => 1,
        };

        let channel_control = SegmentedControl::new(
            "settings-update-channel",
            vec![
                SegmentOption::text(tr!(cx, "updates.channel_stable")),
                SegmentOption::text(tr!(cx, "updates.channel_nightly")),
            ],
            channel_index,
        )
        .compact(true)
        .on_select(move |index, _window, cx| {
            let next_channel = if *index == 1 {
                UpdateChannel::Nightly
            } else {
                UpdateChannel::Stable
            };

            store_channel.update(cx, |store, cx| {
                store.set_update_channel(next_channel, cx);
            });
        });

        let (status_badge_label, status_badge_tone) =
            status_badge_parts(&update_state, waiting_for_idle, cx);

        let status_description = build_status_description(
            &update_state,
            is_sparkle,
            waiting_for_idle,
            is_not_writable,
            busy_count,
            cx,
        );

        let status_actions = self.render_status_actions(
            &update_state,
            is_sparkle,
            can_check,
            waiting_for_idle,
            is_not_writable,
            busy_count,
            release_page_url.clone(),
            cx,
        );

        let mut group = SettingGroup::new()
            .title(tr!(cx, "updates.section_title"))
            .row(
                SettingRow::new(tr!(cx, "updates.auto_check")).control(
                    div()
                        .debug_selector(|| "about-auto-check-toggle".to_string())
                        .child(
                            ToggleSwitch::new("settings-auto-check-updates", auto_check).on_toggle(
                                move |next, _window, cx| {
                                    store_auto.update(cx, |store, cx| {
                                        store.set_auto_check_updates(*next, cx);
                                    });
                                },
                            ),
                        ),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "updates.channel")).control(
                    div()
                        .debug_selector(|| "about-update-channel".to_string())
                        .child(channel_control),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "updates.status_row"))
                    .description(status_description)
                    .control(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .justify_end()
                            .gap(px(8.0))
                            .child(Badge::new(status_badge_label).tone(status_badge_tone))
                            .child(status_actions),
                    ),
            );

        if update_state.status == AppUpdateStatus::Downloading
            && let Some(progress) = update_state.progress
        {
            group = group.row(
                div()
                    .debug_selector(|| "about-download-progress".to_string())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .w_full()
                    .px(px(16.0))
                    .py(px(12.0))
                    .child(ProgressBar::new((progress.percent / 100.0) as f32).height(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(format_progress_bytes(progress))
                            .child(format!("{:.0}%", progress.percent.clamp(0.0, 100.0))),
                    ),
            );
        }

        if update_state.status == AppUpdateStatus::Error && is_not_writable {
            let manual_url = release_page_url.clone();

            group = group.row(
                div()
                    .debug_selector(|| "about-not-writable-banner".to_string())
                    .flex()
                    .items_start()
                    .gap(px(10.0))
                    .w_full()
                    .px(px(16.0))
                    .py(px(12.0))
                    .bg(theme.warn.opacity(0.10))
                    .child(
                        div().pt(px(1.0)).child(
                            Icon::new(IconName::TriangleAlert)
                                .size(px(15.0))
                                .color(theme.warn),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(tr!(cx, "updates.not_writable_title")),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .line_height(px(17.0))
                                    .text_color(theme.fg_secondary)
                                    .child(tr!(cx, "updates.not_writable_desc")),
                            )
                            .child(
                                div().flex().items_center().gap(px(8.0)).child(
                                    div()
                                        .debug_selector(|| "about-download-manually".to_string())
                                        .child(
                                            Button::new(
                                                "about-not-writable-manual-btn",
                                                tr!(cx, "updates.download_manually"),
                                            )
                                            .size(UiSize::Xs)
                                            .primary()
                                            .icon(IconName::ExternalLink)
                                            .on_click(
                                                move |_event, _window, cx| {
                                                    cx.open_url(&manual_url);
                                                },
                                            ),
                                        ),
                                ),
                            ),
                    ),
            );
        }

        if let Some(release) = &update_state.release
            && !release.release_notes.trim().is_empty()
        {
            let expanded = self.release_notes_expanded;
            let notes = release.release_notes.clone();

            let toggle_label = if expanded {
                tr!(cx, "updates.hide_release_notes")
            } else {
                tr!(cx, "updates.show_release_notes")
            };

            let toggle_icon = if expanded {
                IconName::ChevronUp
            } else {
                IconName::ChevronDown
            };

            let mut notes_section = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .w_full()
                .px(px(16.0))
                .py(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "updates.release_notes")),
                        )
                        .child(
                            Button::new("about-toggle-release-notes", toggle_label)
                                .size(UiSize::Xs)
                                .ghost()
                                .icon(toggle_icon)
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.release_notes_expanded = !this.release_notes_expanded;

                                    cx.notify();
                                })),
                        ),
                );

            if expanded {
                notes_section = notes_section.child(
                    div()
                        .w_full()
                        .p(px(10.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_control)
                        .text_size(px(12.0))
                        .line_height(px(18.0))
                        .text_color(theme.fg_secondary)
                        .child(notes),
                );
            }

            group = group.row(notes_section);
        }

        group.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_status_actions(
        &self,
        update_state: &AppUpdateState,
        is_sparkle: bool,
        can_check: bool,
        waiting_for_idle: bool,
        is_not_writable: bool,
        busy_count: usize,
        release_page_url: String,
        cx: &App,
    ) -> AnyElement {
        let updater = self.updater.clone();

        if is_sparkle {
            return if update_state.enabled {
                div()
                    .debug_selector(|| "about-check-updates".to_string())
                    .child(
                        Button::new("about-sparkle-check-btn", tr!(cx, "updates.check_now"))
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::RefreshCw)
                            .disabled(!can_check)
                            .on_click(move |_event, _window, cx| {
                                updater.update(cx, |controller, cx| {
                                    controller.check_for_updates(true, cx);
                                });
                            }),
                    )
                    .into_any_element()
            } else {
                Button::new(
                    "about-disabled-releases-btn",
                    tr!(cx, "about.view_releases"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::ExternalLink)
                .on_click(move |_event, _window, cx| {
                    cx.open_url(&release_page_url);
                })
                .into_any_element()
            };
        }

        match update_state.status {
            AppUpdateStatus::Disabled => Button::new(
                "about-disabled-releases-btn",
                tr!(cx, "about.view_releases"),
            )
            .size(UiSize::Xs)
            .secondary()
            .icon(IconName::ExternalLink)
            .on_click(move |_event, _window, cx| {
                cx.open_url(&release_page_url);
            })
            .into_any_element(),
            AppUpdateStatus::Idle | AppUpdateStatus::UpToDate => div()
                .debug_selector(|| "about-check-updates".to_string())
                .child(
                    Button::new("about-check-updates-btn", tr!(cx, "updates.check_now"))
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::RefreshCw)
                        .disabled(!can_check)
                        .on_click(move |_event, _window, cx| {
                            updater.update(cx, |controller, cx| {
                                controller.check_for_updates(true, cx);
                            });
                        }),
                )
                .into_any_element(),
            AppUpdateStatus::Checking => {
                Button::new("about-checking-btn", tr!(cx, "updates.status_checking"))
                    .size(UiSize::Xs)
                    .secondary()
                    .loading(true)
                    .disabled(true)
                    .into_any_element()
            }
            AppUpdateStatus::Available => {
                let page_url = release_page_url;

                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Button::new(
                            "about-release-page-btn",
                            tr!(cx, "updates.view_release_page"),
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .icon(IconName::ExternalLink)
                        .on_click(move |_event, _window, cx| {
                            cx.open_url(&page_url);
                        }),
                    )
                    .child(
                        div()
                            .debug_selector(|| "about-download-update".to_string())
                            .child(
                                Button::new(
                                    "about-download-update-btn",
                                    tr!(cx, "updates.download_now"),
                                )
                                .size(UiSize::Xs)
                                .primary()
                                .on_click(
                                    move |_event, _window, cx| {
                                        updater.update(cx, |controller, cx| {
                                            controller.download_update(cx);
                                        });
                                    },
                                ),
                            ),
                    )
                    .into_any_element()
            }
            AppUpdateStatus::Downloading => div()
                .debug_selector(|| "about-cancel-download".to_string())
                .child(
                    Button::new("about-cancel-download-btn", tr!(cx, "updates.cancel"))
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(move |_event, _window, cx| {
                            updater.update(cx, |controller, cx| {
                                controller.cancel_download(cx);
                            });
                        }),
                )
                .into_any_element(),
            AppUpdateStatus::Downloaded if waiting_for_idle => {
                let updater_now = updater.clone();

                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Button::new("about-cancel-wait-btn", tr!(cx, "updates.cancel"))
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(move |_event, _window, cx| {
                                updater.update(cx, |controller, cx| {
                                    controller.cancel_waiting_for_idle(cx);
                                });
                            }),
                    )
                    .child(
                        div()
                            .debug_selector(|| "about-restart-now".to_string())
                            .child(
                                Button::new(
                                    "about-restart-now-btn",
                                    tr!(cx, "updates.restart_now"),
                                )
                                .size(UiSize::Xs)
                                .secondary()
                                .on_click(
                                    move |_event, _window, cx| {
                                        updater_now.update(cx, |controller, cx| {
                                            controller.install_and_restart(cx);
                                        });
                                    },
                                ),
                            ),
                    )
                    .into_any_element()
            }
            AppUpdateStatus::Downloaded => {
                if busy_count > 0 {
                    let updater_now = updater.clone();

                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .debug_selector(|| "about-restart-now".to_string())
                                .child(
                                    Button::new(
                                        "about-restart-now-btn",
                                        tr!(cx, "updates.restart_now"),
                                    )
                                    .size(UiSize::Xs)
                                    .secondary()
                                    .on_click(
                                        move |_event, _window, cx| {
                                            updater_now.update(cx, |controller, cx| {
                                                controller.install_and_restart(cx);
                                            });
                                        },
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .debug_selector(|| "about-restart-after-turn".to_string())
                                .child(
                                    Button::new(
                                        "about-restart-after-turn-btn",
                                        tr!(cx, "updates.restart_after_turn"),
                                    )
                                    .size(UiSize::Xs)
                                    .primary()
                                    .on_click(
                                        move |_event, _window, cx| {
                                            updater.update(cx, |controller, cx| {
                                                controller.schedule_install_when_idle(cx);
                                            });
                                        },
                                    ),
                                ),
                        )
                        .into_any_element()
                } else {
                    div()
                        .debug_selector(|| "about-restart-update".to_string())
                        .child(
                            Button::new(
                                "about-restart-update-btn",
                                tr!(cx, "updates.restart_to_update"),
                            )
                            .size(UiSize::Xs)
                            .primary()
                            .on_click(move |_event, _window, cx| {
                                updater.update(cx, |controller, cx| {
                                    controller.install_and_restart(cx);
                                });
                            }),
                        )
                        .into_any_element()
                }
            }
            AppUpdateStatus::Installing => {
                Button::new("about-installing-btn", tr!(cx, "updates.status_installing"))
                    .size(UiSize::Xs)
                    .secondary()
                    .loading(true)
                    .disabled(true)
                    .into_any_element()
            }
            AppUpdateStatus::Error => {
                let manual_url = release_page_url;
                let retry_updater = updater;

                let mut row = div().flex().items_center().gap(px(6.0));

                if !is_not_writable {
                    row = row.child(
                        Button::new(
                            "about-error-manual-btn",
                            tr!(cx, "updates.download_manually"),
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .icon(IconName::ExternalLink)
                        .on_click(move |_event, _window, cx| {
                            cx.open_url(&manual_url);
                        }),
                    );
                }

                row.child(
                    div()
                        .debug_selector(|| "about-retry-update".to_string())
                        .child(
                            Button::new("about-retry-btn", tr!(cx, "updates.retry"))
                                .size(UiSize::Xs)
                                .secondary()
                                .on_click(move |_event, _window, cx| {
                                    retry_updater.update(cx, |controller, cx| {
                                        controller.check_for_updates(true, cx);
                                    });
                                }),
                        ),
                )
                .into_any_element()
            }
        }
    }

    fn render_system_info_group(&self, cx: &mut Context<Self>) -> AnyElement {
        let update_state = self.updater.read(cx).state().clone();

        let channel_text = match update_state.channel {
            UpdateChannel::Stable => tr!(cx, "updates.channel_stable"),
            UpdateChannel::Nightly => tr!(cx, "updates.channel_nightly"),
        };

        let platform_text = format!("{OS} / {ARCH}");

        SettingGroup::new()
            .title(tr!(cx, "about.system_info_title"))
            .row(
                SettingRow::new(tr!(cx, "about.version"))
                    .control(Badge::new(update_state.current_version).tone(UiTone::Neutral)),
            )
            .row(
                SettingRow::new(tr!(cx, "about.platform"))
                    .control(Badge::new(platform_text).tone(UiTone::Neutral)),
            )
            .row(
                SettingRow::new(tr!(cx, "about.update_channel"))
                    .control(Badge::new(channel_text).tone(UiTone::Neutral)),
            )
            .row(
                SettingRow::new(tr!(cx, "about.license"))
                    .control(Badge::new("MIT").tone(UiTone::Neutral)),
            )
            .into_any_element()
    }
}

impl Render for AboutSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| "settings-about-panel".to_string())
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(self.render_identity_card(cx))
            .child(self.render_updates_group(cx))
            .child(self.render_system_info_group(cx))
    }
}

fn status_badge_parts(
    state: &AppUpdateState,
    waiting_for_idle: bool,
    cx: &App,
) -> (SharedString, UiTone) {
    match state.status {
        AppUpdateStatus::Disabled => (tr!(cx, "updates.status_disabled"), UiTone::Neutral),
        AppUpdateStatus::Idle => (tr!(cx, "updates.status_idle"), UiTone::Neutral),
        AppUpdateStatus::Checking => (tr!(cx, "updates.status_checking"), UiTone::Accent),
        AppUpdateStatus::UpToDate => (tr!(cx, "updates.status_up_to_date"), UiTone::Ok),
        AppUpdateStatus::Available => (tr!(cx, "updates.status_available"), UiTone::Accent),
        AppUpdateStatus::Downloading => (tr!(cx, "updates.status_downloading"), UiTone::Accent),
        AppUpdateStatus::Downloaded if waiting_for_idle => {
            (tr!(cx, "updates.status_waiting_idle"), UiTone::Warn)
        }
        AppUpdateStatus::Downloaded => (tr!(cx, "updates.status_downloaded"), UiTone::Ok),
        AppUpdateStatus::Installing => (tr!(cx, "updates.status_installing"), UiTone::Accent),
        AppUpdateStatus::Error => (tr!(cx, "updates.status_error"), UiTone::Danger),
    }
}

fn build_status_description(
    state: &AppUpdateState,
    is_sparkle: bool,
    waiting_for_idle: bool,
    is_not_writable: bool,
    busy_count: usize,
    cx: &App,
) -> SharedString {
    if !state.enabled {
        return state
            .disabled_reason
            .clone()
            .map(SharedString::from)
            .unwrap_or_else(|| tr!(cx, "updates.status_disabled"));
    }

    if is_sparkle {
        return tr!(cx, "updates.sparkle_managed_desc");
    }

    let version = state
        .release
        .as_ref()
        .map(|release| release.version.as_str())
        .unwrap_or("");

    match state.status {
        AppUpdateStatus::Idle | AppUpdateStatus::UpToDate => match state.checked_at_ms {
            Some(ts_ms) => tr!(cx, "updates.last_checked", time = format_timestamp(ts_ms)),
            None => tr!(cx, "updates.never_checked"),
        },
        AppUpdateStatus::Checking => tr!(cx, "updates.status_checking"),
        AppUpdateStatus::Available => tr!(cx, "updates.available_desc", version = version),
        AppUpdateStatus::Downloading => tr!(cx, "updates.downloading_title", version = version),
        AppUpdateStatus::Downloaded if waiting_for_idle => {
            tr!(cx, "updates.waiting_idle_desc", count = busy_count)
        }
        AppUpdateStatus::Downloaded if busy_count > 0 => {
            tr!(cx, "updates.downloaded_busy_desc", count = busy_count)
        }
        AppUpdateStatus::Downloaded => tr!(cx, "updates.downloaded_desc"),
        AppUpdateStatus::Installing => tr!(cx, "updates.installing_desc"),
        AppUpdateStatus::Error if is_not_writable => tr!(cx, "updates.not_writable_desc"),
        AppUpdateStatus::Error => state
            .error_message
            .clone()
            .map(SharedString::from)
            .unwrap_or_else(|| tr!(cx, "updates.error_title")),
        AppUpdateStatus::Disabled => tr!(cx, "updates.status_disabled"),
    }
}

fn format_timestamp(ts_ms: u64) -> String {
    let millis = i64::try_from(ts_ms).unwrap_or(0);

    Local
        .timestamp_millis_opt(millis)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".to_string())
}

pub(crate) fn format_progress_bytes(progress: UpdateDownloadProgress) -> String {
    let transferred = format_megabytes(progress.transferred);

    let total_part = if progress.total > 0.0 {
        format!("{transferred} / {}", format_megabytes(progress.total))
    } else {
        transferred
    };

    if progress.bytes_per_second >= 1024.0 {
        format!(
            "{total_part} · {}/s",
            format_megabytes(progress.bytes_per_second)
        )
    } else {
        total_part
    }
}

fn format_megabytes(bytes: f64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;

    if bytes >= MIB {
        format!("{:.1} MB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{:.0} KB", bytes / KIB)
    } else {
        format!("{:.0} B", bytes.max(0.0))
    }
}
