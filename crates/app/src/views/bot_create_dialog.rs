//! Independent GPUI modal dialog entity for creating or editing a persistent Bot.

use gpui::{
    AppContext, Context, Entity, Focusable, IntoElement, ParentElement, Render, SharedString,
    Styled, Subscription, Window, div, px,
};
use nmd_base::FieldPatch;
use nmd_base::id::{BotId, ProviderId};
use nmd_bot::CreateBotInput;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::BotRecordPatch;
use nmd_ui::{
    ActiveTheme, Button, Disableable, IconName, ModalDialog, Select, SelectAlign, SelectOption,
    TextAreaView, TextInputEvent, TextInputView, Theme, ToastTone,
};

use super::settings_helpers::OverlayToastExt;
use super::shell_overlays::ShellOverlayState;
use crate::app_state::AppState;

pub(crate) struct BotFormDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    editing_bot_id: Option<BotId>,
    name_input: Entity<TextInputView>,
    emoji_input: Entity<TextInputView>,
    model_input: Entity<TextInputView>,
    specialty_input: Entity<TextAreaView>,
    selected_provider_id: Option<ProviderId>,
    provider_select_open: bool,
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
                        this.overlays
                            .update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
                    }
                    TextInputEvent::Changed(_) => {}
                })
            });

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
            provider_select_open: false,
            submitting: false,
            open: false,
            _subscriptions: vec![name_sub, emoji_sub, model_sub, theme_sub, locale_sub],
        }
    }

    pub(crate) fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;

            if !open {
                self.provider_select_open = false;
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
        self.provider_select_open = false;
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
            let msg = tr!(cx, "bot.provider_required");

            self.overlays.toast_err(msg, None, cx);

            return;
        };

        let emoji_raw = self.emoji_input.read(cx).text().trim().to_string();
        let emoji = (!emoji_raw.is_empty()).then_some(emoji_raw);

        let model_raw = self.model_input.read(cx).text().trim().to_string();
        let model = (!model_raw.is_empty()).then_some(model_raw);

        let specialty_raw = self.specialty_input.read(cx).text().trim().to_string();
        let specialty = (!specialty_raw.is_empty()).then_some(specialty_raw);

        let runtime = self.store.read(cx).runtime().clone();
        let provider_cfg = self.store.read(cx).provider_by_id(&provider_id).cloned();

        self.submitting = true;
        self.provider_select_open = false;

        cx.notify();

        if let Some(bot_id) = self.editing_bot_id.clone() {
            let patch = BotRecordPatch {
                name: Some(name),
                provider_id: Some(provider_id),
                model_override: FieldPatch::from_option(model),
                avatar_emoji: FieldPatch::from_option(emoji),
                ..BotRecordPatch::default()
            };

            let update_fut = runtime.update_bot(bot_id, patch, cx);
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

                            overlays.push_toast(
                                ToastTone::Success,
                                tr!(cx, "bot.updated_toast"),
                                Some(SharedString::from(summary.bot.name)),
                                cx,
                            );
                        });
                    }
                    Err(err) => {
                        let _ = overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "bot.save_failed"),
                                Some(SharedString::from(err.to_string())),
                                cx,
                            );
                        });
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

                            overlays.push_toast(
                                ToastTone::Success,
                                tr!(cx, "bot.created_toast"),
                                Some(SharedString::from(bot_name)),
                                cx,
                            );
                        });
                    }
                    Err(err) => {
                        let _ = overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "bot.save_failed"),
                                Some(SharedString::from(err.to_string())),
                                cx,
                            );
                        });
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
        let this_open = cx.entity().clone();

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

        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(cx.theme().fg_secondary)
                                    .child(tr!(cx, "bot.name_label")),
                            )
                            .child(self.name_input.clone()),
                    )
                    .child(
                        div()
                            .w(px(110.0))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(cx.theme().fg_secondary)
                                    .child(tr!(cx, "bot.emoji_label")),
                            )
                            .child(self.emoji_input.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(cx.theme().fg_secondary)
                            .child(tr!(cx, "bot.provider_label")),
                    )
                    .child(
                        Select::new(
                            "bot-form-provider-select",
                            select_options,
                            selected_idx,
                            self.provider_select_open,
                        )
                        .align(SelectAlign::Left)
                        .min_width(px(260.0))
                        .on_open_change(move |&open, _window, cx| {
                            this_open.update(cx, |this, cx| {
                                if this.provider_select_open != open {
                                    this.provider_select_open = open;

                                    cx.notify();
                                }
                            });
                        })
                        .on_select(move |&idx, _window, cx| {
                            if let Some(pid) = provider_ids.get(idx).cloned() {
                                this_select.update(cx, |this, cx| {
                                    this.selected_provider_id = Some(pid);
                                    this.provider_select_open = false;

                                    cx.notify();
                                });
                            }
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(cx.theme().fg_secondary)
                            .child(tr!(cx, "bot.model_label")),
                    )
                    .child(self.model_input.clone()),
            );

        if !is_editing {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(cx.theme().fg_secondary)
                            .child(tr!(cx, "bot.specialty_label")),
                    )
                    .child(self.specialty_input.clone()),
            );
        }

        ModalDialog::new("bot-form-modal")
            .open(self.open)
            .width(px(500.0))
            .title(title)
            .subtitle(subtitle)
            .body(body)
            .footer(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("bot-form-cancel", tr!(cx, "common.cancel"))
                            .secondary()
                            .disabled(self.submitting)
                            .on_click(move |_event, _window, cx| {
                                overlays_cancel.update(cx, |overlays, cx| {
                                    overlays.dismiss_dialogs(cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("bot-form-confirm", confirm_label)
                            .primary()
                            .icon(IconName::Bot)
                            .disabled(self.submitting)
                            .on_click(move |_event, window, cx| {
                                this_submit.update(cx, |this, cx| {
                                    this.submit(window, cx);
                                });
                            }),
                    ),
            )
            .on_close(move |_window, cx| {
                overlays_close.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);
                });
            })
    }
}
