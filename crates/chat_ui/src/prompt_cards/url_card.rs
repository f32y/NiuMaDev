//! Interactive `UrlPrompt` elicitation approval card renderer.

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{UrlDecision, UrlPrompt};
use nmd_ui::{ActiveTheme, Button, Disableable, IconName, StyledExt, UiSize, blend_hsla};

use super::{
    PromptSubagentContext, UrlRespondFn, debug_wrap, prompt_card_box, prompt_code_box,
    prompt_footer_row, render_dismissible_prompt_header, render_subagent_pill,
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

    let respond_with = |decision: UrlDecision| {
        let req_id = prompt.elicitation_request_id.clone();
        let respond = Rc::clone(&on_respond);
        move |window: &mut _, cx: &mut _| respond(req_id.clone(), decision, window, cx)
    };

    let cancel_dbg = prompt.elicitation_request_id.clone();

    let header = render_dismissible_prompt_header(
        IconName::Globe,
        theme.accent,
        tr!(cx, "prompt.url_title"),
        prompt.message.clone(),
        badges,
        SharedString::from(format!("url-cancel-{req_id_key}")),
        move || format!("url-cancel:{cancel_dbg}"),
        submitting,
        respond_with(UrlDecision::Cancelled),
        theme,
    );

    let decline_dbg = prompt.elicitation_request_id.clone();
    let on_decline = respond_with(UrlDecision::Declined);
    let on_accept = respond_with(UrlDecision::Accepted);

    let footer = prompt_footer_row(false)
        .child(debug_wrap(
            || "url-decline-btn".to_string(),
            debug_wrap(
                move || format!("url-decline:{decline_dbg}"),
                Button::new(
                    SharedString::from(format!("url-decline-{req_id_key}")),
                    tr!(cx, "prompt.decline"),
                )
                .size(UiSize::Sm)
                .ghost()
                .disabled(submitting)
                .on_click(move |_, window, cx| on_decline(window, cx)),
            ),
        ))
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
            .on_click(move |_, window, cx| on_accept(window, cx)),
        );

    prompt_card_box(border_color, theme)
        .debug_selector(|| "url-prompt-card".to_string())
        .child(header)
        .child(
            prompt_code_box(theme)
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(6.0))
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
                        .ellipsis()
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
