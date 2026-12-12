//! Interactive `UrlPrompt` elicitation approval card renderer.

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{UrlDecision, UrlPrompt};
use nmd_ui::{ActiveTheme, Button, Disableable, Icon, IconButton, IconName, UiSize, blend_hsla};

use super::{PromptSubagentContext, UrlRespondFn, prompt_card_shell, render_subagent_pill};

/// Renders an external URL elicitation approval card (supports stacking multiple pending requests).
pub fn render_url_card(
    prompt: &UrlPrompt,
    submitting: bool,
    on_respond: UrlRespondFn,
    subagent_ctx: &PromptSubagentContext,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = theme.elevated_surface();
    let border_color = blend_hsla(theme.border_strong, theme.accent, 0.4);
    let req_id_key = &prompt.elicitation_request_id;

    let mut title_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(tr!(cx, "prompt.url_title")),
        );

    if let Some(subagent_label) = &prompt.subagent_label
        && let Some(pill) = render_subagent_pill(
            &format!("url-{req_id_key}"),
            subagent_label,
            prompt.subagent_id.as_ref(),
            subagent_ctx,
            theme,
        )
    {
        title_row = title_row.child(pill);
    }

    let req_cancel = prompt.elicitation_request_id.clone();
    let respond_cancel = Rc::clone(&on_respond);

    let url_cancel_dbg = prompt.elicitation_request_id.clone();

    let header = div()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(8.0))
                .min_w_0()
                .flex_1()
                .child(
                    div().pt(px(2.0)).flex_shrink_0().child(
                        Icon::new(IconName::Globe)
                            .size(px(14.0))
                            .color(theme.accent),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .min_w_0()
                        .flex_1()
                        .child(title_row)
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme.fg_secondary)
                                .child(prompt.message.clone()),
                        ),
                ),
        )
        .child(
            div()
                .debug_selector(move || format!("url-cancel:{url_cancel_dbg}"))
                .child(
                    IconButton::new(
                        SharedString::from(format!("url-cancel-{req_id_key}")),
                        IconName::X,
                    )
                    .size(UiSize::Xs)
                    .ghost()
                    .disabled(submitting)
                    .on_click(move |_event, window, cx| {
                        respond_cancel(req_cancel.clone(), UrlDecision::Cancelled, window, cx);
                    }),
                ),
        );

    let req_decline = prompt.elicitation_request_id.clone();
    let respond_decline = Rc::clone(&on_respond);
    let req_accept = prompt.elicitation_request_id.clone();
    let respond_accept = Rc::clone(&on_respond);
    let url_decline_dbg = prompt.elicitation_request_id.clone();

    let footer = div()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(6.0))
        .pt(px(2.0))
        .child(
            div()
                .debug_selector(|| "url-decline-btn".to_string())
                .child(
                    div()
                        .debug_selector(move || format!("url-decline:{url_decline_dbg}"))
                        .child(
                            Button::new(
                                SharedString::from(format!("url-decline-{req_id_key}")),
                                tr!(cx, "prompt.decline"),
                            )
                            .size(UiSize::Sm)
                            .ghost()
                            .disabled(submitting)
                            .on_click(move |_event, window, cx| {
                                respond_decline(
                                    req_decline.clone(),
                                    UrlDecision::Declined,
                                    window,
                                    cx,
                                );
                            }),
                        ),
                ),
        )
        .child(
            Button::new(
                SharedString::from(format!("url-accept-{req_id_key}")),
                tr!(cx, "prompt.open_and_allow"),
            )
            .debug_selector(|| "url-accept-btn".to_string())
            .trailing_icon(IconName::ExternalLink)
            .size(UiSize::Sm)
            .primary()
            .loading(submitting)
            .disabled(submitting)
            .on_click(move |_event, window, cx| {
                respond_accept(req_accept.clone(), UrlDecision::Accepted, window, cx);
            }),
        );

    prompt_card_shell(border_color, surface, theme)
        .debug_selector(|| "url-prompt-card".to_string())
        .gap(px(8.0))
        .p(px(12.0))
        .child(header)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_code)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.5))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(prompt.display_host.clone()),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(theme.fg_muted)
                        .child(prompt.url.clone()),
                ),
        )
        .child(footer)
        .into_any_element()
}

pub fn is_safe_http_url(url: &str) -> bool {
    let trimmed = url.trim();

    trimmed.starts_with("https://") || trimmed.starts_with("http://")
}
