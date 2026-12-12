//! Banner prompting the user to reload or dismiss external session file modifications.

use std::rc::Rc;

use gpui::{
    App, FontWeight, InteractiveElement, IntoElement, ParentElement, Styled, Window, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::id::ChatId;
use nmd_protocol::workspace::{ExternalChatSource, ExternalChatSyncStatus};
use nmd_ui::{ActiveTheme, Button, Disableable, Icon, IconName, UiSize};

/// Callback invoked when the user clicks Dismiss or Reload on the external sync banner.
pub type ExternalSyncActionFn = Rc<dyn Fn(ChatId, &mut Window, &mut App)>;

/// Handlers wired into [`render_external_sync_banner`].
#[derive(Clone)]
pub struct ExternalSyncBannerHandlers {
    pub on_dismiss: ExternalSyncActionFn,
    pub on_reload: ExternalSyncActionFn,
}

/// Renders the external session modification banner with Dismiss and Reload actions.
pub fn render_external_sync_banner(
    sync: &ExternalChatSyncStatus,
    reloading: bool,
    handlers: ExternalSyncBannerHandlers,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();

    let source_name = match sync.source {
        Some(ExternalChatSource::Antigravity) => "Antigravity",
        Some(ExternalChatSource::Claude) => "Claude Code",
        Some(ExternalChatSource::Codex) => "Codex",
        Some(ExternalChatSource::Acp) | None => "External CLI",
    };

    let detail = if let Some(delta) = sync.size_delta_bytes.filter(|&d| d != 0) {
        let formatted = format_byte_delta(delta);

        tr!(
            cx,
            "external_sessions.banner_detail_delta",
            delta = formatted
        )
    } else {
        tr!(cx, "external_sessions.banner_detail_generic")
    };

    let chat_id_dismiss = sync.chat_id.clone();
    let chat_id_reload = sync.chat_id.clone();
    let on_dismiss = handlers.on_dismiss;
    let on_reload = handlers.on_reload;

    div()
        .debug_selector(|| "external-sync-banner".to_string())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .w_full()
        .px(px(16.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .flex_1()
                .min_w_0()
                .child(
                    Icon::new(IconName::RefreshCw)
                        .size(px(14.0))
                        .color(theme.warn),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(
                                    cx,
                                    "external_sessions.banner_title",
                                    source = source_name
                                )),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.fg_secondary)
                                .child(detail),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .child(
                    div()
                        .debug_selector(|| "external-sync-dismiss-btn".to_string())
                        .child(
                            Button::new(
                                "external-sync-dismiss",
                                tr!(cx, "external_sessions.banner_dismiss"),
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .disabled(reloading)
                            .on_click(move |_ev, window, cx| {
                                on_dismiss(chat_id_dismiss.clone(), window, cx);
                            }),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "external-sync-reload-btn".to_string())
                        .child(
                            Button::new(
                                "external-sync-reload",
                                if reloading {
                                    tr!(cx, "external_sessions.banner_reloading")
                                } else {
                                    tr!(cx, "external_sessions.banner_reload")
                                },
                            )
                            .size(UiSize::Xs)
                            .primary()
                            .icon(IconName::RefreshCw)
                            .disabled(reloading)
                            .on_click(move |_ev, window, cx| {
                                on_reload(chat_id_reload.clone(), window, cx);
                            }),
                        ),
                ),
        )
}

pub fn format_byte_delta(delta: i64) -> String {
    let sign = if delta >= 0 { "+" } else { "-" };

    let abs = delta.unsigned_abs();

    if abs >= 1024 * 1024 {
        format!("{sign}{:.1} MB", abs as f64 / (1024.0 * 1024.0))
    } else if abs >= 1024 {
        format!("{sign}{:.1} KB", abs as f64 / 1024.0)
    } else {
        format!("{sign}{abs} B")
    }
}
