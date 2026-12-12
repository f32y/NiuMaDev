//! Floating bottom-right `UpdateNotificationCard` rendered when a non-Sparkle update is
//! available, downloading, ready to install, waiting for idle turns, installing, or errored.

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, Styled, deferred, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::state::AppUpdateStatus;
use nmd_ui::{
    ActiveTheme, Button, Icon, IconName, OVERLAY_PRIORITY_TOAST, ProgressBar, Spinner, UiSize,
};

use super::settings_about::format_progress_bytes;
use crate::app_store::AppStore;
use crate::update::UpdaterController;

/// Renders the floating update card when `updater.should_show_floating_card()` is true.
pub(crate) fn render_update_notification_card(
    updater: Entity<UpdaterController>,
    store: Entity<AppStore>,
    has_visible_toasts: bool,
    cx: &App,
) -> Option<AnyElement> {
    let (state, waiting_for_idle, is_not_writable, release_page_url) = {
        let controller = updater.read(cx);

        if !controller.should_show_floating_card() {
            return None;
        }

        (
            controller.state().clone(),
            controller.waiting_for_idle(),
            controller.is_not_writable_error(),
            controller.release_page_url(),
        )
    };

    let busy_count = store.read(cx).busy_chat_count();
    let theme = cx.theme();

    let version = state
        .release
        .as_ref()
        .map(|release| release.version.as_str())
        .unwrap_or("");

    let (title, body_text, icon_element, dismissible) = match state.status {
        AppUpdateStatus::Available => (
            tr!(cx, "updates.available_title", version = version),
            Some(tr!(cx, "updates.available_desc", version = version)),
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
        AppUpdateStatus::Downloaded if waiting_for_idle => (
            tr!(cx, "updates.waiting_idle_title", version = version),
            Some(tr!(cx, "updates.waiting_idle_desc", count = busy_count)),
            Icon::new(IconName::Clock)
                .size(px(15.0))
                .color(theme.warn)
                .into_any_element(),
            true,
        ),
        AppUpdateStatus::Downloaded => {
            let desc = if busy_count > 0 {
                tr!(cx, "updates.downloaded_busy_desc", count = busy_count)
            } else {
                tr!(cx, "updates.downloaded_desc")
            };

            (
                tr!(cx, "updates.downloaded_title", version = version),
                Some(desc),
                Icon::new(IconName::CircleCheck)
                    .size(px(15.0))
                    .color(theme.ok)
                    .into_any_element(),
                true,
            )
        }
        AppUpdateStatus::Installing => (
            tr!(cx, "updates.installing_title", version = version),
            Some(tr!(cx, "updates.installing_desc")),
            Spinner::new().size(px(14.0)).into_any_element(),
            false,
        ),
        AppUpdateStatus::Error if is_not_writable => (
            tr!(cx, "updates.not_writable_title"),
            Some(tr!(cx, "updates.not_writable_desc")),
            Icon::new(IconName::TriangleAlert)
                .size(px(15.0))
                .color(theme.warn)
                .into_any_element(),
            true,
        ),
        AppUpdateStatus::Error => (
            tr!(cx, "updates.error_title"),
            state.error_message.clone().map(SharedString::from),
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
            div()
                .id("update-card-dismiss-btn")
                .debug_selector(|| "update-card-dismiss".to_string())
                .flex()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded_full()
                .cursor_pointer()
                .hover(|style| style.bg(theme.bg_control_hover))
                .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
                    cx.stop_propagation();

                    updater_dismiss.update(cx, |controller, cx| {
                        controller.dismiss_floating_card(cx);
                    });
                })
                .child(Icon::new(IconName::X).size(px(12.0)).color(theme.fg_muted)),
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

    if state.status == AppUpdateStatus::Downloading
        && let Some(progress) = state.progress
    {
        card = card.child(
            div()
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(ProgressBar::new((progress.percent / 100.0) as f32).height(5.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(format_progress_bytes(progress))
                        .child(format!("{:.0}%", progress.percent.clamp(0.0, 100.0))),
                ),
        );
    }

    if let Some(actions) = render_card_actions(
        updater,
        state.status,
        waiting_for_idle,
        is_not_writable,
        busy_count,
        release_page_url,
        cx,
    ) {
        card = card.child(actions);
    }

    let bottom_offset = if has_visible_toasts { 96.0 } else { 20.0 };

    let positioned = div()
        .absolute()
        .right(px(20.0))
        .bottom(px(bottom_offset))
        .child(card);

    Some(
        deferred(positioned)
            .with_priority(OVERLAY_PRIORITY_TOAST.saturating_sub(1))
            .into_any_element(),
    )
}

fn render_card_actions(
    updater: Entity<UpdaterController>,
    status: AppUpdateStatus,
    waiting_for_idle: bool,
    is_not_writable: bool,
    busy_count: usize,
    release_page_url: String,
    cx: &App,
) -> Option<AnyElement> {
    let row = match status {
        AppUpdateStatus::Available => {
            let page_url = release_page_url;

            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(
                    Button::new(
                        "update-card-notes-btn",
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
                        .debug_selector(|| "update-card-download".to_string())
                        .child(
                            Button::new(
                                "update-card-download-btn",
                                tr!(cx, "updates.download_short"),
                            )
                            .size(UiSize::Xs)
                            .primary()
                            .on_click(move |_event, _window, cx| {
                                updater.update(cx, |controller, cx| {
                                    controller.download_update(cx);
                                });
                            }),
                        ),
                )
        }
        AppUpdateStatus::Downloading => div()
            .flex()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .child(
                div()
                    .debug_selector(|| "update-card-cancel".to_string())
                    .child(
                        Button::new("update-card-cancel-btn", tr!(cx, "updates.cancel"))
                            .size(UiSize::Xs)
                            .secondary()
                            .on_click(move |_event, _window, cx| {
                                updater.update(cx, |controller, cx| {
                                    controller.cancel_download(cx);
                                });
                            }),
                    ),
            ),
        AppUpdateStatus::Downloaded if waiting_for_idle => {
            let updater_now = updater.clone();

            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(
                    div()
                        .debug_selector(|| "update-card-cancel-wait".to_string())
                        .child(
                            Button::new("update-card-cancel-wait-btn", tr!(cx, "updates.cancel"))
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(move |_event, _window, cx| {
                                    updater.update(cx, |controller, cx| {
                                        controller.cancel_waiting_for_idle(cx);
                                    });
                                }),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "update-card-restart-now".to_string())
                        .child(
                            Button::new(
                                "update-card-restart-now-btn",
                                tr!(cx, "updates.restart_now"),
                            )
                            .size(UiSize::Xs)
                            .secondary()
                            .on_click(move |_event, _window, cx| {
                                updater_now.update(cx, |controller, cx| {
                                    controller.install_and_restart(cx);
                                });
                            }),
                        ),
                )
        }
        AppUpdateStatus::Downloaded if busy_count > 0 => {
            let updater_now = updater.clone();

            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(
                    div()
                        .debug_selector(|| "update-card-restart-now".to_string())
                        .child(
                            Button::new(
                                "update-card-restart-now-btn",
                                tr!(cx, "updates.restart_now"),
                            )
                            .size(UiSize::Xs)
                            .secondary()
                            .on_click(move |_event, _window, cx| {
                                updater_now.update(cx, |controller, cx| {
                                    controller.install_and_restart(cx);
                                });
                            }),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "update-card-restart-after-turn".to_string())
                        .child(
                            Button::new(
                                "update-card-restart-after-turn-btn",
                                tr!(cx, "updates.restart_after_turn"),
                            )
                            .size(UiSize::Xs)
                            .primary()
                            .on_click(move |_event, _window, cx| {
                                updater.update(cx, |controller, cx| {
                                    controller.schedule_install_when_idle(cx);
                                });
                            }),
                        ),
                )
        }
        AppUpdateStatus::Downloaded => {
            let updater_later = updater.clone();

            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(
                    Button::new("update-card-later-btn", tr!(cx, "updates.later"))
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(move |_event, _window, cx| {
                            updater_later.update(cx, |controller, cx| {
                                controller.dismiss_floating_card(cx);
                            });
                        }),
                )
                .child(
                    div()
                        .debug_selector(|| "update-card-restart".to_string())
                        .child(
                            Button::new(
                                "update-card-restart-btn",
                                tr!(cx, "updates.restart_to_update"),
                            )
                            .size(UiSize::Xs)
                            .primary()
                            .on_click(move |_event, _window, cx| {
                                updater.update(cx, |controller, cx| {
                                    controller.install_and_restart(cx);
                                });
                            }),
                        ),
                )
        }
        AppUpdateStatus::Error if is_not_writable => {
            let updater_dismiss = updater;
            let manual_url = release_page_url;

            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(
                    Button::new(
                        "update-card-not-writable-later-btn",
                        tr!(cx, "updates.later"),
                    )
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(move |_event, _window, cx| {
                        updater_dismiss.update(cx, |controller, cx| {
                            controller.dismiss_floating_card(cx);
                        });
                    }),
                )
                .child(
                    div()
                        .debug_selector(|| "update-card-download-manually".to_string())
                        .child(
                            Button::new(
                                "update-card-download-manually-btn",
                                tr!(cx, "updates.download_manually"),
                            )
                            .size(UiSize::Xs)
                            .primary()
                            .icon(IconName::ExternalLink)
                            .on_click(move |_event, _window, cx| {
                                cx.open_url(&manual_url);
                            }),
                        ),
                )
        }
        AppUpdateStatus::Error => {
            let manual_url = release_page_url;

            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(
                    div()
                        .debug_selector(|| "update-card-download-manually".to_string())
                        .child(
                            Button::new(
                                "update-card-error-manual-btn",
                                tr!(cx, "updates.download_manually"),
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .icon(IconName::ExternalLink)
                            .on_click(move |_event, _window, cx| {
                                cx.open_url(&manual_url);
                            }),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "update-card-retry".to_string())
                        .child(
                            Button::new("update-card-retry-btn", tr!(cx, "updates.retry"))
                                .size(UiSize::Xs)
                                .primary()
                                .on_click(move |_event, _window, cx| {
                                    updater.update(cx, |controller, cx| {
                                        controller.check_for_updates(true, cx);
                                    });
                                }),
                        ),
                )
        }
        _ => return None,
    };

    Some(row.into_any_element())
}
