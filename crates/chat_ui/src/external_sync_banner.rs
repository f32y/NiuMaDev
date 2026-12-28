//! Banner prompting the user to reload or dismiss external session file modifications.

pub use nmd_base::format::format_byte_delta;

use std::rc::Rc;

use gpui::{App, IntoElement, Window};
use nmd_base::id::ChatId;
use nmd_i18n::tr;
use nmd_protocol::workspace::ExternalChatSyncStatus;
use nmd_ui::{ActiveTheme, Banner, Button, Disableable, IconName, UiSize, UiTone};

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
    source_display_name: &str,
    reloading: bool,
    handlers: ExternalSyncBannerHandlers,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();

    let source_name = if source_display_name.trim().is_empty() {
        "External CLI"
    } else {
        source_display_name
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

    Banner::new(UiTone::Neutral, detail)
        .flat()
        .compact()
        .surface_bg(theme.bg_control)
        .border_color(theme.border_subtle)
        .padding(16.0, 8.0)
        .gap(10.0)
        .icon(IconName::RefreshCw)
        .icon_color(theme.warn)
        .icon_size(gpui::px(14.0))
        .title(tr!(
            cx,
            "external_sessions.banner_title",
            source = source_name
        ))
        .debug_selector(|| "external-sync-banner".to_string())
        .action(
            Button::new(
                "external-sync-dismiss",
                tr!(cx, "external_sessions.banner_dismiss"),
            )
            .debug_selector(|| "external-sync-dismiss-btn".to_string())
            .size(UiSize::Xs)
            .ghost()
            .disabled(reloading)
            .on_click(move |_ev, window, cx| {
                on_dismiss(chat_id_dismiss.clone(), window, cx);
            }),
        )
        .action(
            Button::new(
                "external-sync-reload",
                if reloading {
                    tr!(cx, "external_sessions.banner_reloading")
                } else {
                    tr!(cx, "external_sessions.banner_reload")
                },
            )
            .debug_selector(|| "external-sync-reload-btn".to_string())
            .size(UiSize::Xs)
            .primary()
            .icon(IconName::RefreshCw)
            .disabled(reloading)
            .on_click(move |_ev, window, cx| {
                on_reload(chat_id_reload.clone(), window, cx);
            }),
        )
}
