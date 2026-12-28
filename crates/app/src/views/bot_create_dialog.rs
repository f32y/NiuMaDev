//! Independent GPUI modal dialog entity for creating or editing a persistent Bot.

use gpui::{
    AppContext, Context, Entity, Focusable, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use nmd_app_core::{ToastMessage, ToastSpec};
use nmd_base::FieldPatch;
use nmd_base::id::{BotId, ProviderId};
use nmd_bot::CreateBotInput;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::BotRecordPatch;
use nmd_ui::{
    Button, Disableable, FormField, IconName, ModalDialog, ModalFooter,
    OVERLAY_PRIORITY_DIALOG_SELECT, Select, SelectAlign, SelectOption, StyledExt, TextAreaView,
    TextInputEvent, TextInputView, Theme, dismiss_active_select, h_stack, v_stack,
};

use crate::app_state::AppState;
use crate::views::app_actions::{emit_err_toast_async, emit_toast, emit_toast_async};
use crate::views::shell_overlays::{OverlayToastExt, ShellOverlayState};
use crate::views::workspace_view::chat_session_host::resolve_chat_provider;

pub(crate) struct BotFormDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    editing_bot_id: Option<BotId>,
    name_input: Entity<TextInputView>,
    emoji_input: Entity<TextInputView>,
    model_input: Entity<TextInputView>,
    specialty_input: Entity<TextAreaView>,
    selected_provider_id: Option<ProviderId>,
    submitting: bool,
    open: bool,
    _subscriptions: Vec<Subscription>,
}

impl BotFormDialog {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.name_placeholder")));
        let emoji_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.emoji_placeholder")));
        let model_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.model_placeholder")));
        let specialty_input =
            cx.new(|cx| TextAreaView::new(cx).placeholder(tr!(cx, "bot.specialty_placeholder")));

        let [name_sub, emoji_sub, model_sub] =
            [&name_input, &emoji_input, &model_input].map(|inp| {
                cx.subscribe_in(inp, window, |this, _input, event, window, cx| match event {
                    TextInputEvent::Submit(_) => this.submit(window, cx),
                    TextInputEvent::Escape => {
                        if !dismiss_active_select(cx) {
                            this.overlays
                                .update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
                        }
                    }
                    TextInputEvent::Changed(_) => {}
                })
            });

        let specialty_sub = cx.subscribe_in(
            &specialty_input,
            window,
            |this, _input, event: &TextInputEvent, _window, cx| {
                if matches!(event, TextInputEvent::Escape) && !dismiss_active_select(cx) {
                    this.overlays
                        .update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
                }
            },
        );

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.open {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            let name_ph = tr!(cx, "bot.name_placeholder");
            let emoji_ph = tr!(cx, "bot.emoji_placeholder");
            let model_ph = tr!(cx, "bot.model_placeholder");
            let specialty_ph = tr!(cx, "bot.specialty_placeholder");
            this.name_input
                .update(cx, |i, cx| i.set_placeholder(name_ph, cx));
            this.emoji_input
                .update(cx, |i, cx| i.set_placeholder(emoji_ph, cx));
            this.model_input
                .update(cx, |i, cx| i.set_placeholder(model_ph, cx));
            this.specialty_input
                .update(cx, |i, cx| i.set_placeholder(specialty_ph, cx));

            if this.open {
                cx.notify();
            }
        });

        Self {
            store,
            overlays,
            editing_bot_id: None,
            name_input,
            emoji_input,
            model_input,
            specialty_input,
            selected_provider_id: None,
            submitting: false,
            open: false,
            _subscriptions: vec![
                name_sub,
                emoji_sub,
                model_sub,
                specialty_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    pub(crate) fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            if !open {
                dismiss_active_select(cx);
            }
            cx.notify();
        }
    }

    pub(crate) fn open_for_bot(
        &mut self,
        bot_id: Option<BotId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open = true;
        self.submitting = false;
        dismiss_active_select(cx);
        self.editing_bot_id = bot_id.clone();

        let (name, emoji, model, provider_id) = {
            let store = self.store.read(cx);

            if let Some(id) = bot_id.as_ref()
                && let Some(summary) = store.bot_summary(id)
            {
                (
                    summary.bot.name.clone(),
                    summary.bot.avatar_emoji.clone().unwrap_or_default(),
                    summary.bot.model_override.clone().unwrap_or_default(),
                    Some(summary.bot.provider_id.clone()),
                )
            } else {
                let default_provider = store
                    .default_provider()
                    .map(|provider| provider.id.clone())
                    .or_else(|| {
                        store
                            .providers()
                            .first()
                            .map(|provider| provider.id.clone())
                    });

                (
                    String::new(),
                    String::new(),
                    String::new(),
                    default_provider,
                )
            }
        };

        self.selected_provider_id = provider_id;
        self.name_input
            .update(cx, |input, cx| input.set_text(name, window, cx));
        self.emoji_input
            .update(cx, |input, cx| input.set_text(emoji, window, cx));
        self.model_input
            .update(cx, |input, cx| input.set_text(model, window, cx));
        self.specialty_input
            .update(cx, |input, cx| input.set_text("", window, cx));
        let handle = self.name_input.focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn available_providers(&self, cx: &Context<Self>) -> Vec<(ProviderId, String)> {
        let store = self.store.read(cx);

        let mut list: Vec<(ProviderId, String)> = store
            .providers()
            .iter()
            .filter(|provider| provider.enabled)
            .map(|provider| (provider.id.clone(), provider.name.clone()))
            .collect();

        if list.is_empty() {
            list = store
                .providers()
                .iter()
                .map(|provider| (provider.id.clone(), provider.name.clone()))
                .collect();
        }

        list
    }

    fn submit(&mut self, _window: &Window, cx: &mut Context<Self>) {
        if self.submitting {
            return;
        }

        let name = self.name_input.read(cx).text().trim().to_string();

        if name.is_empty() {
            let msg = tr!(cx, "bot.name_required");
            self.overlays.toast_err(msg, None, cx);
            return;
        }

        let providers = self.available_providers(cx);

        let provider_id = self
            .selected_provider_id
            .clone()
            .filter(|id| providers.iter().any(|(pid, _)| pid == id))
            .or_else(|| providers.first().map(|(pid, _)| pid.clone()));

        let Some(provider_id) = provider_id else {
            emit_toast(
                &self.overlays,
                ToastSpec::err(ToastMessage::BotProviderRequired, None),
                cx,
            );
            return;
        };

        let emoji_raw = self.emoji_input.read(cx).text().trim().to_string();
        let emoji = (!emoji_raw.is_empty()).then_some(emoji_raw);

        let model_raw = self.model_input.read(cx).text().trim().to_string();
        let model = (!model_raw.is_empty()).then_some(model_raw);

        let specialty_raw = self.specialty_input.read(cx).text().trim().to_string();
        let specialty = (!specialty_raw.is_empty()).then_some(specialty_raw);

        let (runtime, provider_cfg) = resolve_chat_provider(&self.store, &provider_id, cx);
        self.submitting = true;
        dismiss_active_select(cx);
        cx.notify();

        if let Some(bot_id) = self.editing_bot_id.clone() {
            let patch = BotRecordPatch {
                name: Some(name),
                provider_id: Some(provider_id),
                model_override: FieldPatch::from_option(model),
                avatar_emoji: FieldPatch::from_option(emoji),
                ..BotRecordPatch::default()
            };

            let update_fut = runtime.call_bot_service(cx, move |svc| async move {
                svc.update_bot(bot_id, patch).await
            });
            let overlays = self.overlays.downgrade();

            cx.spawn(async move |this, cx| {
                let res = update_fut.await;
                let _ = this.update(cx, |this, cx| {
                    this.submitting = false;
                    cx.notify();
                });

                match res {
                    Ok(summary) => {
                        let _ = overlays.update(cx, |overlays, cx| {
                            overlays.dismiss_dialogs(cx);
                        });
                        let mut spec = ToastSpec::ok(ToastMessage::BotUpdated);
                        spec.detail = Some(summary.bot.name);
                        emit_toast_async(&overlays, spec, cx);
                    }
                    Err(err) => {
                        emit_err_toast_async(&overlays, ToastMessage::BotSaveFailed, err, cx);
                    }
                }
            })
            .detach();
        } else {
            let input = CreateBotInput {
                name,
                description: specialty,
                provider_id,
                model_override: model,
                thought_level_override: None,
                permission_mode: None,
                avatar_emoji: emoji,
                avatar_color: None,
            };
            let create_fut = runtime.create_bot(input, cx);

            let store = self.store.downgrade();
            let overlays = self.overlays.downgrade();

            cx.spawn(async move |this, cx| {
                let res = create_fut.await;
                let _ = this.update(cx, |this, cx| {
                    this.submitting = false;
                    cx.notify();
                });

                match res {
                    Ok((summary, workspace)) => {
                        let bot_name = summary.bot.name.clone();
                        let _ = store.update(cx, |store, cx| {
                            store.upsert_bot_home_workspace(workspace, cx);
                        });

                        if let Some(provider) = provider_cfg {
                            let chat_fut = cx.update(|cx| {
                                runtime.create_bot_chat(
                                    summary.bot.clone(),
                                    provider,
                                    Some(summary.bot.name.clone()),
                                    true,
                                    cx,
                                )
                            });

                            if let Ok(record) = chat_fut.await {
                                let _ = store.update(cx, |store, cx| {
                                    store.upsert_bot_chat_summary(record, true, true, cx);
                                });
                            }
                        }

                        let _ = overlays.update(cx, |overlays, cx| {
                            overlays.dismiss_dialogs(cx);
                        });
                        let mut spec = ToastSpec::ok(ToastMessage::BotCreated);
                        spec.detail = Some(bot_name);
                        emit_toast_async(&overlays, spec, cx);
                    }
                    Err(err) => {
                        emit_err_toast_async(&overlays, ToastMessage::BotSaveFailed, err, cx);
                    }
                }
            })
            .detach();
        }
    }
}

impl Render for BotFormDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_editing = self.editing_bot_id.is_some();
        let overlays_close = self.overlays.clone();
        let overlays_cancel = self.overlays.clone();
        let this_submit = cx.entity().clone();
        let this_select = cx.entity().clone();

        let providers = self.available_providers(cx);

        let selected_idx = self
            .selected_provider_id
            .as_ref()
            .and_then(|id| providers.iter().position(|(pid, _)| pid == id))
            .unwrap_or(0);

        let select_options: Vec<SelectOption> = providers
            .iter()
            .map(|(_, label)| SelectOption::new(label.clone()).leading_icon(IconName::Cpu))
            .collect();
        let provider_ids: Vec<ProviderId> = providers.iter().map(|(id, _)| id.clone()).collect();

        let title = if is_editing {
            tr!(cx, "bot.edit_title")
        } else {
            tr!(cx, "bot.create_title")
        };

        let subtitle = if is_editing {
            tr!(cx, "bot.edit_subtitle")
        } else {
            tr!(cx, "bot.create_subtitle")
        };

        let confirm_label = if is_editing {
            tr!(cx, "bot.save_confirm")
        } else {
            tr!(cx, "bot.create_confirm")
        };

        let mut body = v_stack(12.0)
            .child(
                h_stack(10.0)
                    .child(div().flex_min_w_0().child(FormField::new(
                        tr!(cx, "bot.name_label"),
                        self.name_input.clone(),
                    )))
                    .child(div().w(px(110.0)).child(FormField::new(
                        tr!(cx, "bot.emoji_label"),
                        self.emoji_input.clone(),
                    ))),
            )
            .child(FormField::new(
                tr!(cx, "bot.provider_label"),
                Select::auto("bot-form-provider-select", select_options, selected_idx)
                    .align(SelectAlign::Left)
                    .min_width(px(260.0))
                    .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
                    .on_select(move |&idx, _window, cx| {
                        if let Some(pid) = provider_ids.get(idx).cloned() {
                            this_select.update(cx, |this, cx| {
                                if this.selected_provider_id.as_ref() != Some(&pid) {
                                    this.selected_provider_id = Some(pid);
                                    cx.notify();
                                }
                            });
                        }
                    }),
            ))
            .child(FormField::new(
                tr!(cx, "bot.model_label"),
                self.model_input.clone(),
            ));

        if !is_editing {
            body = body.child(FormField::new(
                tr!(cx, "bot.specialty_label"),
                self.specialty_input.clone(),
            ));
        }

        ModalDialog::new("bot-form-modal")
            .open(self.open)
            .width(px(500.0))
            .title(title)
            .subtitle(subtitle)
            .body(body)
            .footer(ModalFooter::new(
                Button::new("bot-form-cancel", tr!(cx, "common.cancel"))
                    .secondary()
                    .disabled(self.submitting)
                    .on_click(move |_event, _window, cx| {
                        overlays_cancel.update(cx, |overlays, cx| {
                            overlays.dismiss_dialogs(cx);
                        });
                    }),
                Button::new("bot-form-confirm", confirm_label)
                    .primary()
                    .icon(IconName::Bot)
                    .disabled(self.submitting)
                    .on_click(move |_event, window, cx| {
                        this_submit.update(cx, |this, cx| {
                            this.submit(window, cx);
                        });
                    }),
            ))
            .on_escape(|_window, cx| dismiss_active_select(cx))
            .on_close(move |_window, cx| {
                overlays_close.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            })
    }
}
