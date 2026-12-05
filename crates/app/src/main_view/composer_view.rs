//! Floating composer card with frameless auto-growing IME textarea, live model/effort/mode
//! selectors, context usage ring, send/stop circular button, and queued prompts stack.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, InteractiveElement, IntoElement, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmt_protocol::chat::{
    ChatConfigOption, ChatPhase, ContextUsage, PermissionPrompt, PlanStep, QuestionPrompt,
    QueuePauseReason, QueuedPromptItem, UrlPrompt, ViewSlots,
};
use nmt_protocol::id::ProviderId;
use nmt_protocol::provider::{ProviderConfig, ProviderKind};
use nmt_protocol::state::{
    BusySubmitBehavior, CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference,
    SendShortcut,
};
use nmt_runtime::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use nmt_ui::{
    ActiveTheme, AnimatedPresence, Badge, Button, ContextUsageRing, Icon, IconName,
    OVERLAY_PRIORITY_SELECT, OverlayMotion, ProviderIcon, ProviderLogo, Select, SelectAlign,
    SelectOption, SubmitShortcut, TextAreaView, TextInputEvent, Theme, UiLocale, UiSize, UiTone,
    tooltip_text, tr,
};

use super::prompt_cards::{
    QuestionCardHandlers, QuestionDraftState, estimate_prompt_stack_height, render_permission_card,
    render_plan_bar, render_question_card, render_url_card,
};
use crate::app_store::{AppStore, ComposerPrefsSlice};
use crate::shortcuts::send_shortcut_label;

#[derive(Clone, Debug)]
pub enum ComposerEvent {
    SubmitPrompt {
        text: String,
        steer: bool,
    },
    CancelTurn,
    SelectProvider(ProviderId),
    SetConfigOption {
        config_id: String,
        value: String,
    },
    SetMode(String),
    RemoveQueuedPrompt(String),
    ResumeQueue,
    RespondPermission {
        request_id: String,
        decision: PermissionDecision,
    },
    RespondQuestion {
        request_id: String,
        decision: QuestionDecision,
    },
    RespondUrl {
        request_id: String,
        decision: UrlDecision,
    },
    HeightChanged(Pixels),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerSessionState {
    pub provider_id: Option<ProviderId>,
    pub provider_kind: Option<ProviderKind>,
    pub is_live: bool,
    pub phase: ChatPhase,
    pub config_options: Vec<ChatConfigOption>,
    pub usage: Option<ContextUsage>,
    pub queued_prompts: Vec<QueuedPromptItem>,
    pub queue_paused_reason: Option<QueuePauseReason>,
    pub pending_permissions: Vec<PermissionPrompt>,
    pub pending_questions: Vec<QuestionPrompt>,
    pub pending_url_elicitations: Vec<UrlPrompt>,
    pub plan: Vec<PlanStep>,
    pub last_error: Option<String>,
}

impl ComposerSessionState {
    pub fn from_slots(
        provider_id: ProviderId,
        provider_kind: ProviderKind,
        is_live: bool,
        slots: &ViewSlots,
    ) -> Self {
        Self {
            provider_id: Some(provider_id),
            provider_kind: Some(provider_kind),
            is_live,
            phase: slots.phase,
            config_options: slots.config_options.clone(),
            usage: slots.usage,
            queued_prompts: slots.queued_prompts.clone().unwrap_or_default(),
            queue_paused_reason: slots.queue_paused_reason,
            pending_permissions: slots.pending_permissions.clone(),
            pending_questions: slots.pending_questions.clone().unwrap_or_default(),
            pending_url_elicitations: slots.pending_url_elicitations.clone().unwrap_or_default(),
            plan: slots.plan.clone(),
            last_error: slots.last_error.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveDropdown {
    Provider,
    Model,
    Effort,
    Mode,
}

/// Independent floating composer pane isolated from streaming text updates.
pub(crate) struct ComposerView {
    prefs: ComposerPrefsSlice,
    session: ComposerSessionState,
    input: Entity<TextAreaView>,
    dropdown: AnimatedPresence<ActiveDropdown>,
    question_draft: Option<QuestionDraftState>,
    plan_expanded: bool,
    last_reported_height: Pixels,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ComposerEvent> for ComposerView {}

impl ComposerView {
    pub fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        let prefs = store.read(cx).composer_prefs_slice();
        let placeholder = composer_placeholder(prefs.send_shortcut, cx);
        let shortcut = map_submit_shortcut(prefs.send_shortcut);

        let input = cx.new(|cx| {
            TextAreaView::new(cx)
                .frameless(true)
                .min_lines(2)
                .max_lines(8)
                .submit_shortcut(shortcut)
                .placeholder(placeholder)
        });

        let input_sub = cx.subscribe(&input, |this, _input, event, cx| match event {
            TextInputEvent::Submit(text) => {
                this.handle_submit_text(text.as_ref(), cx);
            }
            TextInputEvent::Changed(_) => {
                this.report_height_if_changed(cx);

                cx.notify();
            }
            TextInputEvent::Escape => {
                if this.dropdown.is_open() {
                    this.close_dropdown(cx);
                } else if this.is_running() {
                    cx.emit(ComposerEvent::CancelTurn);
                }
            }
        });

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).composer_prefs_slice();

            if this.prefs != next {
                let shortcut_changed = this.prefs.send_shortcut != next.send_shortcut;

                this.prefs = next;

                if shortcut_changed {
                    let mapped = map_submit_shortcut(this.prefs.send_shortcut);
                    let ph = composer_placeholder(this.prefs.send_shortcut, cx);

                    this.input.update(cx, |input, cx| {
                        input.set_submit_shortcut(mapped, cx);
                        input.set_placeholder(ph, cx);
                    });
                }

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            let ph = composer_placeholder(this.prefs.send_shortcut, cx);

            this.input.update(cx, |input, cx| {
                input.set_placeholder(ph, cx);
            });

            cx.notify();
        });

        let initial_height = compute_composer_height(
            input.read(cx).desired_height(),
            &ComposerSessionState::default(),
            false,
        );

        Self {
            prefs,
            session: ComposerSessionState::default(),
            input,
            dropdown: AnimatedPresence::closed(),
            question_draft: None,
            plan_expanded: false,
            last_reported_height: initial_height,
            render_count: Cell::new(0),
            _subscriptions: vec![input_sub, store_sub, theme_sub, locale_sub],
        }
    }

    pub fn desired_height(&self, cx: &App) -> Pixels {
        compute_composer_height(
            self.input.read(cx).desired_height(),
            &self.session,
            self.plan_expanded,
        )
    }

    fn report_height_if_changed(&mut self, cx: &mut Context<Self>) {
        let next = self.desired_height(cx);

        if (f32::from(self.last_reported_height) - f32::from(next)).abs() > 0.5 {
            self.last_reported_height = next;

            cx.emit(ComposerEvent::HeightChanged(next));
        }
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    pub fn input_focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }

    #[cfg(test)]
    pub(crate) fn set_draft_text(&mut self, text: &str, window: &Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.set_text(text, window, cx);
        });

        cx.notify();
    }

    pub fn clear_draft(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.clear(window, cx);
        });

        cx.notify();
    }

    pub fn sync_session(&mut self, next: ComposerSessionState, cx: &mut Context<Self>) {
        if self.session != next {
            self.session = next;

            self.sync_question_draft(cx);

            if self.session.plan.is_empty() {
                self.plan_expanded = false;
            }

            self.report_height_if_changed(cx);

            cx.notify();
        }
    }

    fn sync_question_draft(&mut self, cx: &mut Context<Self>) {
        match self.session.pending_questions.first() {
            Some(prompt) => {
                let needs_init = self
                    .question_draft
                    .as_ref()
                    .is_none_or(|draft| draft.request_id() != prompt.question_request_id);

                if needs_init {
                    self.question_draft = Some(QuestionDraftState::new(prompt, cx));
                }
            }
            None => {
                self.question_draft = None;
            }
        }
    }

    fn toggle_plan_expanded(&mut self, cx: &mut Context<Self>) {
        self.plan_expanded = !self.plan_expanded;

        self.report_height_if_changed(cx);

        cx.notify();
    }

    fn render_active_prompt_card(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if let Some(prompt) = self.session.pending_permissions.first() {
            let entity = cx.entity().clone();

            return Some(render_permission_card(
                prompt,
                self.session.pending_permissions.len(),
                Rc::new(move |request_id, decision, _window, cx| {
                    entity.update(cx, |_this, cx| {
                        cx.emit(ComposerEvent::RespondPermission {
                            request_id,
                            decision,
                        });
                    });
                }),
                cx,
            ));
        }

        if let Some(prompt) = self.session.pending_questions.first()
            && let Some(draft) = &self.question_draft
        {
            let entity_single = cx.entity().clone();
            let entity_multi = cx.entity().clone();
            let entity_bool = cx.entity().clone();
            let entity_resp = cx.entity().clone();

            let handlers = QuestionCardHandlers {
                on_select_single: Rc::new(move |field_id, option_id, _window, cx| {
                    entity_single.update(cx, |this, cx| {
                        if let Some(draft) = this.question_draft.as_mut() {
                            draft.select_single(&field_id, option_id);
                        }

                        cx.notify();
                    });
                }),
                on_toggle_multi: Rc::new(move |field_id, option_id, max_items, _window, cx| {
                    entity_multi.update(cx, |this, cx| {
                        if let Some(draft) = this.question_draft.as_mut() {
                            draft.toggle_multi(&field_id, &option_id, max_items);
                        }

                        cx.notify();
                    });
                }),
                on_set_boolean: Rc::new(move |field_id, val, _window, cx| {
                    entity_bool.update(cx, |this, cx| {
                        if let Some(draft) = this.question_draft.as_mut() {
                            draft.set_boolean(&field_id, val);
                        }

                        cx.notify();
                    });
                }),
                on_respond: Rc::new(move |request_id, decision, _window, cx| {
                    entity_resp.update(cx, |_this, cx| {
                        cx.emit(ComposerEvent::RespondQuestion {
                            request_id,
                            decision,
                        });
                    });
                }),
            };

            return Some(render_question_card(
                prompt,
                self.session.pending_questions.len(),
                draft,
                handlers,
                cx,
            ));
        }

        if let Some(prompt) = self.session.pending_url_elicitations.first() {
            let entity = cx.entity().clone();

            return Some(render_url_card(
                prompt,
                self.session.pending_url_elicitations.len(),
                Rc::new(move |request_id, decision, _window, cx| {
                    entity.update(cx, |_this, cx| {
                        cx.emit(ComposerEvent::RespondUrl {
                            request_id,
                            decision,
                        });
                    });
                }),
                cx,
            ));
        }

        None
    }

    pub fn submit_current(&mut self, window: &Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_string();

        if self.handle_submit_text(&text, cx) {
            self.input.update(cx, |input, cx| {
                input.clear(window, cx);
            });
        }
    }

    fn handle_submit_text(&mut self, raw: &str, cx: &mut Context<Self>) -> bool {
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            return false;
        }

        let steer =
            self.is_running() && self.prefs.busy_submit_behavior == BusySubmitBehavior::Steer;

        cx.emit(ComposerEvent::SubmitPrompt {
            text: trimmed.to_string(),
            steer,
        });

        true
    }

    fn is_running(&self) -> bool {
        matches!(
            self.session.phase,
            ChatPhase::Prompting
                | ChatPhase::AwaitingPermission
                | ChatPhase::Starting
                | ChatPhase::Replaying
        )
    }

    fn set_dropdown_open(&mut self, target: ActiveDropdown, open: bool, cx: &mut Context<Self>) {
        if open {
            self.dropdown.open(target, cx);
        } else if self
            .dropdown
            .current()
            .is_some_and(|(active, _)| *active == target)
        {
            self.close_dropdown(cx);
        }
    }

    fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        self.dropdown.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.dropdown,
            cx,
        );
    }

    fn render_queued_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.session.queued_prompts.is_empty() {
            return None;
        }

        let theme = cx.theme();
        let count = self.session.queued_prompts.len();
        let paused = self.session.queue_paused_reason.is_some();

        let mut header =
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_secondary)
                                .child(tr!(cx, "composer.queued_heading", count = count)),
                        )
                        .children(paused.then(|| {
                            Badge::new(tr!(cx, "composer.queue_paused")).tone(UiTone::Warn)
                        })),
                );

        if paused {
            header = header.child(
                Button::new("composer-resume-queue", tr!(cx, "composer.resume_queue"))
                    .size(UiSize::Sm)
                    .ghost()
                    .icon(IconName::Play)
                    .on_click(cx.listener(|_this, _event, _window, cx| {
                        cx.emit(ComposerEvent::ResumeQueue);
                    })),
            );
        }

        let hover_bg = theme.bg_control_hover;

        let mut list = div().flex().flex_col().gap(px(4.0)).w_full();

        for item in &self.session.queued_prompts {
            let remove_id = item.id.clone();

            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .bg(theme.bg_control)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.5))
                            .text_color(theme.fg_primary)
                            .child(item.text.clone()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("queued-remove-{}", item.id)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(20.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_click(cx.listener(
                                move |_this, _event: &ClickEvent, _window, cx| {
                                    cx.emit(ComposerEvent::RemoveQueuedPrompt(remove_id.clone()));
                                },
                            ))
                            .child(Icon::new(IconName::X).size(px(12.0)).color(theme.fg_muted)),
                    ),
            );
        }

        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .mb(px(8.0))
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .child(header)
                .child(list)
                .into_any_element(),
        )
    }

    fn render_provider_selector(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let enabled_providers: Vec<&ProviderConfig> =
            self.prefs.providers.iter().filter(|p| p.enabled).collect();

        if enabled_providers.is_empty() {
            return None;
        }

        let current_idx = self
            .session
            .provider_id
            .as_ref()
            .and_then(|id| enabled_providers.iter().position(|p| &p.id == id))
            .unwrap_or(0);

        let current = enabled_providers[current_idx];

        if self.session.is_live {
            let logo = ProviderLogo::resolve(Some(current.kind()), Some(&current.name));

            return Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded_full()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().fg_secondary)
                    .child(ProviderIcon::new(logo).size(px(14.0)))
                    .child(current.name.clone())
                    .into_any_element(),
            );
        }

        let options: Vec<SelectOption> = enabled_providers
            .iter()
            .map(|provider| {
                SelectOption::with_description(provider.name.clone(), provider.kind().as_str())
            })
            .collect();

        let ids: Vec<ProviderId> = enabled_providers.iter().map(|p| p.id.clone()).collect();

        let (mounted, open) = dropdown_state(&self.dropdown, ActiveDropdown::Provider);
        let this_select = cx.entity().clone();
        let this_open = cx.entity().clone();

        Some(
            Select::new("composer-provider-select", options, current_idx, open)
                .mounted(mounted)
                .compact(true)
                .open_upward(true)
                .align(SelectAlign::Left)
                .leading_icon(IconName::Bot)
                .priority(OVERLAY_PRIORITY_SELECT)
                .on_select(move |idx, _window, cx| {
                    if let Some(provider_id) = ids.get(*idx).cloned() {
                        this_select.update(cx, |_this, cx| {
                            cx.emit(ComposerEvent::SelectProvider(provider_id));
                        });
                    }
                })
                .on_open_change(move |next_open, _window, cx| {
                    this_open.update(cx, |this, cx| {
                        this.set_dropdown_open(ActiveDropdown::Provider, *next_open, cx);
                    });
                })
                .into_any_element(),
        )
    }

    fn render_config_select(
        &self,
        option: &ChatConfigOption,
        dropdown: ActiveDropdown,
        align: SelectAlign,
        leading_icon: Option<IconName>,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if option.options.is_empty() {
            return None;
        }

        let current_idx = option
            .options
            .iter()
            .position(|entry| entry.value == option.current_value)
            .unwrap_or(0);

        let select_options: Vec<SelectOption> = option
            .options
            .iter()
            .map(|entry| {
                if let Some(desc) = &entry.description {
                    SelectOption::with_description(entry.name.clone(), desc.clone())
                } else {
                    SelectOption::new(entry.name.clone())
                }
            })
            .collect();

        let values: Vec<String> = option.options.iter().map(|e| e.value.clone()).collect();
        let config_id = option.id.clone();
        let is_mode = dropdown == ActiveDropdown::Mode;
        let (mounted, open) = dropdown_state(&self.dropdown, dropdown);
        let this_select = cx.entity().clone();
        let this_open = cx.entity().clone();

        let mut select = Select::new(
            SharedString::from(format!("composer-cfg-{}", option.id)),
            select_options,
            current_idx,
            open,
        )
        .mounted(mounted)
        .compact(true)
        .open_upward(true)
        .align(align)
        .priority(OVERLAY_PRIORITY_SELECT)
        .on_select(move |idx, _window, cx| {
            if let Some(value) = values.get(*idx).cloned() {
                this_select.update(cx, |_this, cx| {
                    if is_mode {
                        cx.emit(ComposerEvent::SetMode(value));
                    } else {
                        cx.emit(ComposerEvent::SetConfigOption {
                            config_id: config_id.clone(),
                            value,
                        });
                    }
                });
            }
        })
        .on_open_change(move |next_open, _window, cx| {
            this_open.update(cx, |this, cx| {
                this.set_dropdown_open(dropdown, *next_open, cx);
            });
        });

        if let Some(icon) = leading_icon {
            select = select.leading_icon(icon);
        }

        Some(select.into_any_element())
    }
}

impl Render for ComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let theme = cx.theme();
        let is_focused = self.input.focus_handle(cx).is_focused(window);
        let has_text = !self.input.read(cx).text().trim().is_empty();
        let running = self.is_running();

        let surface = if theme.is_dark() {
            theme.bg_popover
        } else {
            theme.bg_panel
        };

        let border_color = if is_focused {
            theme.border_strong
        } else {
            theme.border_subtle
        };

        let model_opt = find_config_option(&self.session.config_options, &["model"], &["model"]);

        let effort_opt = find_config_option(
            &self.session.config_options,
            &["thought_level", "reasoning_effort", "effort"],
            &["effort", "thought", "reasoning"],
        );

        let mode_opt = find_config_option(&self.session.config_options, &["mode"], &["mode"]);

        let mut left_toolbar = div().flex().items_center().gap(px(4.0)).min_w_0();

        if let Some(provider_pill) = self.render_provider_selector(cx) {
            left_toolbar = left_toolbar.child(provider_pill);
        }

        if let Some(opt) = model_opt
            && let Some(pill) =
                self.render_config_select(opt, ActiveDropdown::Model, SelectAlign::Left, None, cx)
        {
            left_toolbar = left_toolbar.child(pill);
        }

        if let Some(opt) = effort_opt
            && let Some(pill) =
                self.render_config_select(opt, ActiveDropdown::Effort, SelectAlign::Left, None, cx)
        {
            left_toolbar = left_toolbar.child(pill);
        }

        let mut right_toolbar = div().flex().items_center().gap(px(8.0)).flex_shrink_0();

        if let Some(opt) = mode_opt
            && let Some(pill) = self.render_config_select(
                opt,
                ActiveDropdown::Mode,
                SelectAlign::Right,
                Some(IconName::Shield),
                cx,
            )
        {
            right_toolbar = right_toolbar.child(pill);
        }

        if let Some(usage) = self.session.usage
            && usage.window_tokens > 0
        {
            let ratio = (usage.used_tokens as f32 / usage.window_tokens as f32).clamp(0.0, 1.0);
            let percent = (ratio * 100.0).round() as u32;

            let tip = tr!(
                cx,
                "composer.context_usage",
                used = format_token_count(usage.used_tokens),
                window = format_token_count(usage.window_tokens),
                percent = percent
            );

            right_toolbar = right_toolbar.child(
                div()
                    .id("composer-context-usage")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.0))
                    .tooltip(tooltip_text(tip))
                    .child(ContextUsageRing::new(ratio).size(18.0)),
            );
        }

        let action_btn = if running && !has_text {
            let stop_hover = theme.bg_control_active;

            div()
                .id("composer-stop-btn")
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .rounded_full()
                .bg(theme.bg_control_hover)
                .cursor_pointer()
                .hover(move |s| s.bg(stop_hover))
                .tooltip(tooltip_text(tr!(cx, "composer.stop")))
                .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                    cx.emit(ComposerEvent::CancelTurn);
                }))
                .child(
                    Icon::new(IconName::Square)
                        .size(px(12.0))
                        .color(theme.fg_primary),
                )
        } else {
            let accent_hover = theme.accent_hover;

            let tip = if running {
                tr!(cx, "composer.queue_send")
            } else {
                tr!(cx, "composer.send")
            };

            let mut send_btn = div()
                .id("composer-send-btn")
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .rounded_full()
                .bg(theme.accent)
                .tooltip(tooltip_text(tip))
                .child(
                    Icon::new(IconName::ArrowUp)
                        .size(px(15.0))
                        .color(theme.accent_fg),
                );

            if has_text {
                send_btn = send_btn
                    .cursor_pointer()
                    .hover(move |s| s.bg(accent_hover))
                    .on_click(cx.listener(|this, _event: &ClickEvent, window, cx| {
                        this.submit_current(window, cx);
                    }));
            } else {
                send_btn = send_btn.opacity(0.35);
            }

            send_btn
        };

        right_toolbar = right_toolbar.child(action_btn);

        let card = div()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(20.0))
            .border_1()
            .border_color(border_color)
            .bg(surface)
            .shadow(theme.shadow_card.clone())
            .child(self.input.clone())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .min_h(px(36.0))
                    .px(px(10.0))
                    .pb(px(8.0))
                    .child(left_toolbar)
                    .child(right_toolbar),
            );

        let mut column = div().flex().flex_col().w_full().mx_auto();

        match self.prefs.chat_width {
            ChatWidthPreference::Comfortable => {
                column = column.max_w(px(CHAT_WIDTH_COMFORTABLE_PX as f32));
            }
            ChatWidthPreference::Wide => {
                column = column.max_w(px(CHAT_WIDTH_WIDE_PX as f32));
            }
            ChatWidthPreference::Full => {}
        }

        if let Some(prompt_card) = self.render_active_prompt_card(cx) {
            column = column.child(prompt_card);
        }

        if let Some(plan_bar) = render_plan_bar(
            &self.session.plan,
            self.plan_expanded,
            {
                let entity = cx.entity().clone();

                Rc::new(move |_window, cx| {
                    entity.update(cx, |this, cx| {
                        this.toggle_plan_expanded(cx);
                    });
                })
            },
            cx,
        ) {
            column = column.child(plan_bar);
        }

        if let Some(error_msg) = &self.session.last_error
            && !error_msg.trim().is_empty()
        {
            column = column.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .mb(px(8.0))
                    .px(px(12.0))
                    .py(px(7.0))
                    .rounded(px(10.0))
                    .bg(theme.danger_soft)
                    .text_size(px(12.0))
                    .text_color(theme.danger)
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .size(px(13.0))
                            .color(theme.danger),
                    )
                    .child(div().flex_1().min_w_0().child(error_msg.clone())),
            );
        }

        if let Some(queued_panel) = self.render_queued_panel(cx) {
            column = column.child(queued_panel);
        }

        div()
            .w_full()
            .px(px(24.0))
            .pt(px(6.0))
            .child(column.child(card))
    }
}

fn map_submit_shortcut(shortcut: SendShortcut) -> SubmitShortcut {
    match shortcut {
        SendShortcut::Enter => SubmitShortcut::Enter,
        SendShortcut::ModEnter => SubmitShortcut::CmdEnter,
    }
}

fn composer_placeholder(shortcut: SendShortcut, cx: &App) -> SharedString {
    match shortcut {
        SendShortcut::Enter => tr!(cx, "composer.placeholder_enter"),
        SendShortcut::ModEnter => {
            let label = send_shortcut_label(SendShortcut::ModEnter, cx);

            tr!(cx, "composer.placeholder_cmd_enter", shortcut = label)
        }
    }
}

fn dropdown_state(
    presence: &AnimatedPresence<ActiveDropdown>,
    target: ActiveDropdown,
) -> (bool, bool) {
    match presence.current() {
        Some((active, open)) if *active == target => (true, open),
        _ => (false, false),
    }
}

fn find_config_option<'a>(
    options: &'a [ChatConfigOption],
    categories: &[&str],
    id_keywords: &[&str],
) -> Option<&'a ChatConfigOption> {
    options
        .iter()
        .find(|opt| {
            opt.category
                .as_deref()
                .is_some_and(|cat| categories.iter().any(|c| cat.eq_ignore_ascii_case(c)))
        })
        .or_else(|| {
            options.iter().find(|opt| {
                let lower = opt.id.to_ascii_lowercase();

                id_keywords.iter().any(|kw| lower.contains(kw))
            })
        })
}

fn compute_composer_height(
    textarea_height: Pixels,
    session: &ComposerSessionState,
    plan_expanded: bool,
) -> Pixels {
    // 6px top padding + 2px card borders + 44px bottom toolbar (36px min-h + 8px bottom pad).
    let mut height = 52.0 + f32::from(textarea_height);

    height += estimate_prompt_stack_height(
        &session.pending_permissions,
        &session.pending_questions,
        &session.pending_url_elicitations,
        &session.plan,
        plan_expanded,
    );

    if session
        .last_error
        .as_deref()
        .is_some_and(|msg| !msg.trim().is_empty())
    {
        height += 42.0;
    }

    if !session.queued_prompts.is_empty() {
        let rows = session.queued_prompts.len().min(6) as f32;

        height += 50.0 + rows * 32.0;
    }

    px(height.ceil())
}

fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}
