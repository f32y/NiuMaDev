//! Floating bottom-right `UpdateNotificationCard` rendered when a non-Sparkle update is
//! available, downloading, ready to install, waiting for idle turns, installing, or errored.

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, Styled, deferred, div, point, px,
};
use nmd_i18n::tr;
use nmd_ui::{
    ActiveTheme, Icon, IconButton, IconName, OVERLAY_PRIORITY_FLOATING_BANNER, OverlayMotion,
    Spinner, StyledExt, SurfaceRim, UiSize, h_stack, overlay_surface_transition, text_el,
};

use crate::app_state::AppState;
use crate::update::{AppUpdateStatus, UpdaterController};
use crate::views::update_presenter::{
    UpdateSnapshotView, UpdateSurface, render_download_progress, render_update_button,
};

/// Renders the floating update card with enter/exit transitions driven by `is_open`.
pub(crate) fn render_update_notification_card(
    updater: Entity<UpdaterController>,
    store: Entity<AppState>,
    is_open: bool,
    open_epoch: u64,
    cx: &App,
) -> Option<AnyElement> {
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

    let mut header = h_stack(8.0).w_full().child(icon_element).child(
        text_el(13.0, theme.fg_primary, title)
            .flex_min_w_0()
            .font_weight(FontWeight::SEMIBOLD),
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
        .relative()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .w(px(360.0))
        .max_w_full()
        .p(px(14.0))
        .surface(12.0, theme.border_strong, theme.bg_popover)
        .shadow(theme.shadow_popover.clone())
        .child(SurfaceRim::inset_hairline(px(12.0), theme.surface_hairline))
        .child(header);

    if is_open {
        card = card
            .occlude()
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            });
    }

    if let Some(desc) = body_text {
        card = card.child(text_el(12.0, theme.fg_secondary, desc).line_height(px(17.0)));
    }

    if snapshot.state.status == AppUpdateStatus::Downloading
        && let Some(progress) = snapshot.state.progress
    {
        card = card.child(render_download_progress(progress, 5.0, 11.0, 5.0, theme));
    }

    if let Some(actions) = render_card_actions(&updater, &snapshot, cx) {
        card = card.child(actions);
    }

    let animated_card = overlay_surface_transition(
        ("update-notification-card-anim", open_epoch as usize),
        is_open,
        OverlayMotion::popover(point(1.0, 1.0), px(10.0)),
        card,
    );

    let positioned = div()
        .absolute()
        .right(px(20.0))
        .bottom(px(20.0))
        .child(animated_card);

    Some(
        deferred(positioned)
            .with_priority(OVERLAY_PRIORITY_FLOATING_BANNER)
            .into_any_element(),
    )
}

fn render_card_actions(
    updater: &Entity<UpdaterController>,
    snapshot: &UpdateSnapshotView,
    cx: &App,
) -> Option<AnyElement> {
    let specs = snapshot.action_specs(UpdateSurface::FloatingCard, cx);

    if specs.is_empty() {
        return None;
    }

    let row = h_stack(8.0).justify_end().children(
        specs
            .into_iter()
            .map(|spec| render_update_button(spec, updater)),
    );

    Some(row.into_any_element())
}
