//! Interactive `QuestionPrompt` single-step wizard card renderer.

use std::f32::consts::PI;
use std::rc::Rc;

use gpui::{
    AnimationExt, AnimationPhase, AnyElement, App, ClickEvent, Context, Entity, FontWeight, Hsla,
    InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString, SpringAnimation,
    StatefulInteractiveElement, Styled, Transformation, Window, div, px, radians, svg,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{QuestionField, QuestionFieldType, QuestionOption, QuestionPrompt};
use nmd_ui::{
    ActiveTheme, Badge, Button, CollapsibleMotion, CollapsibleReveal, Disableable, Icon,
    IconButton, IconName, ScrollArea, TextInputView, Theme, UiSize, UiTone, blend_hsla,
};

use super::question_state::{
    QuestionDraftState, QuestionFieldDraft, QuestionFieldValidation, effective_choice_options,
    parse_boolean_option_id,
};
use super::url_card::is_safe_http_url;
use super::{
    ChoicePickFn, CollapsedToggleFn, CopyCodeFn, OTHER_OPTION_SENTINEL, PlanHeightChangeFn,
    PromptCardsPanel, PromptSubagentContext, StepSelectFn, WindowActionFn, prompt_card_shell,
    render_subagent_pill,
};
use crate::highlight::dispatch_highlight_requests;
use crate::image_cache::dispatch_image_requests;
use crate::math::dispatch_math_requests;
use crate::mermaid::dispatch_mermaid_requests;
use crate::{MarkdownPendingRequests, MarkdownRenderContext, render_markdown_blocks};

/// Animated disclosure visibility state for `QuestionPromptCard`'s collapsible body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuestionDisclosureState {
    pub open: bool,
    pub mounted: bool,
    pub initial_open: bool,
}

pub type BatchSwitchFn = Rc<dyn Fn(isize, &mut Window, &mut App)>;

/// Interactive callbacks exposed by `QuestionPromptCard` back to `ComposerView`.
pub struct QuestionCardHandlers {
    pub on_pick_choice: ChoicePickFn,
    pub on_set_step: StepSelectFn,
    pub on_set_collapsed: CollapsedToggleFn,
    pub on_height_change: PlanHeightChangeFn,
    pub on_confirm_step: WindowActionFn,
    pub on_cancel: WindowActionFn,
    pub on_skip_optional: Option<WindowActionFn>,
    pub on_switch_batch: Option<BatchSwitchFn>,
    pub on_interact: Option<WindowActionFn>,
    pub on_copy_code: CopyCodeFn,
}

fn render_question_chevron(id: SharedString, open: bool, color: Hsla) -> AnyElement {
    let target = if open { 0.0 } else { 1.0 };

    svg()
        .path(IconName::ChevronDown.path())
        .size(px(14.0))
        .flex_shrink_0()
        .text_color(color)
        .with_spring(
            id,
            SpringAnimation::new(CollapsibleMotion::CHEVRON_SPRING)
                .to(AnimationPhase(target))
                .with_epsilon(CollapsibleMotion::EPSILON),
            |icon, anim: AnimationPhase| {
                let angle = anim.0.clamp(0.0, 1.0) * PI;
                icon.with_transformation(Transformation::rotate(radians(angle)))
            },
        )
        .into_any_element()
}

/// Renders an interactive `QuestionPrompt` single-step wizard card with spring collapse,
/// 180-degree rotating chevron, shortcuts, Markdown prompt rendering, and inline validation.
#[allow(clippy::too_many_arguments)]
pub fn render_question_card(
    prompt: &QuestionPrompt,
    batch_index: usize,
    pending_count: usize,
    draft: &QuestionDraftState,
    disclosure: QuestionDisclosureState,
    handlers: QuestionCardHandlers,
    subagent_ctx: &PromptSubagentContext,
    cx: &mut Context<PromptCardsPanel>,
) -> AnyElement {
    let theme = cx.theme();
    let surface = theme.elevated_surface();
    let border_color = blend_hsla(theme.border_strong, theme.accent, 0.4);
    let total = prompt.questions.len();
    let safe_index = draft.safe_step_index(total);
    let submitting = draft.is_submitting();
    let open = disclosure.open;

    let Some(active_field) = prompt.questions.get(safe_index) else {
        return div().into_any_element();
    };

    let (active_validation, answered_count, all_valid) =
        draft.summarize_validation(prompt, safe_index, cx);
    let is_last = safe_index + 1 >= total;

    let header = render_question_header(
        prompt,
        active_field,
        safe_index,
        total,
        batch_index,
        pending_count,
        answered_count,
        submitting,
        draft,
        disclosure,
        &handlers,
        subagent_ctx,
        theme,
        cx,
    );

    let card_focus = draft.focus_handle().clone();
    let card_focus_click = card_focus.clone();
    let on_interact = handlers.on_interact.clone();

    let mut card = prompt_card_shell(border_color, surface, theme)
        .debug_selector(move || {
            if open {
                "question-prompt-card".to_string()
            } else {
                "question-card-collapsed".to_string()
            }
        })
        .track_focus(&card_focus)
        .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
            if let Some(on_interact) = on_interact.as_ref() {
                on_interact(window, cx);
            }
            if open && !card_focus_click.contains_focused(window, cx) {
                window.focus(&card_focus_click, cx);
            }
        })
        .child(header);

    if !disclosure.mounted {
        return card.into_any_element();
    }

    let body = render_question_body(
        prompt,
        active_field,
        safe_index,
        draft,
        &active_validation,
        &handlers,
        cx,
    );

    let footer = render_question_footer(
        prompt,
        active_field,
        safe_index,
        total,
        is_last,
        submitting,
        &active_validation,
        all_valid,
        &handlers,
        cx,
    );

    let reveal_content = div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .child(body)
        .child(footer);

    let height_cb = Rc::clone(&handlers.on_height_change);
    let reveal_id = SharedString::from(format!("question-reveal-{}", prompt.question_request_id));

    card = card.child(
        div()
            .w_full()
            .debug_selector(|| "question-body-reveal".to_string())
            .child(
                CollapsibleReveal::new(reveal_id, open, reveal_content)
                    .initial_open(disclosure.initial_open)
                    .on_height_change(move |height, window, cx| {
                        height_cb(height, window, cx);
                    }),
            ),
    );

    card.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_question_header(
    prompt: &QuestionPrompt,
    active_field: &QuestionField,
    safe_index: usize,
    total: usize,
    batch_index: usize,
    pending_count: usize,
    answered_count: usize,
    submitting: bool,
    draft: &QuestionDraftState,
    disclosure: QuestionDisclosureState,
    handlers: &QuestionCardHandlers,
    subagent_ctx: &PromptSubagentContext,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let open = disclosure.open;
    let header_hover = theme.bg_control_hover;

    let header_left = render_question_header_left(
        prompt,
        active_field,
        safe_index,
        total,
        pending_count,
        open,
        draft,
        handlers,
        subagent_ctx,
        theme,
        cx,
    );

    let header_right = render_question_header_right(
        prompt,
        total,
        batch_index,
        pending_count,
        answered_count,
        open,
        submitting,
        handlers,
        theme,
        cx,
    );

    let on_toggle = Rc::clone(&handlers.on_set_collapsed);

    let mut header = div()
        .id("question-header-toggle")
        .debug_selector(|| "question-header-toggle".to_string())
        .flex()
        .justify_between()
        .gap(px(8.0))
        .w_full()
        .min_w_0()
        .px(px(12.0))
        .py(px(8.0))
        .cursor_pointer()
        .hover(move |s| s.bg(header_hover))
        .on_click(move |_event, window, cx| {
            on_toggle(open, window, cx);
        })
        .child(header_left)
        .child(header_right);

    if open {
        header = header.items_start();
    } else {
        header = header.items_center();
    }

    if disclosure.mounted {
        header = header
            .rounded_t(px(13.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control.opacity(0.45));
    } else {
        header = header.rounded(px(13.0));
    }

    header.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_question_header_left(
    prompt: &QuestionPrompt,
    active_field: &QuestionField,
    safe_index: usize,
    total: usize,
    pending_count: usize,
    open: bool,
    draft: &QuestionDraftState,
    handlers: &QuestionCardHandlers,
    subagent_ctx: &PromptSubagentContext,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let preview_title = active_field
        .header
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(active_field.prompt.as_str());

    let header_title = if open {
        active_field
            .header
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(SharedString::from)
            .unwrap_or_else(|| tr!(cx, "prompt.question_title"))
    } else {
        tr!(cx, "prompt.question_title")
    };

    if open {
        let mut content = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .flex_1()
            .child(
                div()
                    .debug_selector(|| "question-header-title".to_string())
                    .min_w_0()
                    .max_w_full()
                    .text_size(px(12.5))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(header_title),
            );

        if let Some(subagent_label) = &prompt.subagent_label
            && let Some(pill) = render_subagent_pill(
                &format!("question-{}", prompt.question_request_id),
                subagent_label,
                prompt.subagent_id.as_ref(),
                subagent_ctx,
                theme,
            )
        {
            content = content.child(pill);
        }

        if prompt.is_async() {
            content = content.child(
                div()
                    .debug_selector(|| "question-async-badge".to_string())
                    .child(Badge::new(tr!(cx, "prompt.async_badge")).tone(UiTone::Neutral)),
            );
        } else if prompt.is_optional() {
            content = content.child(
                div()
                    .debug_selector(|| "question-optional-badge".to_string())
                    .child(Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral)),
            );

            if let Some(secs) = draft.optional_countdown_secs() {
                content = content.child(
                    div()
                        .debug_selector(|| "question-optional-countdown".to_string())
                        .child(
                            Badge::new(tr!(cx, "prompt.optional_countdown", seconds = secs))
                                .tone(UiTone::Warn),
                        ),
                );
            }
        }

        if total > 1 {
            content = content.child(
                div()
                    .debug_selector(|| "question-step-counter".to_string())
                    .child(
                        Badge::new(format!("{} / {total}", safe_index + 1)).tone(UiTone::Accent),
                    ),
            );
        }

        if !active_field.required && !prompt.is_optional() {
            content = content.child(Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral));
        }

        if pending_count > 1 && handlers.on_switch_batch.is_none() {
            content = content.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "prompt.more_pending", count = pending_count - 1)),
            );
        }

        div()
            .flex()
            .items_start()
            .gap(px(6.0))
            .min_w_0()
            .flex_1()
            .child(
                div()
                    .pt(px(2.0))
                    .flex_shrink_0()
                    .child(Icon::new(IconName::Info).size(px(14.0)).color(theme.accent)),
            )
            .child(content)
            .into_any_element()
    } else {
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .flex_1()
            .child(Icon::new(IconName::Info).size(px(14.0)).color(theme.accent))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(header_title),
            );

        if prompt.is_async() {
            row = row.child(Badge::new(tr!(cx, "prompt.async_badge")).tone(UiTone::Neutral));
        } else if prompt.is_optional() {
            if let Some(secs) = draft.optional_countdown_secs() {
                row = row.child(
                    Badge::new(tr!(cx, "prompt.optional_countdown", seconds = secs))
                        .tone(UiTone::Warn),
                );
            } else {
                row = row.child(Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral));
            }
        }

        if total > 1 {
            row =
                row.child(Badge::new(format!("{}/{}", safe_index + 1, total)).tone(UiTone::Accent));
        }

        row.child(
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(preview_title.to_string()),
        )
        .into_any_element()
    }
}

#[allow(clippy::too_many_arguments)]
fn render_question_header_right(
    prompt: &QuestionPrompt,
    total: usize,
    batch_index: usize,
    pending_count: usize,
    answered_count: usize,
    open: bool,
    submitting: bool,
    handlers: &QuestionCardHandlers,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let on_cancel = Rc::clone(&handlers.on_cancel);

    let mut header_right = div()
        .debug_selector(|| "question-header-right".to_string())
        .flex()
        .items_center()
        .gap(px(4.0))
        .flex_shrink_0();

    if pending_count > 1
        && let Some(on_switch_batch) = handlers.on_switch_batch.as_ref()
    {
        let on_prev = Rc::clone(on_switch_batch);
        let on_next = Rc::clone(on_switch_batch);

        header_right = header_right.child(
            div()
                .debug_selector(|| "question-batch-switcher".to_string())
                .flex()
                .items_center()
                .gap(px(2.0))
                .mr(px(4.0))
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .child(
                    IconButton::new("question-batch-prev", IconName::ChevronLeft)
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(move |_event, window, cx| {
                            cx.stop_propagation();
                            on_prev(-1, window, cx);
                        }),
                )
                .child(
                    div()
                        .px(px(2.0))
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(format!("{}/{pending_count}", batch_index + 1)),
                )
                .child(
                    IconButton::new("question-batch-next", IconName::ChevronRight)
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(move |_event, window, cx| {
                            cx.stop_propagation();
                            on_next(1, window, cx);
                        }),
                ),
        );
    }

    if open && total > 1 {
        header_right = header_right.child(
            div()
                .mr(px(4.0))
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(tr!(
                    cx,
                    "prompt.answered_progress",
                    answered = answered_count,
                    total = total
                )),
        );
    }

    let chevron_id = SharedString::from(format!("question-chevron-{}", prompt.question_request_id));

    header_right
        .child(
            div()
                .debug_selector(|| "question-collapse-btn".to_string())
                .flex()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded(px(6.0))
                .child(render_question_chevron(chevron_id, open, theme.fg_muted)),
        )
        .child(
            div()
                .debug_selector(|| "question-cancel-btn".to_string())
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .child(
                    IconButton::new("question-cancel", IconName::X)
                        .size(UiSize::Xs)
                        .ghost()
                        .disabled(submitting)
                        .on_click(move |_event, window, cx| {
                            cx.stop_propagation();
                            on_cancel(window, cx);
                        }),
                ),
        )
        .into_any_element()
}

fn render_question_body(
    prompt: &QuestionPrompt,
    active_field: &QuestionField,
    safe_index: usize,
    draft: &QuestionDraftState,
    active_validation: &QuestionFieldValidation,
    handlers: &QuestionCardHandlers,
    cx: &mut Context<PromptCardsPanel>,
) -> AnyElement {
    let mut body = ScrollArea::keyed(SharedString::from(format!(
        "question-form-scroll-{}",
        prompt.question_request_id
    )))
    .debug_selector(|| "question-form-body".to_string())
    .gap(px(8.0))
    .max_h(px(260.0))
    .px(px(14.0))
    .py(px(10.0));

    if safe_index == 0
        && let Some(message) = prompt
            .message
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    {
        let muted = cx.theme().fg_muted;

        body = body.child(
            div()
                .w_full()
                .min_w_0()
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(muted)
                .child(message.to_string()),
        );
    }

    body = body.child(render_question_prompt_markdown(
        prompt,
        active_field,
        draft,
        Rc::clone(&handlers.on_copy_code),
        cx,
    ));

    body = body.child(render_active_question_controls(
        active_field,
        draft,
        handlers,
        cx,
    ));

    if let Some(error_text) = &active_validation.error {
        let danger = cx.theme().danger;

        body = body.child(
            div()
                .debug_selector(|| "question-validation-error".to_string())
                .w_full()
                .min_w_0()
                .text_size(px(11.5))
                .text_color(danger)
                .child(error_text.clone()),
        );
    }

    body.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_question_footer(
    prompt: &QuestionPrompt,
    active_field: &QuestionField,
    safe_index: usize,
    total: usize,
    is_last: bool,
    submitting: bool,
    active_validation: &QuestionFieldValidation,
    all_valid: bool,
    handlers: &QuestionCardHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let is_choice_field = matches!(
        active_field.input_type,
        QuestionFieldType::SingleSelect
            | QuestionFieldType::MultiSelect
            | QuestionFieldType::Boolean
    );

    let shortcut_hint = if is_choice_field {
        tr!(cx, "prompt.choice_shortcuts_hint")
    } else if active_field.input_type == QuestionFieldType::Text {
        tr!(cx, "prompt.multiline_shortcuts_hint")
    } else {
        tr!(cx, "prompt.text_shortcuts_hint")
    };

    let mut footer_left = div().flex().items_center().gap(px(8.0)).min_w_0();

    if total > 1 {
        let on_back = Rc::clone(&handlers.on_set_step);
        let prev_step = safe_index.saturating_sub(1);

        footer_left = footer_left.child(
            div()
                .debug_selector(|| "question-back-btn".to_string())
                .child(
                    Button::new("question-back", tr!(cx, "prompt.back"))
                        .icon(IconName::ChevronLeft)
                        .size(UiSize::Sm)
                        .secondary()
                        .disabled(safe_index == 0 || submitting)
                        .on_click(move |_event, window, cx| {
                            on_back(prev_step, window, cx);
                        }),
                ),
        );
    }

    footer_left = footer_left.child(
        div()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_size(px(11.0))
            .text_color(theme.fg_muted)
            .child(shortcut_hint),
    );

    let mut footer_right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

    if prompt.is_async() {
        let on_later = Rc::clone(&handlers.on_cancel);

        footer_right = footer_right.child(
            div()
                .debug_selector(|| "question-answer-later-btn".to_string())
                .child(
                    Button::new("question-answer-later", tr!(cx, "prompt.answer_later"))
                        .size(UiSize::Sm)
                        .ghost()
                        .disabled(submitting)
                        .on_click(move |_event, window, cx| {
                            on_later(window, cx);
                        }),
                ),
        );
    } else if prompt.is_optional()
        && let Some(on_skip_optional) = handlers.on_skip_optional.as_ref()
    {
        let on_skip_opt = Rc::clone(on_skip_optional);

        footer_right = footer_right.child(
            div()
                .debug_selector(|| "question-skip-optional-btn".to_string())
                .child(
                    Button::new("question-skip-optional", tr!(cx, "prompt.skip"))
                        .size(UiSize::Sm)
                        .ghost()
                        .disabled(submitting)
                        .on_click(move |_event, window, cx| {
                            on_skip_opt(window, cx);
                        }),
                ),
        );
    }

    if !active_field.required && !active_validation.answered && !is_last {
        let on_skip = Rc::clone(&handlers.on_set_step);
        let next_step = (safe_index + 1).min(total - 1);

        footer_right = footer_right.child(
            div()
                .debug_selector(|| "question-skip-btn".to_string())
                .child(
                    Button::new("question-skip", tr!(cx, "prompt.skip"))
                        .size(UiSize::Sm)
                        .ghost()
                        .disabled(submitting)
                        .on_click(move |_event, window, cx| {
                            on_skip(next_step, window, cx);
                        }),
                ),
        );
    }

    let primary_label = if is_last {
        if !active_field.required && !active_validation.answered && total > 1 {
            tr!(cx, "prompt.skip_and_submit")
        } else {
            tr!(cx, "prompt.submit")
        }
    } else {
        tr!(cx, "prompt.next")
    };

    let primary_disabled = submitting || !active_validation.valid || (is_last && !all_valid);
    let on_confirm = Rc::clone(&handlers.on_confirm_step);

    let mut primary_btn = Button::new("question-submit", primary_label)
        .size(UiSize::Sm)
        .primary()
        .loading(submitting)
        .disabled(primary_disabled);

    if !is_last && !submitting {
        primary_btn = primary_btn.trailing_icon(IconName::ChevronRight);
    }

    footer_right = footer_right.child(
        div()
            .debug_selector(|| "question-submit-btn".to_string())
            .child(primary_btn.on_click(move |_event, window, cx| {
                on_confirm(window, cx);
            })),
    );

    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(8.0))
        .rounded_b(px(13.0))
        .border_t_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control.opacity(0.35))
        .child(footer_left)
        .child(footer_right)
        .into_any_element()
}

fn render_question_prompt_markdown(
    prompt: &QuestionPrompt,
    field: &QuestionField,
    draft: &QuestionDraftState,
    on_copy_code: CopyCodeFn,
    cx: &mut Context<PromptCardsPanel>,
) -> AnyElement {
    let Some(blocks) = draft.prompt_blocks.get(&field.id) else {
        return div()
            .w_full()
            .min_w_0()
            .text_size(px(13.0))
            .line_height(px(19.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.theme().fg_primary)
            .child(field.prompt.clone())
            .into_any_element();
    };
    if blocks.is_empty() {
        return div()
            .w_full()
            .min_w_0()
            .text_size(px(13.0))
            .line_height(px(19.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.theme().fg_primary)
            .child(field.prompt.clone())
            .into_any_element();
    }

    let row_key = format!("question-md-{}-{}", prompt.question_request_id, field.id);
    let mut pending_highlights = Vec::new();
    let mut pending_images = Vec::new();
    let mut pending_mermaid = Vec::new();
    let mut pending_math = Vec::new();

    let mut pending = MarkdownPendingRequests {
        highlights: &mut pending_highlights,
        images: &mut pending_images,
        mermaid: &mut pending_mermaid,
        math: &mut pending_math,
    };

    let request_id = prompt.question_request_id.clone();
    let panel = cx.weak_entity();

    let md_ctx = MarkdownRenderContext {
        row_key: &row_key,
        workspace_root: None,
        local_media_epoch: 0,
        // Question Markdown has no workspace context for reading or displaying local files.
        allow_local_file_images: false,
        auto_load_external_images: false,
        message_image_gallery: None,
        resolved_markdown_images: None,
        expanded_code_blocks: &Default::default(),
        markdown_view_toggles: Some(&draft.markdown_view_toggles),
        table_col_widths: None,
        selection: None,
        stream_fade: None,
        stable_block_count: blocks.len(),
        on_copy_code: Some(on_copy_code),
        on_toggle_code_expand: None,
        on_toggle_markdown_view: Some(Rc::new(move |key, _window, cx| {
            let _ = panel.update(cx, |panel, cx| {
                panel.toggle_question_markdown(&request_id, key, cx)
            });
        })),
        on_resize_table_columns: None,
        on_open_image: None,
        on_image_context_menu: None,
        on_open_mermaid: None,
        on_open_url: Some(Rc::new(|url, _window, cx| {
            if is_safe_http_url(url.as_ref()) {
                cx.open_url(url.as_ref());
            }
        })),
        on_open_file: None,
        // Inline native WebViews are disabled inside modal prompt cards.
        html_preview_owner: None,
        on_html_preview_action: None,
    };
    let body = render_markdown_blocks(blocks, &md_ctx, &mut pending, cx);

    if !pending_mermaid.is_empty()
        || !pending_math.is_empty()
        || !pending_highlights.is_empty()
        || !pending_images.is_empty()
    {
        let panel = cx.weak_entity();

        cx.defer(move |cx| {
            if !pending_images.is_empty()
                && let Some(entity) = panel.upgrade()
            {
                let loader = entity.read(cx).image_loader.clone();
                dispatch_image_requests(pending_images, loader, panel.clone(), cx);
            }

            if !pending_mermaid.is_empty() {
                dispatch_mermaid_requests(pending_mermaid, panel.clone(), cx);
            }
            if !pending_math.is_empty() {
                dispatch_math_requests(pending_math, panel.clone(), cx);
            }
            if !pending_highlights.is_empty() {
                dispatch_highlight_requests(pending_highlights, panel, cx);
            }
        });
    }

    body
}

fn render_active_question_controls(
    field: &QuestionField,
    draft: &QuestionDraftState,
    handlers: &QuestionCardHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let submitting = draft.is_submitting();

    let Some(field_draft) = draft.fields.get(&field.id) else {
        return div().into_any_element();
    };

    let mut section = div().flex().flex_col().gap(px(6.0)).w_full().min_w_0();

    if field.input_type == QuestionFieldType::MultiSelect {
        let mut hint = tr!(cx, "prompt.select_all_that_apply").to_string();

        if let Some(min_items) = field.min_items {
            hint.push_str(&tr!(cx, "prompt.min_constraint", count = min_items));
        }
        if let Some(max_items) = field.max_items {
            hint.push_str(&tr!(cx, "prompt.max_constraint", count = max_items));
        }

        section = section.child(
            div()
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(hint),
        );
    }

    match (field.input_type, field_draft) {
        (
            QuestionFieldType::SingleSelect,
            QuestionFieldDraft::SingleSelect {
                selected,
                other_input,
            },
        ) => {
            let options = effective_choice_options(field, cx);

            for (idx, option) in options.iter().enumerate() {
                let is_selected = selected.as_deref() == Some(option.id.as_str());

                section = section.child(render_choice_option_card(
                    field,
                    option,
                    idx,
                    is_selected,
                    false,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
            }

            if field.allow_other
                && let Some(input) = other_input
            {
                let is_selected = selected.as_deref() == Some(OTHER_OPTION_SENTINEL);

                section = section.child(render_inline_other_box(
                    field,
                    options.len(),
                    input,
                    is_selected,
                    false,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
            }
        }
        (
            QuestionFieldType::MultiSelect,
            QuestionFieldDraft::MultiSelect {
                selected,
                use_other,
                other_input,
            },
        ) => {
            let options = effective_choice_options(field, cx);

            for (idx, option) in options.iter().enumerate() {
                let is_selected = selected.contains(&option.id);

                section = section.child(render_choice_option_card(
                    field,
                    option,
                    idx,
                    is_selected,
                    true,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
            }

            if field.allow_other
                && let Some(input) = other_input
            {
                section = section.child(render_inline_other_box(
                    field,
                    options.len(),
                    input,
                    *use_other,
                    true,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
            }
        }
        (QuestionFieldType::Boolean, QuestionFieldDraft::Boolean(val)) => {
            let options = effective_choice_options(field, cx);

            for (idx, option) in options.iter().enumerate() {
                let opt_bool = parse_boolean_option_id(&option.id, idx);
                let is_selected = *val == Some(opt_bool);

                section = section.child(render_choice_option_card(
                    field,
                    option,
                    idx,
                    is_selected,
                    false,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
            }
        }
        (QuestionFieldType::Text, QuestionFieldDraft::TextArea(input)) => {
            let mut box_wrap = div().w_full();
            if submitting {
                box_wrap = box_wrap.opacity(0.6);
            }
            section = section.child(box_wrap.child(input.clone()));
        }
        (
            QuestionFieldType::Number | QuestionFieldType::Integer,
            QuestionFieldDraft::NumberInput(input),
        ) => {
            let mut box_wrap = div().w_full();
            if submitting {
                box_wrap = box_wrap.opacity(0.6);
            }
            section = section.child(box_wrap.child(input.clone()));
        }
        _ => {}
    }

    section.into_any_element()
}

fn render_choice_indicator(is_multi: bool, is_selected: bool, theme: &Theme) -> AnyElement {
    let mut el = div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(16.0))
        .border_1();

    el = if is_multi {
        el.rounded(px(4.0))
    } else {
        el.rounded_full()
    };

    if is_selected {
        el = el.border_color(theme.accent).bg(theme.accent);

        if is_multi {
            el = el.child(
                Icon::new(IconName::Check)
                    .size(px(11.0))
                    .color(theme.accent_fg),
            );
        } else {
            el = el.child(div().size(px(6.0)).rounded_full().bg(theme.accent_fg));
        }
    } else {
        el = el
            .border_color(theme.fg_muted.opacity(0.55))
            .bg(theme.bg_panel);
    }

    el.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_choice_row_shell(
    id: SharedString,
    debug_selector: impl Fn() -> String + 'static,
    kbd_debug_selector: Option<Box<dyn Fn() -> String + 'static>>,
    idx: usize,
    is_selected: bool,
    is_multi: bool,
    submitting: bool,
    submitting_opacity: f32,
    content: impl IntoElement,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    theme: &Theme,
) -> AnyElement {
    let hover_bg = theme.bg_control;
    let hover_border = theme.accent.opacity(0.6);

    let mut row = div()
        .id(id)
        .debug_selector(debug_selector)
        .flex()
        .items_start()
        .gap(px(10.0))
        .w_full()
        .min_w_0()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .border_1()
        .child(
            div()
                .pt(px(2.0))
                .flex_shrink_0()
                .child(render_choice_indicator(is_multi, is_selected, theme)),
        )
        .child(content);

    row = if is_selected {
        row.border_color(theme.accent)
            .bg(theme.accent_soft.opacity(0.6))
    } else {
        row.border_color(theme.border_subtle)
            .bg(theme.bg_control.opacity(0.4))
            .hover(move |s| s.border_color(hover_border).bg(hover_bg))
    };

    if idx < 9 {
        let mut kbd = div()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .min_w(px(20.0))
            .h(px(20.0))
            .px(px(4.0))
            .rounded(px(5.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .font_family(theme.mono_font_family.clone())
            .text_size(px(10.5))
            .text_color(theme.fg_muted)
            .child(format!("{}", idx + 1));

        if let Some(sel) = kbd_debug_selector {
            kbd = kbd.debug_selector(sel);
        }

        row = row.child(kbd);
    }

    if submitting {
        row = row.opacity(submitting_opacity);
    } else {
        row = row.cursor_pointer().on_click(on_click);
    }

    row.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_choice_option_card(
    field: &QuestionField,
    option: &QuestionOption,
    idx: usize,
    is_selected: bool,
    is_multi: bool,
    submitting: bool,
    on_pick: ChoicePickFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let dbg_field = field.id.clone();
    let dbg_opt = option.id.clone();
    let dbg_field_lbl = field.id.clone();
    let dbg_opt_lbl = option.id.clone();
    let dbg_field_kbd = field.id.clone();
    let dbg_opt_kbd = option.id.clone();

    let mut label_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .min_w_0()
        .child(
            div()
                .debug_selector(move || format!("question-opt-label:{dbg_field_lbl}:{dbg_opt_lbl}"))
                .min_w_0()
                .max_w_full()
                .text_size(px(12.5))
                .line_height(px(18.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(option.label.clone()),
        );

    if option.recommended == Some(true) {
        label_row = label_row.child(Badge::new(tr!(cx, "prompt.recommended")).tone(UiTone::Accent));
    }

    let mut text_col = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .min_w_0()
        .flex_1()
        .child(label_row);

    if let Some(desc) = option
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        text_col = text_col.child(
            div()
                .w_full()
                .min_w_0()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(theme.fg_muted)
                .child(desc.to_string()),
        );
    }

    let field_id = field.id.clone();
    let opt_id = option.id.clone();

    render_choice_row_shell(
        SharedString::from(format!("question-choice-{}-{idx}-{}", field.id, option.id)),
        move || format!("question-opt:{dbg_field}:{dbg_opt}"),
        Some(Box::new(move || {
            format!("question-opt-kbd:{dbg_field_kbd}:{dbg_opt_kbd}")
        })),
        idx,
        is_selected,
        is_multi,
        submitting,
        0.5,
        text_col,
        move |_event, window, cx| on_pick(field_id.clone(), opt_id.clone(), idx, window, cx),
        theme,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_inline_other_box(
    field: &QuestionField,
    idx: usize,
    input: &Entity<TextInputView>,
    is_selected: bool,
    is_multi: bool,
    submitting: bool,
    on_pick: ChoicePickFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let mut input_wrap = div().w_full().min_w_0().child(input.clone());

    if is_multi && is_selected {
        input_wrap = input_wrap.on_mouse_down(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        });
    }

    let content_col = div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .min_w_0()
        .flex_1()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .w_full()
                .min_w_0()
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .text_size(px(12.5))
                        .line_height(px(18.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "prompt.other_custom_answer")),
                )
                .child(Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral)),
        )
        .child(input_wrap);

    let field_id = field.id.clone();

    render_choice_row_shell(
        SharedString::from(format!("question-other-{}", field.id)),
        || "question-other-box".to_string(),
        None,
        idx,
        is_selected,
        is_multi,
        submitting,
        0.6,
        content_col,
        move |_event, window, cx| {
            on_pick(
                field_id.clone(),
                OTHER_OPTION_SENTINEL.to_string(),
                idx,
                window,
                cx,
            );
        },
        theme,
    )
}
