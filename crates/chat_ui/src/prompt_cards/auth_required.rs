//! Pure view-model interactive card renderer for `AuthRequired` recovery prompts.

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, div, px,
};
use nmd_i18n::tr;
use nmd_ui::{
    ActiveTheme, Badge, Button, Icon, IconName, StyledExt, UiSize, UiTone, blend_hsla, h_between,
    h_stack,
};

use super::{
    CopyCommandFn, WindowActionFn, debug_wrap, prompt_card_box, prompt_code_box, prompt_footer_row,
    render_callout_line, truncate_preview,
};

/// Pure presentation model for the `AuthRequired` recovery card (decoupled from provider configs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthRequiredCardModel {
    pub provider_name: SharedString,
    pub hint_text: SharedString,
    pub login_command: Option<String>,
    pub error_detail: Option<String>,
    pub reconnecting: bool,
    pub has_retry_prompt: bool,
}

pub struct AuthRequiredCardHandlers {
    pub on_reconnect: WindowActionFn,
    pub on_open_settings: Option<WindowActionFn>,
    pub on_copy_command: CopyCommandFn,
}

/// Renders an inline authentication recovery card above the composer when a provider requires login.
pub fn render_auth_required_card(
    model: &AuthRequiredCardModel,
    handlers: AuthRequiredCardHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let border_color = blend_hsla(theme.border_strong, theme.warn, 0.5);

    let header = h_between().gap(px(8.0)).child(
        h_stack(6.0)
            .min_w_0()
            .child(
                Icon::new(IconName::KeyRound)
                    .size(px(14.0))
                    .color(theme.warn),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(tr!(cx, "auth_required.title")),
            )
            .child(Badge::new(model.provider_name.clone()).tone(UiTone::Warn)),
    );

    let mut card = prompt_card_box(border_color, theme)
        .debug_selector(|| "auth-required-card".to_string())
        .mb(px(8.0))
        .child(header)
        .child(
            div()
                .text_size(px(12.5))
                .line_height(px(18.0))
                .text_color(theme.fg_secondary)
                .child(model.hint_text.clone()),
        );

    if let Some(command) = &model.login_command {
        let command_to_copy = command.clone();
        let on_copy = Rc::clone(&handlers.on_copy_command);

        card = card.child(
            prompt_code_box(theme)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(5.0))
                .child(
                    h_stack(6.0)
                        .min_w_0()
                        .flex_1()
                        .child(
                            Icon::new(IconName::Terminal)
                                .size(px(12.0))
                                .color(theme.fg_muted),
                        )
                        .child(
                            div()
                                .ellipsis()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(11.5))
                                .text_color(theme.fg_primary)
                                .child(command.clone()),
                        ),
                )
                .child(
                    debug_wrap(
                        || "auth-copy-command-btn".to_string(),
                        Button::new("auth-copy-command", tr!(cx, "auth_required.copy_command"))
                            .icon(IconName::Copy)
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(move |_, window, cx| {
                                on_copy(command_to_copy.clone(), window, cx);
                            }),
                    )
                    .flex_shrink_0(),
                ),
        );
    }

    if let Some(detail) = model
        .error_detail
        .as_deref()
        .map(str::trim)
        .filter(|msg| !msg.is_empty())
    {
        card = card.child(
            render_callout_line(
                IconName::CircleAlert,
                theme.danger,
                truncate_preview(detail, 280),
            )
            .debug_selector(|| "auth-required-error-detail".to_string())
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(theme.danger_soft),
        );
    }

    let mut footer = prompt_footer_row(true);

    if let Some(on_open_settings) = handlers.on_open_settings {
        footer = footer.child(debug_wrap(
            || "auth-open-settings-btn".to_string(),
            Button::new("auth-open-settings", tr!(cx, "auth_required.open_settings"))
                .icon(IconName::Settings)
                .size(UiSize::Sm)
                .secondary()
                .on_click(move |_, window, cx| on_open_settings(window, cx)),
        ));
    }

    let reconnect_label = if model.reconnecting {
        tr!(cx, "auth_required.reconnecting")
    } else if model.has_retry_prompt {
        tr!(cx, "auth_required.reconnect_and_retry")
    } else {
        tr!(cx, "auth_required.reconnect")
    };

    let on_reconnect = Rc::clone(&handlers.on_reconnect);

    footer = footer.child(debug_wrap(
        || "auth-reconnect-btn".to_string(),
        Button::new("auth-reconnect", reconnect_label)
            .icon(IconName::RefreshCw)
            .size(UiSize::Sm)
            .primary()
            .loading(model.reconnecting)
            .on_click(move |_, window, cx| on_reconnect(window, cx)),
    ));

    card.child(footer).into_any_element()
}

/// Estimates additional height needed above the composer for the `AuthRequired` recovery card.
pub fn estimate_auth_required_card_height(has_login_command: bool, has_error_detail: bool) -> f32 {
    122.0 + if has_login_command { 38.0 } else { 0.0 } + if has_error_detail { 38.0 } else { 0.0 }
}
