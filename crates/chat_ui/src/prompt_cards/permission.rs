//! Interactive `PermissionPrompt` approval card renderer.

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{
    MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID, PermissionDecision,
    PermissionOptionType, PermissionPrompt,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconButton, IconName, ScrollArea, UiSize,
    UiTone, blend_hsla,
};

use super::{
    MAX_PREVIEW_CHARS, PermissionRespondFn, PromptSubagentContext, prompt_card_shell,
    render_subagent_pill, truncate_preview,
};

/// Renders an individual permission approval card (supports stacking multiple pending requests).
pub fn render_permission_card(
    prompt: &PermissionPrompt,
    submitting: bool,
    on_respond: PermissionRespondFn,
    subagent_ctx: &PromptSubagentContext,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = theme.elevated_surface();
    let req_id_key = &prompt.permission_request_id;

    let (header_icon, icon_color, title_text, border_color) = if prompt.is_question {
        (
            IconName::Info,
            theme.accent,
            tr!(cx, "prompt.question_title"),
            blend_hsla(theme.border_strong, theme.accent, 0.4),
        )
    } else {
        (
            IconName::Shield,
            theme.warn,
            tr!(cx, "prompt.permission_title"),
            blend_hsla(theme.border_strong, theme.warn, 0.45),
        )
    };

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
                .child(title_text),
        );

    if let Some(mcp_target) = &prompt.mcp_target {
        title_row = title_row.child(
            div()
                .debug_selector(|| "permission-mcp-badge".to_string())
                .child(
                    Badge::new(tr!(
                        cx,
                        "prompt.mcp_badge",
                        server = mcp_target.server_name.as_str()
                    ))
                    .tone(UiTone::Accent),
                ),
        );
    }

    if let Some(subagent_label) = &prompt.subagent_label
        && let Some(pill) = render_subagent_pill(
            &format!("perm-{req_id_key}"),
            subagent_label,
            prompt.subagent_id.as_ref(),
            subagent_ctx,
            theme,
        )
    {
        title_row = title_row.child(pill);
    }

    let cancel_req_id = prompt.permission_request_id.clone();
    let cancel_respond = Rc::clone(&on_respond);

    let cancel_dbg_id = prompt.permission_request_id.clone();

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
                    div()
                        .pt(px(2.0))
                        .flex_shrink_0()
                        .child(Icon::new(header_icon).size(px(14.0)).color(icon_color)),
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
                                .child(prompt.title.clone()),
                        ),
                ),
        )
        .child(
            div()
                .debug_selector(move || format!("permission-cancel:{cancel_dbg_id}"))
                .flex_shrink_0()
                .child(
                    IconButton::new(
                        SharedString::from(format!("permission-cancel-{req_id_key}")),
                        IconName::X,
                    )
                    .size(UiSize::Xs)
                    .ghost()
                    .disabled(submitting)
                    .on_click(move |_event, window, cx| {
                        cancel_respond(
                            cancel_req_id.clone(),
                            PermissionDecision::Cancelled,
                            window,
                            cx,
                        );
                    }),
                ),
        );

    let card_dbg_id = prompt.permission_request_id.clone();

    let mut card = prompt_card_shell(border_color, surface, theme)
        .debug_selector(|| "permission-prompt-card".to_string())
        .gap(px(8.0))
        .p(px(12.0))
        .child(
            div()
                .debug_selector(move || format!("permission-card:{card_dbg_id}"))
                .child(header),
        );

    if let Some(preview) = prompt
        .raw_input_preview
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let display = truncate_preview(preview, MAX_PREVIEW_CHARS);

        card = card.child(
            div()
                .w_full()
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_code)
                .overflow_hidden()
                .child(
                    ScrollArea::keyed(SharedString::from(format!(
                        "permission-preview-scroll-{req_id_key}"
                    )))
                    .max_h(px(96.0))
                    .px(px(10.0))
                    .py(px(7.0))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.5))
                            .line_height(px(16.0))
                            .text_color(theme.fg_secondary)
                            .child(display),
                    ),
                ),
        );
    }

    let warnings: Vec<(&str, &str)> = prompt
        .options
        .iter()
        .filter_map(|opt| opt.warning.as_deref().map(|warn| (opt.name.as_str(), warn)))
        .collect();

    if !warnings.is_empty() {
        let mut warn_box = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.warn.opacity(0.3))
            .bg(theme.warn.opacity(0.1));

        for (opt_name, warning) in warnings {
            warn_box = warn_box.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(6.0))
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .text_color(theme.warn)
                    .child(
                        div().pt(px(2.0)).flex_shrink_0().child(
                            Icon::new(IconName::TriangleAlert)
                                .size(px(12.0))
                                .color(theme.warn),
                        ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(format!("{opt_name}: {warning}")),
                    ),
            );
        }

        card = card.child(warn_box);
    }

    let mut actions = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(6.0))
        .pt(px(2.0));

    if prompt.options.is_empty() {
        let req_id = prompt.permission_request_id.clone();
        let respond = Rc::clone(&on_respond);

        actions = actions.child(
            Button::new(
                SharedString::from(format!("permission-deny-fallback-{req_id_key}")),
                tr!(cx, "prompt.deny"),
            )
            .size(UiSize::Sm)
            .ghost()
            .disabled(submitting)
            .on_click(move |_event, window, cx| {
                respond(req_id.clone(), PermissionDecision::Cancelled, window, cx);
            }),
        );
    }

    for (idx, option) in prompt.options.iter().enumerate() {
        let req_id = prompt.permission_request_id.clone();
        let option_id = option.option_id.clone();
        let respond = Rc::clone(&on_respond);

        let option_label: SharedString = match option.option_id.as_str() {
            MCP_ALLOW_SESSION_OPTION_ID => tr!(cx, "prompt.mcp_allow_session"),
            MCP_ALLOW_ALWAYS_OPTION_ID => tr!(cx, "prompt.mcp_allow_always"),
            _ => SharedString::from(option.name.clone()),
        };

        let mut btn = Button::new(
            SharedString::from(format!(
                "permission-opt-{req_id_key}-{idx}-{}",
                option.option_id
            )),
            option_label,
        )
        .size(UiSize::Sm)
        .disabled(submitting);

        btn = match option.option_type {
            PermissionOptionType::AllowOnce => btn.primary(),
            PermissionOptionType::AllowAlways | PermissionOptionType::Other => btn.secondary(),
            PermissionOptionType::RejectOnce | PermissionOptionType::RejectAlways => btn.danger(),
        };

        let selector_id = option.option_id.clone();

        actions = actions.child(
            div()
                .debug_selector(move || format!("permission-opt:{selector_id}"))
                .child(btn.on_click(move |_event, window, cx| {
                    respond(
                        req_id.clone(),
                        PermissionDecision::Selected {
                            option_id: option_id.clone(),
                        },
                        window,
                        cx,
                    );
                })),
        );
    }

    card.child(actions).into_any_element()
}
