//! Interactive `QuestionPrompt` single-step wizard card renderer.

use std::f32::consts::PI;
use std::rc::Rc;

use gpui::{
    AnimationExt, AnimationPhase, AnyElement, App, ClickEvent, Context, Div, Entity, FontWeight,
    Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    SpringAnimation, StatefulInteractiveElement, Styled, Transformation, Window, div, px, radians,
    svg,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{QuestionField, QuestionFieldType, QuestionOption, QuestionPrompt};
use nmd_ui::{
    ActiveTheme, Badge, Button, CollapsibleMotion, CollapsibleReveal, Disableable, Icon,
    IconButton, IconName, ScrollArea, StyledExt, TextInputView, Theme, UiSize, UiTone, blend_hsla,
    h_between, h_flex, h_stack, v_flex, v_stack,
};

use super::question_state::{
    QuestionDraftState, QuestionFieldDraft, QuestionFieldValidation, effective_choice_options,
    parse_boolean_option_id,
};
use super::url_card::is_safe_http_url;
use super::{
    ChoicePickFn, CollapsedToggleFn, CopyCodeFn, OTHER_OPTION_SENTINEL, PlanHeightChangeFn,
    PromptCardsPanel, PromptSubagentContext, StepSelectFn, WindowActionFn, debug_wrap,
    prompt_card_shell, render_subagent_pill,
};
use crate::cache_util::PendingAssetQueues;
use crate::{MarkdownRenderContext, render_markdown_blocks};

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

struct QuestionCardCtx<'a> {
    prompt: &'a QuestionPrompt,
    active_field: &'a QuestionField,
    safe_index: usize,
    total: usize,
    batch_index: usize,
    pending_count: usize,
    answered_count: usize,
    is_last: bool,
    submitting: bool,
    all_valid: bool,
    validation: QuestionFieldValidation,
    draft: &'a QuestionDraftState,
    disclosure: QuestionDisclosureState,
    handlers: QuestionCardHandlers,
    subagent_ctx: &'a PromptSubagentContext,
}

struct ChoiceRowSpec {
    id: SharedString,
    debug_selector: Box<dyn Fn() -> String + 'static>,
    kbd_debug_selector: Option<Box<dyn Fn() -> String + 'static>>,
    idx: usize,
    is_selected: bool,
    is_multi: bool,
    submitting_opacity: f32,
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
                icon.with_transformation(Transformation::rotate(radians(
                    anim.0.clamp(0.0, 1.0) * PI,
                )))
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
    let total = prompt.questions.len();
    let safe_index = draft.safe_step_index(total);

    let Some(active_field) = prompt.questions.get(safe_index) else {
        return div().into_any_element();
    };

    let (validation, answered_count, all_valid) =
        draft.summarize_validation(prompt, safe_index, cx);

    let ctx = QuestionCardCtx {
        prompt,
        active_field,
        safe_index,
        total,
        batch_index,
        pending_count,
        answered_count,
        is_last: safe_index + 1 >= total,
        submitting: draft.is_submitting(),
        all_valid,
        validation,
        draft,
        disclosure,
        handlers,
        subagent_ctx,
    };

    ctx.render(cx)
}

impl QuestionCardCtx<'_> {
    fn render(&self, cx: &mut Context<PromptCardsPanel>) -> AnyElement {
        let theme = cx.theme();
        let border_color = blend_hsla(theme.border_strong, theme.accent, 0.4);
        let open = self.disclosure.open;
        let card_focus = self.draft.focus_handle().clone();
        let card_focus_click = card_focus.clone();
        let on_interact = self.handlers.on_interact.clone();

        let mut card = prompt_card_shell(border_color, theme.elevated_surface(), theme)
            .debug_selector(move || {
                if open {
                    "question-prompt-card".to_string()
                } else {
                    "question-card-collapsed".to_string()
                }
            })
            .track_focus(&card_focus)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                if let Some(on_interact) = on_interact.as_ref() {
                    on_interact(window, cx);
                }
                if open && !card_focus_click.contains_focused(window, cx) {
                    window.focus(&card_focus_click, cx);
                }
            })
            .child(self.render_header(theme, cx));

        if !self.disclosure.mounted {
            return card.into_any_element();
        }

        let reveal_content = v_flex()
            .w_full()
            .min_w_0()
            .child(self.render_body(cx))
            .child(self.render_footer(cx));

        let height_cb = Rc::clone(&self.handlers.on_height_change);
        let reveal_id = SharedString::from(format!(
            "question-reveal-{}",
            self.prompt.question_request_id
        ));

        card = card.child(
            debug_wrap(
                || "question-body-reveal".to_string(),
                CollapsibleReveal::new(reveal_id, open, reveal_content)
                    .initial_open(self.disclosure.initial_open)
                    .on_height_change(move |h, window, cx| height_cb(h, window, cx)),
            )
            .w_full(),
        );

        card.into_any_element()
    }

    fn render_header(&self, theme: &Theme, cx: &App) -> AnyElement {
        let open = self.disclosure.open;
        let header_hover = theme.bg_control_hover;
        let on_toggle = Rc::clone(&self.handlers.on_set_collapsed);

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
            .on_click(move |_, window, cx| on_toggle(open, window, cx))
            .child(self.render_header_left(theme, cx))
            .child(self.render_header_right(theme, cx));

        header = if open {
            header.items_start()
        } else {
            header.items_center()
        };

        header = if self.disclosure.mounted {
            header
                .rounded_t(px(13.0))
                .border_b_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control.opacity(0.45))
        } else {
            header.rounded(px(13.0))
        };

        header.into_any_element()
    }

    fn render_header_left(&self, theme: &Theme, cx: &App) -> AnyElement {
        let field_header = self
            .active_field
            .header
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if !self.disclosure.open {
            let mut row = h_stack(6.0)
                .min_w_0()
                .flex_1()
                .child(Icon::new(IconName::Info).size(px(14.0)).color(theme.accent))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "prompt.question_title")),
                );

            if self.prompt.is_async() {
                row = row.child(Badge::new(tr!(cx, "prompt.async_badge")).tone(UiTone::Neutral));
            } else if self.prompt.is_optional() {
                row = row.child(match self.draft.optional_countdown_secs() {
                    Some(secs) => Badge::new(tr!(cx, "prompt.optional_countdown", seconds = secs))
                        .tone(UiTone::Warn),
                    None => Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral),
                });
            }

            if self.total > 1 {
                row = row.child(
                    Badge::new(format!("{}/{}", self.safe_index + 1, self.total))
                        .tone(UiTone::Accent),
                );
            }

            return row
                .child(
                    div()
                        .ellipsis()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .child(
                            field_header
                                .unwrap_or(self.active_field.prompt.as_str())
                                .to_string(),
                        ),
                )
                .into_any_element();
        }

        let title = field_header
            .map(SharedString::from)
            .unwrap_or_else(|| tr!(cx, "prompt.question_title"));

        let mut content = h_stack(6.0).flex_wrap().min_w_0().flex_1().child(
            div()
                .debug_selector(|| "question-header-title".to_string())
                .min_w_0()
                .max_w_full()
                .text_size(px(12.5))
                .line_height(px(18.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(title),
        );

        if let Some(subagent_label) = &self.prompt.subagent_label
            && let Some(pill) = render_subagent_pill(
                &format!("question-{}", self.prompt.question_request_id),
                subagent_label,
                self.prompt.subagent_id.as_ref(),
                self.subagent_ctx,
                theme,
            )
        {
            content = content.child(pill);
        }

        if self.prompt.is_async() {
            content = content.child(debug_wrap(
                || "question-async-badge".to_string(),
                Badge::new(tr!(cx, "prompt.async_badge")).tone(UiTone::Neutral),
            ));
        } else if self.prompt.is_optional() {
            content = content.child(debug_wrap(
                || "question-optional-badge".to_string(),
                Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral),
            ));

            if let Some(secs) = self.draft.optional_countdown_secs() {
                content = content.child(debug_wrap(
                    || "question-optional-countdown".to_string(),
                    Badge::new(tr!(cx, "prompt.optional_countdown", seconds = secs))
                        .tone(UiTone::Warn),
                ));
            }
        }

        if self.total > 1 {
            content = content.child(debug_wrap(
                || "question-step-counter".to_string(),
                Badge::new(format!("{} / {}", self.safe_index + 1, self.total))
                    .tone(UiTone::Accent),
            ));
        }

        if !self.active_field.required && !self.prompt.is_optional() {
            content = content.child(Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral));
        }

        if self.pending_count > 1 && self.handlers.on_switch_batch.is_none() {
            content = content.child(div().text_size(px(11.0)).text_color(theme.fg_muted).child(
                tr!(cx, "prompt.more_pending", count = self.pending_count - 1),
            ));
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
    }

    fn render_header_right(&self, theme: &Theme, cx: &App) -> AnyElement {
        let on_cancel = Rc::clone(&self.handlers.on_cancel);

        let mut header_right = h_stack(4.0)
            .debug_selector(|| "question-header-right".to_string())
            .flex_shrink_0();

        if self.pending_count > 1
            && let Some(on_switch_batch) = self.handlers.on_switch_batch.as_ref()
        {
            let batch_btn = |id: &'static str, icon: IconName, delta: isize| {
                let cb = Rc::clone(on_switch_batch);

                IconButton::new(id, icon)
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        cb(delta, window, cx);
                    })
            };

            header_right = header_right.child(
                h_stack(2.0)
                    .debug_selector(|| "question-batch-switcher".to_string())
                    .mr(px(4.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(batch_btn("question-batch-prev", IconName::ChevronLeft, -1))
                    .child(
                        div()
                            .px(px(2.0))
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(format!("{}/{}", self.batch_index + 1, self.pending_count)),
                    )
                    .child(batch_btn("question-batch-next", IconName::ChevronRight, 1)),
            );
        }

        if self.disclosure.open && self.total > 1 {
            header_right = header_right.child(
                div()
                    .mr(px(4.0))
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(
                        cx,
                        "prompt.answered_progress",
                        answered = self.answered_count,
                        total = self.total
                    )),
            );
        }

        let chevron_id = SharedString::from(format!(
            "question-chevron-{}",
            self.prompt.question_request_id
        ));

        header_right
            .child(
                h_flex()
                    .debug_selector(|| "question-collapse-btn".to_string())
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .child(render_question_chevron(
                        chevron_id,
                        self.disclosure.open,
                        theme.fg_muted,
                    )),
            )
            .child(
                debug_wrap(
                    || "question-cancel-btn".to_string(),
                    IconButton::new("question-cancel", IconName::X)
                        .size(UiSize::Xs)
                        .ghost()
                        .disabled(self.submitting)
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_cancel(window, cx);
                        }),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()),
            )
            .into_any_element()
    }

    fn render_body(&self, cx: &mut Context<PromptCardsPanel>) -> AnyElement {
        let mut body = ScrollArea::keyed(SharedString::from(format!(
            "question-form-scroll-{}",
            self.prompt.question_request_id
        )))
        .debug_selector(|| "question-form-body".to_string())
        .gap(px(8.0))
        .max_h(px(260.0))
        .px(px(14.0))
        .py(px(10.0));

        if self.safe_index == 0
            && let Some(message) = self
                .prompt
                .message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            body = body.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(cx.theme().fg_muted)
                    .child(message.to_string()),
            );
        }

        body = body
            .child(self.render_prompt_markdown(cx))
            .child(self.render_active_controls(cx));

        if let Some(error_text) = &self.validation.error {
            body = body.child(
                div()
                    .debug_selector(|| "question-validation-error".to_string())
                    .w_full()
                    .min_w_0()
                    .text_size(px(11.5))
                    .text_color(cx.theme().danger)
                    .child(error_text.clone()),
            );
        }

        body.into_any_element()
    }

    fn render_footer(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let submitting = self.submitting;

        let shortcut_hint = match self.active_field.input_type {
            QuestionFieldType::SingleSelect
            | QuestionFieldType::MultiSelect
            | QuestionFieldType::Boolean => tr!(cx, "prompt.choice_shortcuts_hint"),
            QuestionFieldType::Text => tr!(cx, "prompt.multiline_shortcuts_hint"),
            QuestionFieldType::Number | QuestionFieldType::Integer => {
                tr!(cx, "prompt.text_shortcuts_hint")
            }
        };

        let mut footer_left = h_stack(8.0).min_w_0();

        if self.total > 1 {
            let on_back = Rc::clone(&self.handlers.on_set_step);
            let prev_step = self.safe_index.saturating_sub(1);

            footer_left = footer_left.child(debug_wrap(
                || "question-back-btn".to_string(),
                Button::new("question-back", tr!(cx, "prompt.back"))
                    .icon(IconName::ChevronLeft)
                    .size(UiSize::Sm)
                    .secondary()
                    .disabled(self.safe_index == 0 || submitting)
                    .on_click(move |_, window, cx| on_back(prev_step, window, cx)),
            ));
        }

        footer_left = footer_left.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(shortcut_hint),
        );

        let ghost_btn =
            |sel: &'static str, id: &'static str, label: SharedString, on_click: WindowActionFn| {
                debug_wrap(
                    move || sel.to_string(),
                    Button::new(id, label)
                        .size(UiSize::Sm)
                        .ghost()
                        .disabled(submitting)
                        .on_click(move |_, window, cx| on_click(window, cx)),
                )
            };

        let mut footer_right = h_stack(6.0).flex_shrink_0();

        if self.prompt.is_async() {
            footer_right = footer_right.child(ghost_btn(
                "question-answer-later-btn",
                "question-answer-later",
                tr!(cx, "prompt.answer_later"),
                Rc::clone(&self.handlers.on_cancel),
            ));
        } else if self.prompt.is_optional()
            && let Some(on_skip_optional) = self.handlers.on_skip_optional.as_ref()
        {
            footer_right = footer_right.child(ghost_btn(
                "question-skip-optional-btn",
                "question-skip-optional",
                tr!(cx, "prompt.skip"),
                Rc::clone(on_skip_optional),
            ));
        }

        if !self.active_field.required && !self.validation.answered && !self.is_last {
            let on_skip = Rc::clone(&self.handlers.on_set_step);
            let next_step = (self.safe_index + 1).min(self.total - 1);

            footer_right = footer_right.child(ghost_btn(
                "question-skip-btn",
                "question-skip",
                tr!(cx, "prompt.skip"),
                Rc::new(move |window, cx| on_skip(next_step, window, cx)),
            ));
        }

        let primary_label = if self.is_last {
            if !self.active_field.required && !self.validation.answered && self.total > 1 {
                tr!(cx, "prompt.skip_and_submit")
            } else {
                tr!(cx, "prompt.submit")
            }
        } else {
            tr!(cx, "prompt.next")
        };

        let on_confirm = Rc::clone(&self.handlers.on_confirm_step);

        let mut primary_btn = Button::new("question-submit", primary_label)
            .size(UiSize::Sm)
            .primary()
            .loading(submitting)
            .disabled(submitting || !self.validation.valid || (self.is_last && !self.all_valid));

        if !self.is_last && !submitting {
            primary_btn = primary_btn.trailing_icon(IconName::ChevronRight);
        }

        footer_right = footer_right.child(debug_wrap(
            || "question-submit-btn".to_string(),
            primary_btn.on_click(move |_, window, cx| on_confirm(window, cx)),
        ));

        h_between()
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

    fn render_prompt_markdown(&self, cx: &mut Context<PromptCardsPanel>) -> AnyElement {
        let Some(blocks) = self
            .draft
            .prompt_blocks
            .get(&self.active_field.id)
            .filter(|b| !b.is_empty())
        else {
            return div()
                .w_full()
                .min_w_0()
                .text_size(px(13.0))
                .line_height(px(19.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().fg_primary)
                .child(self.active_field.prompt.clone())
                .into_any_element();
        };

        let row_key = format!(
            "question-md-{}-{}",
            self.prompt.question_request_id, self.active_field.id
        );
        let mut pending_queues = PendingAssetQueues::default();
        let mut pending = pending_queues.as_markdown_pending();
        let request_id = self.prompt.question_request_id.clone();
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
            markdown_view_toggles: Some(&self.draft.markdown_view_toggles),
            table_col_widths: None,
            selection: None,
            stream_fade: None,
            stable_block_count: blocks.len(),
            on_copy_code: Some(Rc::clone(&self.handlers.on_copy_code)),
            on_toggle_code_expand: None,
            on_toggle_markdown_view: Some(Rc::new(move |key, _, cx| {
                let _ = panel.update(cx, |p, cx| p.toggle_question_markdown(&request_id, key, cx));
            })),
            on_resize_table_columns: None,
            on_open_image: None,
            on_image_context_menu: None,
            on_open_mermaid: None,
            on_open_url: Some(Rc::new(|url, _, cx| {
                if is_safe_http_url(url.as_ref()) {
                    cx.open_url(url.as_ref());
                }
            })),
            on_open_file: None,
            html_preview_owner: None,
            on_html_preview_action: None,
        };
        let body = render_markdown_blocks(blocks, &md_ctx, &mut pending, cx);

        if !pending_queues.is_empty() {
            let panel = cx.weak_entity();

            cx.defer(move |cx| {
                let loader = (!pending_queues.images.is_empty())
                    .then(|| {
                        panel
                            .upgrade()
                            .and_then(|e| e.read(cx).image_loader.clone())
                    })
                    .flatten();
                pending_queues.dispatch_now(loader, panel, cx);
            });
        }

        body
    }

    fn render_active_controls(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let field = self.active_field;

        let Some(field_draft) = self.draft.fields.get(&field.id) else {
            return div().into_any_element();
        };

        let mut section = v_stack(6.0).w_full().min_w_0();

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
                QuestionFieldType::SingleSelect
                | QuestionFieldType::MultiSelect
                | QuestionFieldType::Boolean,
                QuestionFieldDraft::SingleSelect { .. }
                | QuestionFieldDraft::MultiSelect { .. }
                | QuestionFieldDraft::Boolean(_),
            ) => {
                let is_multi = field.input_type == QuestionFieldType::MultiSelect;
                let options = effective_choice_options(field, cx);

                for (idx, option) in options.iter().enumerate() {
                    let is_selected = match field_draft {
                        QuestionFieldDraft::SingleSelect { selected, .. } => {
                            selected.as_deref() == Some(option.id.as_str())
                        }
                        QuestionFieldDraft::MultiSelect { selected, .. } => {
                            selected.contains(&option.id)
                        }
                        QuestionFieldDraft::Boolean(val) => {
                            *val == Some(parse_boolean_option_id(&option.id, idx))
                        }
                        _ => false,
                    };

                    section = section.child(self.render_choice_option(
                        option,
                        idx,
                        is_selected,
                        is_multi,
                        cx,
                    ));
                }

                if field.allow_other {
                    let other_state = match field_draft {
                        QuestionFieldDraft::SingleSelect {
                            selected,
                            other_input: Some(input),
                        } => Some((input, selected.as_deref() == Some(OTHER_OPTION_SENTINEL))),
                        QuestionFieldDraft::MultiSelect {
                            use_other,
                            other_input: Some(input),
                            ..
                        } => Some((input, *use_other)),
                        _ => None,
                    };

                    if let Some((input, is_selected)) = other_state {
                        section = section.child(self.render_inline_other_box(
                            options.len(),
                            input,
                            is_selected,
                            is_multi,
                            cx,
                        ));
                    }
                }
            }
            (QuestionFieldType::Text, QuestionFieldDraft::TextArea(input)) => {
                section = section.child(wrap_text_input(input.clone(), self.submitting));
            }
            (
                QuestionFieldType::Number | QuestionFieldType::Integer,
                QuestionFieldDraft::NumberInput(input),
            ) => {
                section = section.child(wrap_text_input(input.clone(), self.submitting));
            }
            _ => {}
        }

        section.into_any_element()
    }

    fn render_choice_option(
        &self,
        option: &QuestionOption,
        idx: usize,
        is_selected: bool,
        is_multi: bool,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let field = self.active_field;
        let (dbg_field, dbg_opt) = (field.id.clone(), option.id.clone());
        let (dbg_field_lbl, dbg_opt_lbl) = (field.id.clone(), option.id.clone());
        let (dbg_field_kbd, dbg_opt_kbd) = (field.id.clone(), option.id.clone());

        let mut label_row = h_stack(6.0).flex_wrap().w_full().min_w_0().child(
            choice_title_div(option.label.clone(), theme).debug_selector(move || {
                format!("question-opt-label:{dbg_field_lbl}:{dbg_opt_lbl}")
            }),
        );

        if option.recommended == Some(true) {
            label_row =
                label_row.child(Badge::new(tr!(cx, "prompt.recommended")).tone(UiTone::Accent));
        }

        let mut text_col = v_stack(2.0).min_w_0().flex_1().child(label_row);

        if let Some(desc) = option
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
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

        let (field_id, opt_id) = (field.id.clone(), option.id.clone());
        let on_pick = Rc::clone(&self.handlers.on_pick_choice);

        self.render_choice_row_shell(
            ChoiceRowSpec {
                id: SharedString::from(format!("question-choice-{}-{idx}-{}", field.id, option.id)),
                debug_selector: Box::new(move || format!("question-opt:{dbg_field}:{dbg_opt}")),
                kbd_debug_selector: Some(Box::new(move || {
                    format!("question-opt-kbd:{dbg_field_kbd}:{dbg_opt_kbd}")
                })),
                idx,
                is_selected,
                is_multi,
                submitting_opacity: 0.5,
            },
            text_col,
            move |_, window, cx| on_pick(field_id.clone(), opt_id.clone(), idx, window, cx),
            theme,
        )
    }

    fn render_inline_other_box(
        &self,
        idx: usize,
        input: &Entity<TextInputView>,
        is_selected: bool,
        is_multi: bool,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let field_id = self.active_field.id.clone();
        let mut input_wrap = div().w_full().min_w_0().child(input.clone());

        if is_multi && is_selected {
            input_wrap =
                input_wrap.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        }

        let content_col = v_stack(5.0)
            .min_w_0()
            .flex_1()
            .child(
                h_stack(6.0)
                    .flex_wrap()
                    .w_full()
                    .min_w_0()
                    .child(choice_title_div(
                        tr!(cx, "prompt.other_custom_answer"),
                        theme,
                    ))
                    .child(Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral)),
            )
            .child(input_wrap);

        let on_pick = Rc::clone(&self.handlers.on_pick_choice);
        let id = SharedString::from(format!("question-other-{field_id}"));

        self.render_choice_row_shell(
            ChoiceRowSpec {
                id,
                debug_selector: Box::new(|| "question-other-box".to_string()),
                kbd_debug_selector: None,
                idx,
                is_selected,
                is_multi,
                submitting_opacity: 0.6,
            },
            content_col,
            move |_, window, cx| {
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

    fn render_choice_row_shell(
        &self,
        spec: ChoiceRowSpec,
        content: impl IntoElement,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        theme: &Theme,
    ) -> AnyElement {
        let hover_bg = theme.bg_control;
        let hover_border = theme.accent.opacity(0.6);

        let mut row = div()
            .id(spec.id)
            .debug_selector(spec.debug_selector)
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
                    .child(render_choice_indicator(
                        spec.is_multi,
                        spec.is_selected,
                        theme,
                    )),
            )
            .child(content);

        row = if spec.is_selected {
            row.border_color(theme.accent)
                .bg(theme.accent_soft.opacity(0.6))
        } else {
            row.border_color(theme.border_subtle)
                .bg(theme.bg_control.opacity(0.4))
                .hover(move |s| s.border_color(hover_border).bg(hover_bg))
        };

        if spec.idx < 9 {
            let mut kbd = h_flex()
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
                .child(format!("{}", spec.idx + 1));

            if let Some(sel) = spec.kbd_debug_selector {
                kbd = kbd.debug_selector(sel);
            }

            row = row.child(kbd);
        }

        if self.submitting {
            row = row.opacity(spec.submitting_opacity);
        } else {
            row = row.cursor_pointer().on_click(on_click);
        }

        row.into_any_element()
    }
}

fn choice_title_div(label: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .min_w_0()
        .max_w_full()
        .text_size(px(12.5))
        .line_height(px(18.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.fg_primary)
        .child(label.into())
}

fn wrap_text_input(input: impl IntoElement, submitting: bool) -> AnyElement {
    let wrap = div().w_full().child(input);
    if submitting { wrap.opacity(0.6) } else { wrap }.into_any_element()
}

fn render_choice_indicator(is_multi: bool, is_selected: bool, theme: &Theme) -> AnyElement {
    let mut el = h_flex().justify_center().size(px(16.0)).border_1();

    el = if is_multi {
        el.rounded(px(4.0))
    } else {
        el.rounded_full()
    };

    if is_selected {
        el = el.border_color(theme.accent).bg(theme.accent);

        el = if is_multi {
            el.child(
                Icon::new(IconName::Check)
                    .size(px(11.0))
                    .color(theme.accent_fg),
            )
        } else {
            el.child(div().size(px(6.0)).rounded_full().bg(theme.accent_fg))
        };
    } else {
        el = el
            .border_color(theme.fg_muted.opacity(0.55))
            .bg(theme.bg_panel);
    }

    el.into_any_element()
}
