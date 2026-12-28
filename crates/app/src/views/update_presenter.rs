//! Shared software-update presentation model and UI builders reused by `AboutSettingsPanel`
//! and the floating `UpdateNotificationCard`.

use chrono::{Local, TimeZone};
use gpui::{
    AnyElement, App, Div, Entity, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, div, px,
};
use nmd_i18n::tr;
use nmd_ui::{
    Button, Disableable, IconName, ProgressBar, Theme, UiSize, UiTone, h_between, v_stack,
};
use nmd_updater::UpdateDownloadProgress;

use crate::app_identity::is_dev_build_version;
use crate::app_state::AppState;
use crate::update::{AppUpdateState, AppUpdateStatus, UpdaterController};
use crate::views::app_actions::open_target;
use crate::views::settings_helpers::format_compact_byte_size;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpdateSurface {
    FloatingCard,
    AboutPanel,
}

/// Snapshot of updater and busy-chat state shared between update surfaces.
pub(super) struct UpdateSnapshotView {
    pub(super) state: AppUpdateState,
    pub(super) is_sparkle: bool,
    pub(super) can_check: bool,
    pub(super) waiting_for_idle: bool,
    pub(super) is_not_writable: bool,
    pub(super) release_page_url: String,
    pub(super) busy_count: usize,
}

impl UpdateSnapshotView {
    pub(super) fn read(
        updater: &Entity<UpdaterController>,
        store: &Entity<AppState>,
        cx: &App,
    ) -> Self {
        let controller = updater.read(cx);

        Self {
            state: controller.state().clone(),
            is_sparkle: controller.is_sparkle_managed(),
            can_check: controller.can_trigger_check(),
            waiting_for_idle: controller.waiting_for_idle(),
            is_not_writable: controller.is_not_writable_error(),
            release_page_url: controller.release_page_url(),
            busy_count: store.read(cx).busy_chat_count(),
        }
    }

    pub(super) fn version(&self) -> &str {
        self.state
            .release
            .as_ref()
            .map(|release| release.version.as_str())
            .unwrap_or("")
    }

    pub(super) fn status_badge(&self, cx: &App) -> (SharedString, UiTone) {
        match self.state.status {
            AppUpdateStatus::Disabled => (tr!(cx, "updates.status_disabled"), UiTone::Neutral),
            AppUpdateStatus::Idle => (tr!(cx, "updates.status_idle"), UiTone::Neutral),
            AppUpdateStatus::Checking => (tr!(cx, "updates.status_checking"), UiTone::Accent),
            AppUpdateStatus::UpToDate => (tr!(cx, "updates.status_up_to_date"), UiTone::Ok),
            AppUpdateStatus::Available => (tr!(cx, "updates.status_available"), UiTone::Accent),
            AppUpdateStatus::Downloading => (tr!(cx, "updates.status_downloading"), UiTone::Accent),
            AppUpdateStatus::Downloaded if self.waiting_for_idle => {
                (tr!(cx, "updates.status_waiting_idle"), UiTone::Warn)
            }
            AppUpdateStatus::Downloaded => (tr!(cx, "updates.status_downloaded"), UiTone::Ok),
            AppUpdateStatus::Installing => (tr!(cx, "updates.status_installing"), UiTone::Accent),
            AppUpdateStatus::Error => (tr!(cx, "updates.status_error"), UiTone::Danger),
        }
    }

    pub(super) fn status_description(&self, cx: &App) -> SharedString {
        if !self.state.enabled {
            if let Some(reason) = &self.state.disabled_reason {
                return SharedString::from(reason.clone());
            }

            if is_dev_build_version(&self.state.current_version) {
                return tr!(cx, "updates.dev_build_disabled_desc");
            }

            return tr!(cx, "updates.status_disabled");
        }

        if self.is_sparkle {
            return tr!(cx, "updates.sparkle_managed_desc");
        }

        let version = self.version();

        match self.state.status {
            AppUpdateStatus::Idle | AppUpdateStatus::UpToDate => match self.state.checked_at_ms {
                Some(ts_ms) => tr!(cx, "updates.last_checked", time = format_timestamp(ts_ms)),
                None => tr!(cx, "updates.never_checked"),
            },
            AppUpdateStatus::Checking => tr!(cx, "updates.status_checking"),
            AppUpdateStatus::Available => tr!(cx, "updates.available_desc", version = version),
            AppUpdateStatus::Downloading => tr!(cx, "updates.downloading_title", version = version),
            AppUpdateStatus::Downloaded if self.waiting_for_idle => {
                tr!(cx, "updates.waiting_idle_desc", count = self.busy_count)
            }
            AppUpdateStatus::Downloaded if self.busy_count > 0 => {
                tr!(cx, "updates.downloaded_busy_desc", count = self.busy_count)
            }
            AppUpdateStatus::Downloaded => tr!(cx, "updates.downloaded_desc"),
            AppUpdateStatus::Installing => tr!(cx, "updates.installing_desc"),
            AppUpdateStatus::Error if self.is_not_writable => tr!(cx, "updates.not_writable_desc"),
            AppUpdateStatus::Error => self
                .state
                .error_message
                .clone()
                .map(SharedString::from)
                .unwrap_or_else(|| tr!(cx, "updates.error_title")),
            AppUpdateStatus::Disabled => tr!(cx, "updates.status_disabled"),
        }
    }

    /// Returns the ordered action button specifications for either update surface.
    pub(super) fn action_specs(&self, surface: UpdateSurface, cx: &App) -> Vec<UpdateButtonSpec> {
        let url = self.release_page_url.clone();

        let check_now = || UpdateButtonSpec {
            id: "about-check-updates-btn",
            label: tr!(cx, "updates.check_now"),
            selector: Some("about-check-updates"),
            icon: Some(IconName::RefreshCw),
            style: UpdateButtonStyle::Secondary,
            loading: !self.is_sparkle && self.state.status == AppUpdateStatus::Checking,
            disabled: !self.can_check,
            action: Some(UpdateAction::CheckNow),
        };

        if surface == UpdateSurface::AboutPanel && self.is_sparkle {
            let mut specs = Vec::new();

            if !self.state.enabled {
                specs.push(UpdateButtonSpec::action(
                    "about-disabled-releases-btn",
                    tr!(cx, "about.view_releases"),
                    None,
                    Some(IconName::ExternalLink),
                    UpdateButtonStyle::Secondary,
                    UpdateAction::OpenUrl(url),
                ));
            }

            specs.push(check_now());

            return specs;
        }

        match (surface, self.state.status) {
            (UpdateSurface::AboutPanel, AppUpdateStatus::Disabled) => vec![
                UpdateButtonSpec::action(
                    "about-disabled-releases-btn",
                    tr!(cx, "about.view_releases"),
                    None,
                    Some(IconName::ExternalLink),
                    UpdateButtonStyle::Secondary,
                    UpdateAction::OpenUrl(url),
                ),
                check_now(),
            ],
            (
                UpdateSurface::AboutPanel,
                AppUpdateStatus::Idle | AppUpdateStatus::UpToDate | AppUpdateStatus::Checking,
            ) => vec![check_now()],
            (UpdateSurface::AboutPanel, AppUpdateStatus::Available) => vec![
                UpdateButtonSpec::action(
                    "about-release-page-btn",
                    tr!(cx, "updates.view_release_page"),
                    None,
                    Some(IconName::ExternalLink),
                    UpdateButtonStyle::Ghost,
                    UpdateAction::OpenUrl(url),
                ),
                check_now(),
                UpdateButtonSpec::action(
                    "about-download-update-btn",
                    tr!(cx, "updates.download_now"),
                    Some("about-download-update"),
                    None,
                    UpdateButtonStyle::Primary,
                    UpdateAction::Download,
                ),
            ],
            (UpdateSurface::FloatingCard, AppUpdateStatus::Available) => vec![
                UpdateButtonSpec::action(
                    "update-card-notes-btn",
                    tr!(cx, "updates.view_release_page"),
                    None,
                    Some(IconName::ExternalLink),
                    UpdateButtonStyle::Ghost,
                    UpdateAction::OpenUrl(url),
                ),
                UpdateButtonSpec::action(
                    "update-card-download-btn",
                    tr!(cx, "updates.download_short"),
                    Some("update-card-download"),
                    None,
                    UpdateButtonStyle::Primary,
                    UpdateAction::Download,
                ),
            ],
            (UpdateSurface::AboutPanel, AppUpdateStatus::Downloading) => vec![
                check_now(),
                UpdateButtonSpec::action(
                    "about-cancel-download-btn",
                    tr!(cx, "updates.cancel"),
                    Some("about-cancel-download"),
                    None,
                    UpdateButtonStyle::Secondary,
                    UpdateAction::CancelDownload,
                ),
            ],
            (UpdateSurface::FloatingCard, AppUpdateStatus::Downloading) => {
                vec![UpdateButtonSpec::action(
                    "update-card-cancel-btn",
                    tr!(cx, "updates.cancel"),
                    Some("update-card-cancel"),
                    None,
                    UpdateButtonStyle::Secondary,
                    UpdateAction::CancelDownload,
                )]
            }
            (UpdateSurface::AboutPanel, AppUpdateStatus::Downloaded) if self.waiting_for_idle => {
                vec![
                    UpdateButtonSpec::action(
                        "about-cancel-wait-btn",
                        tr!(cx, "updates.cancel"),
                        None,
                        None,
                        UpdateButtonStyle::Ghost,
                        UpdateAction::CancelWait,
                    ),
                    check_now(),
                    UpdateButtonSpec::action(
                        "about-restart-now-btn",
                        tr!(cx, "updates.restart_now"),
                        Some("about-restart-now"),
                        None,
                        UpdateButtonStyle::Secondary,
                        UpdateAction::InstallAndRestart,
                    ),
                ]
            }
            (UpdateSurface::FloatingCard, AppUpdateStatus::Downloaded) if self.waiting_for_idle => {
                vec![
                    UpdateButtonSpec::action(
                        "update-card-cancel-wait-btn",
                        tr!(cx, "updates.cancel"),
                        Some("update-card-cancel-wait"),
                        None,
                        UpdateButtonStyle::Ghost,
                        UpdateAction::CancelWait,
                    ),
                    UpdateButtonSpec::action(
                        "update-card-restart-now-btn",
                        tr!(cx, "updates.restart_now"),
                        Some("update-card-restart-now"),
                        None,
                        UpdateButtonStyle::Secondary,
                        UpdateAction::InstallAndRestart,
                    ),
                ]
            }
            (UpdateSurface::AboutPanel, AppUpdateStatus::Downloaded) if self.busy_count > 0 => {
                vec![
                    check_now(),
                    UpdateButtonSpec::action(
                        "about-restart-now-btn",
                        tr!(cx, "updates.restart_now"),
                        Some("about-restart-now"),
                        None,
                        UpdateButtonStyle::Secondary,
                        UpdateAction::InstallAndRestart,
                    ),
                    UpdateButtonSpec::action(
                        "about-restart-after-turn-btn",
                        tr!(cx, "updates.restart_after_turn"),
                        Some("about-restart-after-turn"),
                        None,
                        UpdateButtonStyle::Primary,
                        UpdateAction::ScheduleWhenIdle,
                    ),
                ]
            }
            (UpdateSurface::FloatingCard, AppUpdateStatus::Downloaded) if self.busy_count > 0 => {
                vec![
                    UpdateButtonSpec::action(
                        "update-card-restart-now-btn",
                        tr!(cx, "updates.restart_now"),
                        Some("update-card-restart-now"),
                        None,
                        UpdateButtonStyle::Secondary,
                        UpdateAction::InstallAndRestart,
                    ),
                    UpdateButtonSpec::action(
                        "update-card-restart-after-turn-btn",
                        tr!(cx, "updates.restart_after_turn"),
                        Some("update-card-restart-after-turn"),
                        None,
                        UpdateButtonStyle::Primary,
                        UpdateAction::ScheduleWhenIdle,
                    ),
                ]
            }
            (UpdateSurface::AboutPanel, AppUpdateStatus::Downloaded) => vec![
                check_now(),
                UpdateButtonSpec::action(
                    "about-restart-update-btn",
                    tr!(cx, "updates.restart_to_update"),
                    Some("about-restart-update"),
                    None,
                    UpdateButtonStyle::Primary,
                    UpdateAction::InstallAndRestart,
                ),
            ],
            (UpdateSurface::FloatingCard, AppUpdateStatus::Downloaded) => vec![
                UpdateButtonSpec::action(
                    "update-card-later-btn",
                    tr!(cx, "updates.later"),
                    None,
                    None,
                    UpdateButtonStyle::Ghost,
                    UpdateAction::DismissCard,
                ),
                UpdateButtonSpec::action(
                    "update-card-restart-btn",
                    tr!(cx, "updates.restart_to_update"),
                    Some("update-card-restart"),
                    None,
                    UpdateButtonStyle::Primary,
                    UpdateAction::InstallAndRestart,
                ),
            ],
            (UpdateSurface::AboutPanel, AppUpdateStatus::Installing) => vec![
                check_now(),
                UpdateButtonSpec {
                    id: "about-installing-btn",
                    label: tr!(cx, "updates.status_installing"),
                    selector: None,
                    icon: None,
                    style: UpdateButtonStyle::Secondary,
                    loading: true,
                    disabled: true,
                    action: None,
                },
            ],
            (UpdateSurface::AboutPanel, AppUpdateStatus::Error) if self.is_not_writable => {
                vec![check_now()]
            }
            (UpdateSurface::AboutPanel, AppUpdateStatus::Error) => vec![
                UpdateButtonSpec::action(
                    "about-error-manual-btn",
                    tr!(cx, "updates.download_manually"),
                    None,
                    Some(IconName::ExternalLink),
                    UpdateButtonStyle::Ghost,
                    UpdateAction::OpenUrl(url),
                ),
                check_now(),
            ],
            (UpdateSurface::FloatingCard, AppUpdateStatus::Error) if self.is_not_writable => vec![
                UpdateButtonSpec::action(
                    "update-card-not-writable-later-btn",
                    tr!(cx, "updates.later"),
                    None,
                    None,
                    UpdateButtonStyle::Ghost,
                    UpdateAction::DismissCard,
                ),
                UpdateButtonSpec::action(
                    "update-card-download-manually-btn",
                    tr!(cx, "updates.download_manually"),
                    Some("update-card-download-manually"),
                    Some(IconName::ExternalLink),
                    UpdateButtonStyle::Primary,
                    UpdateAction::OpenUrl(url),
                ),
            ],
            (UpdateSurface::FloatingCard, AppUpdateStatus::Error) => vec![
                UpdateButtonSpec::action(
                    "update-card-error-manual-btn",
                    tr!(cx, "updates.download_manually"),
                    Some("update-card-download-manually"),
                    Some(IconName::ExternalLink),
                    UpdateButtonStyle::Ghost,
                    UpdateAction::OpenUrl(url),
                ),
                UpdateButtonSpec::action(
                    "update-card-retry-btn",
                    tr!(cx, "updates.retry"),
                    Some("update-card-retry"),
                    None,
                    UpdateButtonStyle::Primary,
                    UpdateAction::CheckNow,
                ),
            ],
            (UpdateSurface::FloatingCard, _) => Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpdateButtonStyle {
    Primary,
    Secondary,
    Ghost,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum UpdateAction {
    CheckNow,
    Download,
    CancelDownload,
    CancelWait,
    InstallAndRestart,
    ScheduleWhenIdle,
    DismissCard,
    OpenUrl(String),
}

pub(super) struct UpdateButtonSpec {
    pub(super) id: &'static str,
    pub(super) label: SharedString,
    pub(super) selector: Option<&'static str>,
    pub(super) icon: Option<IconName>,
    pub(super) style: UpdateButtonStyle,
    pub(super) loading: bool,
    pub(super) disabled: bool,
    pub(super) action: Option<UpdateAction>,
}

impl UpdateButtonSpec {
    pub(super) fn action(
        id: &'static str,
        label: SharedString,
        selector: Option<&'static str>,
        icon: Option<IconName>,
        style: UpdateButtonStyle,
        action: UpdateAction,
    ) -> Self {
        Self {
            id,
            label,
            selector,
            icon,
            style,
            loading: false,
            disabled: false,
            action: Some(action),
        }
    }
}

pub(super) fn render_update_button(
    spec: UpdateButtonSpec,
    updater: &Entity<UpdaterController>,
) -> AnyElement {
    let mut btn = Button::new(spec.id, spec.label)
        .size(UiSize::Xs)
        .loading(spec.loading)
        .disabled(spec.disabled);

    btn = match spec.style {
        UpdateButtonStyle::Primary => btn.primary(),
        UpdateButtonStyle::Secondary => btn.secondary(),
        UpdateButtonStyle::Ghost => btn.ghost(),
    };

    if let Some(icon) = spec.icon {
        btn = btn.icon(icon);
    }

    if let Some(action) = spec.action {
        let updater = updater.clone();

        btn = btn.on_click(move |_event, _window, cx| match &action {
            UpdateAction::CheckNow => updater.update(cx, |c, cx| c.check_for_updates(true, cx)),
            UpdateAction::Download => updater.update(cx, UpdaterController::download_update),
            UpdateAction::CancelDownload => updater.update(cx, UpdaterController::cancel_download),
            UpdateAction::CancelWait => {
                updater.update(cx, UpdaterController::cancel_waiting_for_idle);
            }
            UpdateAction::InstallAndRestart => {
                updater.update(cx, UpdaterController::install_and_restart);
            }
            UpdateAction::ScheduleWhenIdle => {
                updater.update(cx, UpdaterController::schedule_install_when_idle);
            }
            UpdateAction::DismissCard => {
                updater.update(cx, UpdaterController::dismiss_floating_card);
            }
            UpdateAction::OpenUrl(url) => open_target(url, false, None, None, cx),
        });
    }

    if let Some(selector) = spec.selector {
        div()
            .debug_selector(move || selector.to_string())
            .child(btn)
            .into_any_element()
    } else {
        btn.into_any_element()
    }
}

pub(super) fn render_download_progress(
    progress: UpdateDownloadProgress,
    bar_height: f32,
    font_size: f32,
    gap_px: f32,
    theme: &Theme,
) -> Div {
    v_stack(gap_px)
        .child(ProgressBar::new((progress.percent / 100.0) as f32).height(bar_height))
        .child(
            h_between()
                .text_size(px(font_size))
                .text_color(theme.fg_muted)
                .child(format_progress_bytes(progress))
                .child(format!("{:.0}%", progress.percent.clamp(0.0, 100.0))),
        )
}

pub(crate) fn format_progress_bytes(progress: UpdateDownloadProgress) -> String {
    let transferred = format_compact_byte_size(progress.transferred);

    let total_part = if progress.total > 0.0 {
        format!(
            "{transferred} / {}",
            format_compact_byte_size(progress.total)
        )
    } else {
        transferred
    };

    if progress.bytes_per_second >= 1024.0 {
        format!(
            "{total_part} · {}/s",
            format_compact_byte_size(progress.bytes_per_second)
        )
    } else {
        total_part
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

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::state::UpdateChannel;

    use super::{UpdateAction, UpdateSnapshotView, UpdateSurface};
    use crate::update::{AppUpdateState, AppUpdateStatus};

    fn snapshot(status: AppUpdateStatus) -> UpdateSnapshotView {
        UpdateSnapshotView {
            state: AppUpdateState {
                status,
                enabled: status != AppUpdateStatus::Disabled,
                disabled_reason: None,
                current_version: "1.0.0".to_string(),
                channel: UpdateChannel::Stable,
                auto_check: true,
                checked_at_ms: None,
                release: None,
                progress: None,
                error_message: None,
            },
            is_sparkle: false,
            can_check: true,
            waiting_for_idle: false,
            is_not_writable: false,
            release_page_url: "https://example.com/releases".to_string(),
            busy_count: 0,
        }
    }

    #[gpui::test]
    async fn action_specs_matrix_matches_both_surfaces(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(UiLocale(ResolvedLocale::En));

            // Available: FloatingCard has OpenUrl + Download; AboutPanel adds CheckNow in the middle.
            let avail = snapshot(AppUpdateStatus::Available);

            let card_actions: Vec<_> = avail
                .action_specs(UpdateSurface::FloatingCard, cx)
                .into_iter()
                .map(|s| (s.id, s.action))
                .collect();

            assert_eq!(
                card_actions,
                vec![
                    (
                        "update-card-notes-btn",
                        Some(UpdateAction::OpenUrl(
                            "https://example.com/releases".to_string()
                        ))
                    ),
                    ("update-card-download-btn", Some(UpdateAction::Download)),
                ]
            );

            let about_ids: Vec<_> = avail
                .action_specs(UpdateSurface::AboutPanel, cx)
                .into_iter()
                .map(|s| s.id)
                .collect();

            assert_eq!(
                about_ids,
                vec![
                    "about-release-page-btn",
                    "about-check-updates-btn",
                    "about-download-update-btn",
                ]
            );

            // Downloaded while busy offers Restart Now + Restart After Turn on both surfaces.
            let mut downloaded_busy = snapshot(AppUpdateStatus::Downloaded);
            downloaded_busy.busy_count = 2;

            let card_busy: Vec<_> = downloaded_busy
                .action_specs(UpdateSurface::FloatingCard, cx)
                .into_iter()
                .map(|s| s.action)
                .collect();

            assert_eq!(
                card_busy,
                vec![
                    Some(UpdateAction::InstallAndRestart),
                    Some(UpdateAction::ScheduleWhenIdle),
                ]
            );

            // Downloaded waiting for idle offers CancelWait + InstallAndRestart.
            let mut waiting = snapshot(AppUpdateStatus::Downloaded);
            waiting.waiting_for_idle = true;

            let about_wait: Vec<_> = waiting
                .action_specs(UpdateSurface::AboutPanel, cx)
                .into_iter()
                .map(|s| s.action)
                .collect();

            assert_eq!(
                about_wait,
                vec![
                    Some(UpdateAction::CancelWait),
                    Some(UpdateAction::CheckNow),
                    Some(UpdateAction::InstallAndRestart),
                ]
            );

            // Installing: empty on FloatingCard, disabled loading indicator on AboutPanel.
            let installing = snapshot(AppUpdateStatus::Installing);

            assert!(
                installing
                    .action_specs(UpdateSurface::FloatingCard, cx)
                    .is_empty()
            );

            let about_installing = installing.action_specs(UpdateSurface::AboutPanel, cx);
            assert_eq!(about_installing.len(), 2);
            assert!(about_installing[1].loading && about_installing[1].disabled);
            assert!(about_installing[1].action.is_none());

            // Error not_writable: AboutPanel omits duplicate manual link (shown in banner);
            // FloatingCard shows Later + Download Manually.
            let mut not_writable = snapshot(AppUpdateStatus::Error);
            not_writable.is_not_writable = true;

            assert_eq!(
                not_writable
                    .action_specs(UpdateSurface::AboutPanel, cx)
                    .into_iter()
                    .map(|s| s.id)
                    .collect::<Vec<_>>(),
                vec!["about-check-updates-btn"]
            );
            assert_eq!(
                not_writable
                    .action_specs(UpdateSurface::FloatingCard, cx)
                    .into_iter()
                    .map(|s| s.id)
                    .collect::<Vec<_>>(),
                vec![
                    "update-card-not-writable-later-btn",
                    "update-card-download-manually-btn",
                ]
            );

            // Sparkle enabled only shows CheckNow on AboutPanel.
            let mut sparkle = snapshot(AppUpdateStatus::Available);
            sparkle.is_sparkle = true;

            assert_eq!(
                sparkle
                    .action_specs(UpdateSurface::AboutPanel, cx)
                    .into_iter()
                    .map(|s| s.id)
                    .collect::<Vec<_>>(),
                vec!["about-check-updates-btn"]
            );

            // Dev Build (0.1.0) shows localized disabled copy and disables CheckNow.
            let mut dev_build = snapshot(AppUpdateStatus::Disabled);
            dev_build.state.current_version = "0.1.0".to_string();
            dev_build.can_check = false;

            assert_eq!(
                dev_build.status_description(cx).as_ref(),
                "Update checks are disabled in Dev Build."
            );
            let dev_actions = dev_build.action_specs(UpdateSurface::AboutPanel, cx);
            assert_eq!(dev_actions.len(), 2);
            assert_eq!(dev_actions[1].id, "about-check-updates-btn");
            assert!(dev_actions[1].disabled);
        });
    }
}
