//! Interactive `UrlPrompt` elicitation approval card renderer.

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{UrlDecision, UrlPrompt};
use nmd_ui::{ActiveTheme, Button, Disableable, IconName, UiSize, blend_hsla};

use super::{
    PromptSubagentContext, UrlRespondFn, prompt_card_shell, render_dismissible_prompt_header,
    render_subagent_pill,
};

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

    let badges: Vec<AnyElement> = prompt
        .subagent_label
        .as_ref()
        .and_then(|label| {
            render_subagent_pill(
                &format!("url-{req_id_key}"),
                label,
                prompt.subagent_id.as_ref(),
                subagent_ctx,
                theme,
            )
        })
        .into_iter()
        .collect();

    let req_cancel = prompt.elicitation_request_id.clone();
    let respond_cancel = Rc::clone(&on_respond);
    let url_cancel_dbg = prompt.elicitation_request_id.clone();

    let header = render_dismissible_prompt_header(
        IconName::Globe,
        theme.accent,
        tr!(cx, "prompt.url_title"),
        prompt.message.clone(),
        badges,
        SharedString::from(format!("url-cancel-{req_id_key}")),
        move || format!("url-cancel:{url_cancel_dbg}"),
        submitting,
        move |window, cx| {
            respond_cancel(req_cancel.clone(), UrlDecision::Cancelled, window, cx);
        },
        theme,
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
