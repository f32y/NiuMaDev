//! Floating bottom-right `UpdateNotificationCard` rendered when a non-Sparkle update is
//! available, downloading, ready to install, waiting for idle turns, installing, or errored.

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, Styled, deferred, div, px,
};
use nmd_i18n::tr;
use nmd_ui::{ActiveTheme, Icon, IconButton, IconName, OVERLAY_PRIORITY_TOAST, Spinner, UiSize};

use super::update_presenter::{
    UpdateAction, UpdateButtonSpec, UpdateButtonStyle, UpdateSnapshotView,
    render_download_progress, render_update_button,
};
use crate::app_state::AppState;
use crate::update::{AppUpdateStatus, UpdaterController};

/// Renders the floating update card when `updater.should_show_floating_card()` is true.
pub(crate) fn render_update_notification_card(
    updater: Entity<UpdaterController>,
    store: Entity<AppState>,
    cx: &App,
) -> Option<AnyElement> {
    if !updater.read(cx).should_show_floating_card() {
        return None;
    }

    let snapshot = UpdateSnapshotView::read(&updater, &store, cx);
    let theme = cx.theme();
    let version = snapshot.version();

    let (title, body_text, icon_element, dismissible) = match snapshot.state.status {
        AppUpdateStatus::Available => (
            tr!(cx, "updates.available_title", version = version),
            Some(snapshot.status_description(cx)),
            Icon::new(IconName::Sparkles)
                .size(px(15.0))
                .color(theme.accent)
                .into_any_element(),
            true,
        ),
        AppUpdateStatus::Downloading => (
            tr!(cx, "updates.downloading_title", version = version),
            None,
            Spinner::new().size(px(14.0)).into_any_element(),
            true,
        ),
        AppUpdateStatus::Downloaded if snapshot.waiting_for_idle => (
            tr!(cx, "updates.waiting_idle_title", version = version),
            Some(snapshot.status_description(cx)),
            Icon::new(IconName::Clock)
                .size(px(15.0))
                .color(theme.warn)
                .into_any_element(),
            true,
        ),
        AppUpdateStatus::Downloaded => (
            tr!(cx, "updates.downloaded_title", version = version),
            Some(snapshot.status_description(cx)),
            Icon::new(IconName::CircleCheck)
                .size(px(15.0))
                .color(theme.ok)
                .into_any_element(),
            true,
        ),
        AppUpdateStatus::Installing => (
            tr!(cx, "updates.installing_title", version = version),
            Some(snapshot.status_description(cx)),
            Spinner::new().size(px(14.0)).into_any_element(),
            false,
        ),
        AppUpdateStatus::Error if snapshot.is_not_writable => (
            tr!(cx, "updates.not_writable_title"),
            Some(snapshot.status_description(cx)),
            Icon::new(IconName::TriangleAlert)
                .size(px(15.0))
                .color(theme.warn)
                .into_any_element(),
            true,
        ),
        AppUpdateStatus::Error => (
            tr!(cx, "updates.error_title"),
            snapshot.state.error_message.clone().map(SharedString::from),
            Icon::new(IconName::CircleAlert)
                .size(px(15.0))
                .color(theme.danger)
                .into_any_element(),
            true,
        ),
        _ => return None,
    };

    let mut header = div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .w_full()
        .child(icon_element)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(title),
        );

    if dismissible {
        let updater_dismiss = updater.clone();

        header = header.child(
            IconButton::new("update-card-dismiss-btn", IconName::X)
                .size(UiSize::Xxs)
                .ghost()
                .rounded_full()
                .stop_propagation()
                .debug_selector(|| "update-card-dismiss".to_string())
                .on_click(move |_event, _window, cx| {
                    updater_dismiss.update(cx, UpdaterController::dismiss_floating_card);
                }),
        );
    }

    let mut card = div()
        .id("update-notification-card")
        .debug_selector(|| "update-notification-card".to_string())
        .occlude()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .w(px(360.0))
        .max_w_full()
        .p(px(14.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.bg_popover)
        .shadow(theme.shadow_popover.clone())
        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        })
        .child(header);

    if let Some(desc) = body_text {
        card = card.child(
            div()
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(theme.fg_secondary)
                .child(desc),
        );
    }

    if snapshot.state.status == AppUpdateStatus::Downloading
        && let Some(progress) = snapshot.state.progress
    {
        card = card.child(render_download_progress(progress, 5.0, 11.0, 5.0, theme));
    }

    if let Some(actions) = render_card_actions(&updater, &snapshot, cx) {
        card = card.child(actions);
    }

    let positioned = div()
        .absolute()
        .right(px(20.0))
        .bottom(px(20.0))
        .child(card);

    Some(
        deferred(positioned)
            .with_priority(OVERLAY_PRIORITY_TOAST.saturating_sub(1))
            .into_any_element(),
    )
}

fn render_card_actions(
    updater: &Entity<UpdaterController>,
    snapshot: &UpdateSnapshotView,
    cx: &App,
) -> Option<AnyElement> {
    let url = snapshot.release_page_url.clone();

    let specs: Vec<UpdateButtonSpec> = match snapshot.state.status {
        AppUpdateStatus::Available => vec![
            UpdateButtonSpec {
                id: "update-card-notes-btn",
                label: tr!(cx, "updates.view_release_page"),
                selector: None,
                icon: Some(IconName::ExternalLink),
                style: UpdateButtonStyle::Ghost,
                action: UpdateAction::OpenUrl(url),
            },
            UpdateButtonSpec {
                id: "update-card-download-btn",
                label: tr!(cx, "updates.download_short"),
                selector: Some("update-card-download"),
                icon: None,
                style: UpdateButtonStyle::Primary,
                action: UpdateAction::Download,
            },
        ],
        AppUpdateStatus::Downloading => vec![UpdateButtonSpec {
            id: "update-card-cancel-btn",
            label: tr!(cx, "updates.cancel"),
            selector: Some("update-card-cancel"),
            icon: None,
            style: UpdateButtonStyle::Secondary,
            action: UpdateAction::CancelDownload,
        }],
        AppUpdateStatus::Downloaded if snapshot.waiting_for_idle => vec![
            UpdateButtonSpec {
                id: "update-card-cancel-wait-btn",
                label: tr!(cx, "updates.cancel"),
                selector: Some("update-card-cancel-wait"),
                icon: None,
                style: UpdateButtonStyle::Ghost,
                action: UpdateAction::CancelWait,
            },
            UpdateButtonSpec {
                id: "update-card-restart-now-btn",
                label: tr!(cx, "updates.restart_now"),
                selector: Some("update-card-restart-now"),
                icon: None,
                style: UpdateButtonStyle::Secondary,
                action: UpdateAction::InstallAndRestart,
            },
        ],
        AppUpdateStatus::Downloaded if snapshot.busy_count > 0 => vec![
            UpdateButtonSpec {
                id: "update-card-restart-now-btn",
                label: tr!(cx, "updates.restart_now"),
                selector: Some("update-card-restart-now"),
                icon: None,
                style: UpdateButtonStyle::Secondary,
                action: UpdateAction::InstallAndRestart,
            },
            UpdateButtonSpec {
                id: "update-card-restart-after-turn-btn",
                label: tr!(cx, "updates.restart_after_turn"),
                selector: Some("update-card-restart-after-turn"),
                icon: None,
                style: UpdateButtonStyle::Primary,
                action: UpdateAction::ScheduleWhenIdle,
            },
        ],
        AppUpdateStatus::Downloaded => vec![
            UpdateButtonSpec {
                id: "update-card-later-btn",
                label: tr!(cx, "updates.later"),
                selector: None,
                icon: None,
                style: UpdateButtonStyle::Ghost,
                action: UpdateAction::DismissCard,
            },
            UpdateButtonSpec {
                id: "update-card-restart-btn",
                label: tr!(cx, "updates.restart_to_update"),
                selector: Some("update-card-restart"),
                icon: None,
                style: UpdateButtonStyle::Primary,
                action: UpdateAction::InstallAndRestart,
            },
        ],
        AppUpdateStatus::Error if snapshot.is_not_writable => vec![
            UpdateButtonSpec {
                id: "update-card-not-writable-later-btn",
                label: tr!(cx, "updates.later"),
                selector: None,
                icon: None,
                style: UpdateButtonStyle::Ghost,
                action: UpdateAction::DismissCard,
            },
            UpdateButtonSpec {
                id: "update-card-download-manually-btn",
                label: tr!(cx, "updates.download_manually"),
                selector: Some("update-card-download-manually"),
                icon: Some(IconName::ExternalLink),
                style: UpdateButtonStyle::Primary,
                action: UpdateAction::OpenUrl(url),
            },
        ],
        AppUpdateStatus::Error => vec![
            UpdateButtonSpec {
                id: "update-card-error-manual-btn",
                label: tr!(cx, "updates.download_manually"),
                selector: Some("update-card-download-manually"),
                icon: Some(IconName::ExternalLink),
                style: UpdateButtonStyle::Ghost,
                action: UpdateAction::OpenUrl(url),
            },
            UpdateButtonSpec {
                id: "update-card-retry-btn",
                label: tr!(cx, "updates.retry"),
                selector: Some("update-card-retry"),
                icon: None,
                style: UpdateButtonStyle::Primary,
                action: UpdateAction::CheckNow,
            },
        ],
        _ => return None,
    };

    let row = div()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .children(
            specs
                .into_iter()
                .map(|spec| render_update_button(spec, updater)),
        );

    Some(row.into_any_element())
}
