//! `Settings -> About` panel presenting app identity and software update controls backed by
//! `UpdaterController`.

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Subscription, Window, div, img, px,
};
use nmd_i18n::tr;
use nmd_protocol::state::UpdateChannel;
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconName, SettingGroup, SettingRow, UiSize,
    UiTone,
};

use super::ShellOverlayState;
use super::onboarding_dialog::OnboardingMode;
use super::settings_dialog::SettingsSection;
use super::settings_helpers::{PrefsBinder, observe_settings_section};
use super::update_presenter::{
    UpdateAction, UpdateButtonSpec, UpdateButtonStyle, UpdateSnapshotView,
    render_download_progress, render_loading_update_button, render_update_button,
};
use crate::APP_ICON_ASSET_PATH;
use crate::app_identity::{GITHUB_RELEASES_URL, GITHUB_THIRD_PARTY_LICENSES_URL};
use crate::app_state::AppState;
use crate::update::{AppUpdateStatus, UpdaterController};

pub(crate) struct AboutSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    updater: Entity<UpdaterController>,
    release_notes_expanded: bool,
    _subscriptions: Vec<Subscription>,
}

impl AboutSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        updater: Entity<UpdaterController>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions =
            observe_settings_section(&store, &overlays, SettingsSection::About, cx, |_, _, _| {});

        subscriptions.push(cx.observe(&updater, |this, _updater, cx| {
            if this
                .overlays
                .read(cx)
                .is_settings_section_active(SettingsSection::About)
            {
                cx.notify();
            }
        }));

        Self {
            store,
            overlays,
            updater,
            release_notes_expanded: false,
            _subscriptions: subscriptions,
        }
    }

    fn render_identity_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let update_state = self.updater.read(cx).state().clone();

        let channel_label = match update_state.channel {
            UpdateChannel::Stable => tr!(cx, "updates.channel_stable"),
            UpdateChannel::Nightly => tr!(cx, "updates.channel_nightly"),
        };

        let channel_tone = match update_state.channel {
            UpdateChannel::Stable => UiTone::Accent,
            UpdateChannel::Nightly => UiTone::Warn,
        };

        let overlays_onboarding = self.overlays.clone();

        let actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(8.0))
            .child(
                Button::new("about-view-releases-btn", tr!(cx, "about.view_releases"))
                    .size(UiSize::Sm)
                    .secondary()
                    .icon(IconName::ExternalLink)
                    .on_click(|_event, _window, cx| {
                        cx.open_url(GITHUB_RELEASES_URL);
                    }),
            )
            .child(
                Button::new(
                    "about-third-party-licenses-btn",
                    tr!(cx, "about.third_party_licenses"),
                )
                .size(UiSize::Sm)
                .secondary()
                .icon(IconName::ExternalLink)
                .on_click(|_event, _window, cx| {
                    cx.open_url(GITHUB_THIRD_PARTY_LICENSES_URL);
                }),
            )
            .child(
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

        let (auto_check, channel) = {
            let prefs = self.store.read(cx).preferences();
            (prefs.auto_check_updates, prefs.update_channel)
        };

        let snapshot = UpdateSnapshotView::read(&self.updater, &self.store, cx);
        let bind = PrefsBinder::app(&self.store);
        let (status_badge_label, status_badge_tone) = snapshot.status_badge(cx);
        let status_description = snapshot.status_description(cx);
        let status_actions = self.render_status_actions(&snapshot, cx);

        let mut group =
            SettingGroup::new()
                .title(tr!(cx, "updates.section_title"))
                .row(SettingRow::new(tr!(cx, "about.version")).control(
                    Badge::new(snapshot.state.current_version.clone()).tone(UiTone::Neutral),
                ))
                .row(bind.toggle(
                    "settings-auto-check-updates",
                    tr!(cx, "updates.auto_check"),
                    None,
                    auto_check,
                    Some("about-auto-check-toggle"),
                    |p, enabled| p.auto_check_updates = Some(enabled),
                ))
                .row(bind.segmented(
                    "settings-update-channel",
                    tr!(cx, "updates.channel"),
                    None,
                    &[
                        (UpdateChannel::Stable, tr!(cx, "updates.channel_stable")),
                        (UpdateChannel::Nightly, tr!(cx, "updates.channel_nightly")),
                    ],
                    channel,
                    Some("about-update-channel"),
                    true,
                    |p, next| p.update_channel = Some(next),
                ))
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

        if snapshot.state.status == AppUpdateStatus::Downloading
            && let Some(progress) = snapshot.state.progress
        {
            group = group.row(
                render_download_progress(progress, 6.0, 11.5, 6.0, theme)
                    .debug_selector(|| "about-download-progress".to_string())
                    .w_full()
                    .px(px(16.0))
                    .py(px(12.0)),
            );
        }

        if snapshot.state.status == AppUpdateStatus::Error && snapshot.is_not_writable {
            let manual_url = snapshot.release_page_url.clone();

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
                            .child(div().flex().items_center().gap(px(8.0)).child(
                                render_update_button(
                                    UpdateButtonSpec {
                                        id: "about-not-writable-manual-btn",
                                        label: tr!(cx, "updates.download_manually"),
                                        selector: Some("about-download-manually"),
                                        icon: Some(IconName::ExternalLink),
                                        style: UpdateButtonStyle::Primary,
                                        action: UpdateAction::OpenUrl(manual_url),
                                    },
                                    &self.updater,
                                ),
                            )),
                    ),
            );
        }

        if let Some(release) = &snapshot.state.release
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

    fn render_status_actions(&self, snapshot: &UpdateSnapshotView, cx: &App) -> AnyElement {
        let updater = &self.updater;
        let is_checking =
            !snapshot.is_sparkle && snapshot.state.status == AppUpdateStatus::Checking;
        let updater_check = updater.clone();

        let check_btn = Button::new("about-check-updates-btn", tr!(cx, "updates.check_now"))
            .size(UiSize::Xs)
            .secondary()
            .icon(IconName::RefreshCw)
            .loading(is_checking)
            .disabled(!snapshot.can_check)
            .debug_selector(|| "about-check-updates".to_string())
            .on_click(move |_event, _window, cx| {
                updater_check.update(cx, |controller, cx| {
                    controller.check_for_updates(true, cx);
                });
            })
            .into_any_element();

        let btn = |spec: UpdateButtonSpec| render_update_button(spec, updater);
        let url = snapshot.release_page_url.clone();

        let mut row = div()
            .flex()
            .items_center()
            .flex_wrap()
            .justify_end()
            .gap(px(6.0));

        if snapshot.is_sparkle {
            if !snapshot.state.enabled {
                row = row.child(btn(UpdateButtonSpec {
                    id: "about-disabled-releases-btn",
                    label: tr!(cx, "about.view_releases"),
                    selector: None,
                    icon: Some(IconName::ExternalLink),
                    style: UpdateButtonStyle::Secondary,
                    action: UpdateAction::OpenUrl(url),
                }));
            }

            return row.child(check_btn).into_any_element();
        }

        match snapshot.state.status {
            AppUpdateStatus::Disabled => row
                .child(btn(UpdateButtonSpec {
                    id: "about-disabled-releases-btn",
                    label: tr!(cx, "about.view_releases"),
                    selector: None,
                    icon: Some(IconName::ExternalLink),
                    style: UpdateButtonStyle::Secondary,
                    action: UpdateAction::OpenUrl(url),
                }))
                .child(check_btn)
                .into_any_element(),
            AppUpdateStatus::Idle | AppUpdateStatus::UpToDate | AppUpdateStatus::Checking => {
                row.child(check_btn).into_any_element()
            }
            AppUpdateStatus::Available => row
                .child(btn(UpdateButtonSpec {
                    id: "about-release-page-btn",
                    label: tr!(cx, "updates.view_release_page"),
                    selector: None,
                    icon: Some(IconName::ExternalLink),
                    style: UpdateButtonStyle::Ghost,
                    action: UpdateAction::OpenUrl(url),
                }))
                .child(check_btn)
                .child(btn(UpdateButtonSpec {
                    id: "about-download-update-btn",
                    label: tr!(cx, "updates.download_now"),
                    selector: Some("about-download-update"),
                    icon: None,
                    style: UpdateButtonStyle::Primary,
                    action: UpdateAction::Download,
                }))
                .into_any_element(),
            AppUpdateStatus::Downloading => row
                .child(check_btn)
                .child(btn(UpdateButtonSpec {
                    id: "about-cancel-download-btn",
                    label: tr!(cx, "updates.cancel"),
                    selector: Some("about-cancel-download"),
                    icon: None,
                    style: UpdateButtonStyle::Secondary,
                    action: UpdateAction::CancelDownload,
                }))
                .into_any_element(),
            AppUpdateStatus::Downloaded if snapshot.waiting_for_idle => row
                .child(btn(UpdateButtonSpec {
                    id: "about-cancel-wait-btn",
                    label: tr!(cx, "updates.cancel"),
                    selector: None,
                    icon: None,
                    style: UpdateButtonStyle::Ghost,
                    action: UpdateAction::CancelWait,
                }))
                .child(check_btn)
                .child(btn(UpdateButtonSpec {
                    id: "about-restart-now-btn",
                    label: tr!(cx, "updates.restart_now"),
                    selector: Some("about-restart-now"),
                    icon: None,
                    style: UpdateButtonStyle::Secondary,
                    action: UpdateAction::InstallAndRestart,
                }))
                .into_any_element(),
            AppUpdateStatus::Downloaded if snapshot.busy_count > 0 => row
                .child(check_btn)
                .child(btn(UpdateButtonSpec {
                    id: "about-restart-now-btn",
                    label: tr!(cx, "updates.restart_now"),
                    selector: Some("about-restart-now"),
                    icon: None,
                    style: UpdateButtonStyle::Secondary,
                    action: UpdateAction::InstallAndRestart,
                }))
                .child(btn(UpdateButtonSpec {
                    id: "about-restart-after-turn-btn",
                    label: tr!(cx, "updates.restart_after_turn"),
                    selector: Some("about-restart-after-turn"),
                    icon: None,
                    style: UpdateButtonStyle::Primary,
                    action: UpdateAction::ScheduleWhenIdle,
                }))
                .into_any_element(),
            AppUpdateStatus::Downloaded => row
                .child(check_btn)
                .child(btn(UpdateButtonSpec {
                    id: "about-restart-update-btn",
                    label: tr!(cx, "updates.restart_to_update"),
                    selector: Some("about-restart-update"),
                    icon: None,
                    style: UpdateButtonStyle::Primary,
                    action: UpdateAction::InstallAndRestart,
                }))
                .into_any_element(),
            AppUpdateStatus::Installing => row
                .child(check_btn)
                .child(render_loading_update_button(
                    "about-installing-btn",
                    tr!(cx, "updates.status_installing"),
                ))
                .into_any_element(),
            AppUpdateStatus::Error => {
                if !snapshot.is_not_writable {
                    row = row.child(btn(UpdateButtonSpec {
                        id: "about-error-manual-btn",
                        label: tr!(cx, "updates.download_manually"),
                        selector: None,
                        icon: Some(IconName::ExternalLink),
                        style: UpdateButtonStyle::Ghost,
                        action: UpdateAction::OpenUrl(url),
                    }));
                }

                row.child(check_btn).into_any_element()
            }
        }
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
    }
}
