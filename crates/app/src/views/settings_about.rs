//! `Settings -> About` panel presenting app identity and software update controls backed by
//! `UpdaterController`.

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Subscription, Window, div, img, px,
};
use nmd_i18n::tr;
use nmd_protocol::state::UpdateChannel;
use nmd_ui::{
    ActiveTheme, Badge, Button, Icon, IconName, SettingRow, StyledExt, UiSize, UiTone, h_between,
    h_stack, h_wrap, text_el, v_stack,
};

use super::ShellOverlayState;
use super::app_actions::open_target;
use super::onboarding_dialog::OnboardingMode;
use super::settings_dialog::SettingsSection;
use super::settings_helpers::{
    PrefsBinder, observe_section_entity, observe_settings_section, settings_group,
};
use super::update_presenter::{
    UpdateAction, UpdateButtonSpec, UpdateButtonStyle, UpdateSnapshotView, UpdateSurface,
    render_download_progress, render_update_button,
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

        subscriptions.push(observe_section_entity(
            &updater,
            &overlays,
            SettingsSection::About,
            cx,
        ));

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

        let actions = h_wrap(8.0)
            .child(
                Button::new("about-view-releases-btn", tr!(cx, "about.view_releases"))
                    .size(UiSize::Sm)
                    .secondary()
                    .icon(IconName::ExternalLink)
                    .on_click(|_event, _window, cx| {
                        open_target(GITHUB_RELEASES_URL, false, None, None, cx);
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
                    open_target(GITHUB_THIRD_PARTY_LICENSES_URL, false, None, None, cx);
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
            .surface(12.0, theme.border_subtle, theme.bg_control)
            .child(
                h_stack(12.0)
                    .child(img(APP_ICON_ASSET_PATH).size(px(40.0)).flex_shrink_0())
                    .child(
                        v_stack(4.0)
                            .flex_min_w_0()
                            .child(
                                h_wrap(8.0)
                                    .child(
                                        text_el(16.0, theme.fg_primary, "NiuMaDev")
                                            .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(
                                        Badge::new(format!("v{}", update_state.current_version))
                                            .tone(UiTone::Neutral),
                                    )
                                    .child(Badge::new(channel_label).tone(channel_tone)),
                            )
                            .child(text_el(12.5, theme.fg_muted, tr!(cx, "about.subtitle"))),
                    ),
            )
            .child(actions)
            .into_any_element()
    }

    fn render_updates_group(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let snapshot = UpdateSnapshotView::read(&self.updater, &self.store, cx);
        let (status_badge_label, status_badge_tone) = snapshot.status_badge(cx);
        let status_description = snapshot.status_description(cx);
        let status_actions = self.render_status_actions(&snapshot, cx);
        let store_ref = self.store.read(cx);
        let bind = PrefsBinder::app(&self.store, store_ref.preferences());

        let mut group = settings_group! { bind, cx, title: "updates.section_title";
            row(SettingRow::new(tr!(cx, "about.version")).control(
                Badge::new(snapshot.state.current_version.clone()).tone(UiTone::Neutral),
            ));
            toggle("settings-auto-check-updates", auto_check_updates, "updates.auto_check",
                debug: "about-auto-check-toggle");
            segmented("settings-update-channel", update_channel, "updates.channel", [
                (UpdateChannel::Stable, "updates.channel_stable"),
                (UpdateChannel::Nightly, "updates.channel_nightly"),
            ], debug: "about-update-channel", compact: true);
            row(SettingRow::new(tr!(cx, "updates.status_row"))
                .description(status_description)
                .control(
                    h_wrap(8.0).justify_end()
                        .child(Badge::new(status_badge_label).tone(status_badge_tone))
                        .child(status_actions),
                ));
        };

        if snapshot.state.status == AppUpdateStatus::Downloading
            && let Some(progress) = snapshot.state.progress
        {
            group = group.row(
                render_download_progress(progress, 6.0, 11.5, 6.0, theme)
                    .debug_selector(|| "about-download-progress".to_string())
                    .w_full()
                    .pad_xy(16.0, 12.0),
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
                    .pad_xy(16.0, 12.0)
                    .bg(theme.warn.opacity(0.10))
                    .child(
                        div().pt(px(1.0)).child(
                            Icon::new(IconName::TriangleAlert)
                                .size(px(15.0))
                                .color(theme.warn),
                        ),
                    )
                    .child(
                        v_stack(8.0)
                            .flex_min_w_0()
                            .child(
                                text_el(
                                    12.5,
                                    theme.fg_primary,
                                    tr!(cx, "updates.not_writable_title"),
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .child(
                                text_el(
                                    12.0,
                                    theme.fg_secondary,
                                    tr!(cx, "updates.not_writable_desc"),
                                )
                                .line_height(px(17.0)),
                            )
                            .child(h_stack(8.0).child(render_update_button(
                                UpdateButtonSpec::action(
                                    "about-not-writable-manual-btn",
                                    tr!(cx, "updates.download_manually"),
                                    Some("about-download-manually"),
                                    Some(IconName::ExternalLink),
                                    UpdateButtonStyle::Primary,
                                    UpdateAction::OpenUrl(manual_url),
                                ),
                                &self.updater,
                            ))),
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

            let mut notes_section = v_stack(8.0).w_full().pad_xy(16.0, 10.0).child(
                h_between()
                    .child(
                        text_el(12.5, theme.fg_primary, tr!(cx, "updates.release_notes"))
                            .font_weight(FontWeight::MEDIUM),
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
                        .surface(8.0, theme.border_subtle, theme.bg_control)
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
        let specs = snapshot.action_specs(UpdateSurface::AboutPanel, cx);

        h_wrap(6.0)
            .justify_end()
            .children(
                specs
                    .into_iter()
                    .map(|spec| render_update_button(spec, updater)),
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
    }
}
