//! Shared software-update presentation model and UI builders reused by `AboutSettingsPanel`
//! and the floating `UpdateNotificationCard`.

use chrono::{Local, TimeZone};
use gpui::{
    AnyElement, App, Div, Entity, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, div, px,
};
use nmd_i18n::tr;
use nmd_ui::{Button, Disableable, IconName, ProgressBar, Theme, UiSize, UiTone};
use nmd_updater::UpdateDownloadProgress;

use super::settings_helpers::format_compact_byte_size;
use crate::app_state::AppState;
use crate::update::{AppUpdateState, AppUpdateStatus, UpdaterController};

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
            return self
                .state
                .disabled_reason
                .clone()
                .map(SharedString::from)
                .unwrap_or_else(|| tr!(cx, "updates.status_disabled"));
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
}

#[derive(Clone, Copy)]
pub(super) enum UpdateButtonStyle {
    Primary,
    Secondary,
    Ghost,
}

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
    pub(super) action: UpdateAction,
}

pub(super) fn render_update_button(
    spec: UpdateButtonSpec,
    updater: &Entity<UpdaterController>,
) -> AnyElement {
    let mut btn = Button::new(spec.id, spec.label).size(UiSize::Xs);

    btn = match spec.style {
        UpdateButtonStyle::Primary => btn.primary(),
        UpdateButtonStyle::Secondary => btn.secondary(),
        UpdateButtonStyle::Ghost => btn.ghost(),
    };

    if let Some(icon) = spec.icon {
        btn = btn.icon(icon);
    }

    let updater = updater.clone();

    let btn = btn.on_click(move |_event, _window, cx| match &spec.action {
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
        UpdateAction::DismissCard => updater.update(cx, UpdaterController::dismiss_floating_card),
        UpdateAction::OpenUrl(url) => cx.open_url(url),
    });

    if let Some(selector) = spec.selector {
        div()
            .debug_selector(move || selector.to_string())
            .child(btn)
            .into_any_element()
    } else {
        btn.into_any_element()
    }
}

pub(super) fn render_loading_update_button(id: &'static str, label: SharedString) -> AnyElement {
    Button::new(id, label)
        .size(UiSize::Xs)
        .secondary()
        .loading(true)
        .disabled(true)
        .into_any_element()
}

pub(super) fn render_download_progress(
    progress: UpdateDownloadProgress,
    bar_height: f32,
    font_size: f32,
    gap_px: f32,
    theme: &Theme,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(gap_px))
        .child(ProgressBar::new((progress.percent / 100.0) as f32).height(bar_height))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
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
