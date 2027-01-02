//! Independent GPUI modal dialog entity for creating or editing a persistent Bot,
//! featuring composer-aligned Model & Reasoning Effort dropdown selectors.

use gpui::{
    AppContext, Context, Entity, Focusable, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use gpui_tokio::Tokio;
use nmd_app_core::{ToastMessage, ToastSpec};
use nmd_base::FieldUpdate;
use nmd_base::id::{BotId, DeviceId, ProviderId};
use nmd_bot::CreateBotInput;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::BotUpdate;
use nmd_remote_core::protocol::RemoteProviderSummary;
use nmd_ui::{
    AsyncWeakEntity, Button, Disableable, FormField, IconName, ModalDialog, ModalFooter,
    OVERLAY_PRIORITY_DIALOG_SELECT, Select, SelectAlign, SelectOption, StyledExt, TextAreaView,
    TextInputEvent, TextInputView, Theme, dismiss_active_select, h_stack, v_stack,
};

use crate::app_runtime::{RemoteBotCreateParams, RemoteBotUpdateParams};
use crate::app_state::AppState;
use crate::views::app_actions::{emit_err_toast_async, emit_toast, emit_toast_async};
use crate::views::bot_panel::model_options::{
    BotModelOptionsCache, defer_ensure_bot_provider_models_loaded,
    ensure_bot_provider_models_loaded, reconcile_thought_override_for_target,
    render_bot_model_select, render_bot_thought_select,
};
use crate::views::bot_panel::selectable_bot_providers_for_target;
use crate::views::shell_overlays::{OverlayToastExt, ShellOverlayState};
use crate::views::view_helpers::open_remote_bot_home_chat;
use crate::views::workspace_view::chat_session_host::resolve_chat_provider;

pub(crate) struct BotFormDialog {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    target_host_id: Option<DeviceId>,
    editing_bot_id: Option<BotId>,
    name_input: Entity<TextInputView>,
    emoji_input: Entity<TextInputView>,
    specialty_input: Entity<TextAreaView>,
    selected_provider_id: Option<ProviderId>,
    model_override: Option<String>,
    thought_level_override: Option<String>,
    model_options_cache: BotModelOptionsCache,
    last_providers_revision: u64,
    last_health_refreshing_revision: u64,
    last_remote_peers_revision: u64,
    last_remote_hosts_sig: Vec<(DeviceId, String, Vec<RemoteProviderSummary>)>,
    locale_dirty: bool,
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
        let (last_providers_revision, health_store, remote_peers) = {
            let s = store.read(cx);
            (
                s.providers_revision(),
                s.provider_health_store().clone(),
                s.remote_peers_store().clone(),
            )
        };

        let last_health_refreshing_revision = health_store.read(cx).refreshing_revision();
        let last_remote_peers_revision = remote_peers.read(cx).revision();

        let name_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.name_placeholder")));
        let emoji_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.emoji_placeholder")));
        let specialty_input =
            cx.new(|cx| TextAreaView::new(cx).placeholder(tr!(cx, "bot.specialty_placeholder")));

        let [name_sub, emoji_sub] = [&name_input, &emoji_input].map(|inp| {
            cx.subscribe_in(inp, window, |this, _input, event, window, cx| match event {
                TextInputEvent::Submit(_) => this.submit(window, cx),
                TextInputEvent::Escape => {
                    if !dismiss_active_select(cx) {
                        AsyncWeakEntity::new(this.overlays.downgrade())
                            .defer_update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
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
                    AsyncWeakEntity::new(this.overlays.downgrade())
                        .defer_update(cx, |overlays, cx| overlays.dismiss_dialogs(cx));
                }
            },
        );

        let store_sub = cx.observe(&store, |this, store, cx| {
            let rev = store.read(cx).providers_revision();

            if rev == this.last_providers_revision {
                return;
            }

            this.last_providers_revision = rev;

            if this.open {
                cx.notify();
            }
        });

        let health_sub = cx.observe(&health_store, |this, health, cx| {
            let rev = health.read(cx).refreshing_revision();

            if rev == this.last_health_refreshing_revision {
                return;
            }

            this.last_health_refreshing_revision = rev;

            if this.open {
                cx.notify();
            }
        });

        let remote_peers_sub = cx.observe(&remote_peers, |this, rp, cx| {
            let rev = rp.read(cx).revision();

            if rev == this.last_remote_peers_revision {
                return;
            }

            this.last_remote_peers_revision = rev;

            if !this.open {
                return;
            }

            let next_sig: Vec<(DeviceId, String, Vec<RemoteProviderSummary>)> = rp
                .read(cx)
                .snapshot()
                .peers
                .iter()
                .filter(|p| p.connection_state.is_online() && p.bots_enabled)
                .map(|p| (p.host_id.clone(), p.host_name.clone(), p.providers.clone()))
                .collect();

            if this.last_remote_hosts_sig != next_sig {
                this.last_remote_hosts_sig = next_sig;
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.open {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            if this.open {
                this.sync_localized_placeholders(cx);
                cx.notify();
            } else {
                this.locale_dirty = true;
            }
        });

        Self {
            store,
            overlays,
            target_host_id: None,
            editing_bot_id: None,
            name_input,
            emoji_input,
            specialty_input,
            selected_provider_id: None,
            model_override: None,
            thought_level_override: None,
            model_options_cache: BotModelOptionsCache::default(),
            last_providers_revision,
            last_health_refreshing_revision,
            last_remote_peers_revision,
            last_remote_hosts_sig: Vec::new(),
            locale_dirty: false,
            submitting: false,
            open: false,
            _subscriptions: vec![
                name_sub,
                emoji_sub,
                specialty_sub,
                store_sub,
                health_sub,
                remote_peers_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    fn sync_localized_placeholders(&mut self, cx: &mut Context<Self>) {
        let name_ph = tr!(cx, "bot.name_placeholder");
        let emoji_ph = tr!(cx, "bot.emoji_placeholder");
        let specialty_ph = tr!(cx, "bot.specialty_placeholder");
        self.name_input
            .update(cx, |i, cx| i.set_placeholder(name_ph, cx));
        self.emoji_input
            .update(cx, |i, cx| i.set_placeholder(emoji_ph, cx));
        self.specialty_input
            .update(cx, |i, cx| i.set_placeholder(specialty_ph, cx));
        self.locale_dirty = false;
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

    pub(crate) fn open_for_bot_target(
        &mut self,
        host_id: Option<DeviceId>,
        bot_id: Option<BotId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open = true;
        self.submitting = false;
        dismiss_active_select(cx);
        self.editing_bot_id = bot_id.clone();

        let effective_host = if let Some(hid) = host_id {
            Some(hid)
        } else if bot_id.is_none() && !self.store.read(cx).bots_enabled() {
            self.store
                .read(cx)
                .remote_peers_store()
                .read(cx)
                .snapshot()
                .peers
                .iter()
                .find(|p| p.connection_state.is_online() && p.bots_enabled)
                .map(|p| p.host_id.clone())
        } else {
            None
        };

        self.target_host_id = effective_host.clone();

        self.last_remote_hosts_sig = self
            .store
            .read(cx)
            .remote_peers_store()
            .read(cx)
            .snapshot()
            .peers
            .iter()
            .filter(|p| p.connection_state.is_online() && p.bots_enabled)
            .map(|p| (p.host_id.clone(), p.host_name.clone(), p.providers.clone()))
            .collect();

        let (name, emoji, model, thought, provider_id) = if let Some(ref hid) = effective_host {
            let rp_store = self.store.read(cx).remote_peers_store().clone();
            let rp = rp_store.read(cx);

            if let Some(id) = bot_id.as_ref()
                && let Some(summary) = rp.remote_bot(hid, id)
            {
                (
                    summary.name.clone(),
                    summary.avatar_emoji.clone().unwrap_or_default(),
                    summary
                        .model_override
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    summary
                        .thought_level_override
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    Some(summary.provider_id.clone()),
                )
            } else {
                let default_provider = rp.peer(hid).and_then(|peer| {
                    peer.providers
                        .iter()
                        .find(|p| p.enabled)
                        .or_else(|| peer.providers.first())
                        .map(|p| p.id.clone())
                });

                (String::new(), String::new(), None, None, default_provider)
            }
        } else {
            let store = self.store.read(cx);

            if let Some(id) = bot_id.as_ref()
                && let Some(summary) = store.bot_summary(id)
            {
                (
                    summary.bot.name.clone(),
                    summary.bot.avatar_emoji.clone().unwrap_or_default(),
                    summary
                        .bot
                        .model_override
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    summary
                        .bot
                        .thought_level_override
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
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

                (String::new(), String::new(), None, None, default_provider)
            }
        };

        if self.locale_dirty {
            self.sync_localized_placeholders(cx);
        }

        self.selected_provider_id = provider_id.clone();
        self.model_override = model;
        self.thought_level_override = thought;
        self.name_input
            .update(cx, |input, cx| input.set_text(name, window, cx));
        self.emoji_input
            .update(cx, |input, cx| input.set_text(emoji, window, cx));
        self.specialty_input
            .update(cx, |input, cx| input.set_text("", window, cx));

        if effective_host.is_none()
            && let Some(pid) = provider_id
        {
            defer_ensure_bot_provider_models_loaded(&self.store, pid, cx);
        }

        let handle = self.name_input.focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn available_providers(&self, cx: &Context<Self>) -> Vec<(ProviderId, String)> {
        selectable_bot_providers_for_target(self.store.read(cx), self.target_host_id.as_ref(), cx)
    }

    fn available_hosts(&self, cx: &Context<Self>) -> Vec<(Option<DeviceId>, String)> {
        let mut hosts = Vec::new();

        if self.store.read(cx).bots_enabled() {
            hosts.push((None, tr!(cx, "bot.host_local").to_string()));
        }

        let rp_store = self.store.read(cx).remote_peers_store().clone();

        for peer in &rp_store.read(cx).snapshot().peers {
            if peer.connection_state.is_online() && peer.bots_enabled {
                hosts.push((Some(peer.host_id.clone()), peer.host_name.clone()));
            }
        }

        hosts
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

        let model = self
            .model_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let thought = reconcile_thought_override_for_target(
            self.store.read(cx),
            self.target_host_id.as_ref(),
            Some(&provider_id),
            model.as_deref(),
            self.thought_level_override.as_deref(),
            cx,
        );

        let specialty_raw = self.specialty_input.read(cx).text().trim().to_string();
        let specialty = (!specialty_raw.is_empty()).then_some(specialty_raw);

        if let Some(host_id) = self.target_host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            self.submitting = true;
            dismiss_active_select(cx);
            cx.notify();

            let overlays = self.overlays.downgrade();

            if let Some(bot_id) = self.editing_bot_id.clone() {
                let params = RemoteBotUpdateParams {
                    bot_id,
                    name: Some(name),
                    paused: None,
                    provider_id: Some(provider_id),
                    model_override: Some(model.unwrap_or_default()),
                    thought_level_override: Some(thought.unwrap_or_default()),
                    permission_mode: None,
                    avatar_emoji: Some(emoji.unwrap_or_default()),
                    avatar_color: None,
                };

                let task =
                    Tokio::spawn(cx, async move { manager.update_bot(host_id, params).await });

                cx.spawn(async move |this, cx| {
                    let res = task.await;
                    let _ = this.update(cx, |this, cx| {
                        this.submitting = false;
                        cx.notify();
                    });

                    match res {
                        Ok(Ok(summary)) => {
                            let _ = overlays.update(cx, |overlays, cx| {
                                overlays.dismiss_dialogs(cx);
                            });
                            let mut spec = ToastSpec::ok(ToastMessage::BotUpdated);
                            spec.detail = Some(summary.name);
                            emit_toast_async(&overlays, spec, cx);
                        }
                        Ok(Err(err)) => {
                            emit_err_toast_async(&overlays, ToastMessage::BotSaveFailed, err, cx);
                        }
                        Err(err) => {
                            emit_err_toast_async(&overlays, ToastMessage::BotSaveFailed, err, cx);
                        }
                    }
                })
                .detach();
            } else {
                let store = self.store.clone();
                let overlays_strong = self.overlays.clone();
                let host_for_open = host_id.clone();

                let params = RemoteBotCreateParams {
                    name,
                    provider_id,
                    description: specialty,
                    model_override: model,
                    thought_level_override: thought,
                    permission_mode: None,
                    avatar_emoji: emoji,
                    avatar_color: None,
                };

                let task =
                    Tokio::spawn(cx, async move { manager.create_bot(host_id, params).await });

                cx.spawn(async move |this, cx| {
                    let res = task.await;
                    let _ = this.update(cx, |this, cx| {
                        this.submitting = false;
                        cx.notify();
                    });

                    match res {
                        Ok(Ok(summary)) => {
                            let bot_name = summary.name.clone();
                            let bot_id = summary.bot_id.clone();

                            cx.update(|cx| {
                                overlays_strong.update(cx, |overlays, cx| {
                                    overlays.dismiss_dialogs(cx);
                                });

                                open_remote_bot_home_chat(
                                    &store,
                                    &overlays_strong,
                                    host_for_open,
                                    bot_id,
                                    true,
                                    cx,
                                );
                            });

                            let mut spec = ToastSpec::ok(ToastMessage::BotCreated);
                            spec.detail = Some(bot_name);
                            emit_toast_async(&overlays, spec, cx);
                        }
                        Ok(Err(err)) => {
                            emit_err_toast_async(&overlays, ToastMessage::BotSaveFailed, err, cx);
                        }
                        Err(err) => {
                            emit_err_toast_async(&overlays, ToastMessage::BotSaveFailed, err, cx);
                        }
                    }
                })
                .detach();
            }

            return;
        }

        let (runtime, provider_cfg) = resolve_chat_provider(&self.store, &provider_id, cx);
        self.submitting = true;
        dismiss_active_select(cx);
        cx.notify();

        if let Some(bot_id) = self.editing_bot_id.clone() {
            let patch = BotUpdate {
                name: Some(name),
                provider_id: Some(provider_id),
                model_override: FieldUpdate::from_option(model),
                thought_level_override: FieldUpdate::from_option(thought),
                avatar_emoji: FieldUpdate::from_option(emoji),
                ..BotUpdate::default()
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
                thought_level_override: thought,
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
        let this_host = cx.entity().clone();
        let this_model = cx.entity().clone();
        let this_thought = cx.entity().clone();
        let store_for_provider = self.store.clone();

        let hosts = if !is_editing {
            self.available_hosts(cx)
        } else {
            Vec::new()
        };

        let show_host_selector = !is_editing && hosts.iter().any(|(hid, _)| hid.is_some());

        let providers = self.available_providers(cx);

        let selected_idx = self
            .selected_provider_id
            .as_ref()
            .and_then(|id| providers.iter().position(|(pid, _)| pid == id))
            .unwrap_or(0);

        let effective_provider_id = self
            .selected_provider_id
            .clone()
            .filter(|id| providers.iter().any(|(pid, _)| pid == id))
            .or_else(|| providers.first().map(|(id, _)| id.clone()));

        let select_options: Vec<SelectOption> = providers
            .iter()
            .map(|(_, label)| SelectOption::new(label.clone()).leading_icon(IconName::Cpu))
            .collect();
        let provider_ids: Vec<ProviderId> = providers.iter().map(|(id, _)| id.clone()).collect();

        let resolved = self.model_options_cache.get_or_resolve_for_target(
            self.store.read(cx),
            self.target_host_id.as_ref(),
            effective_provider_id.as_ref(),
            self.model_override.as_deref(),
            self.thought_level_override.as_deref(),
            cx,
        );

        let provider_for_model_cb = effective_provider_id.clone();

        let model_select = render_bot_model_select(
            "bot-form-model-select",
            resolved,
            self.model_override.as_deref(),
            false,
            Some(px(260.0)),
            cx,
            move |next_model, _window, cx| {
                let pid = provider_for_model_cb.clone();

                this_model.update(cx, |this, cx| {
                    let next_thought = reconcile_thought_override_for_target(
                        this.store.read(cx),
                        this.target_host_id.as_ref(),
                        pid.as_ref(),
                        next_model.as_deref(),
                        this.thought_level_override.as_deref(),
                        cx,
                    );

                    if this.model_override != next_model
                        || this.thought_level_override != next_thought
                    {
                        this.model_override = next_model;
                        this.thought_level_override = next_thought;
                        cx.notify();
                    }
                });
            },
        );

        let thought_select = render_bot_thought_select(
            "bot-form-thought-select",
            resolved,
            self.thought_level_override.as_deref(),
            false,
            Some(px(200.0)),
            cx,
            move |next_thought, _window, cx| {
                this_thought.update(cx, |this, cx| {
                    if this.thought_level_override != next_thought {
                        this.thought_level_override = next_thought;
                        cx.notify();
                    }
                });
            },
        );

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

        let mut body = v_stack(12.0);

        if show_host_selector {
            let host_idx = hosts
                .iter()
                .position(|(hid, _)| hid == &self.target_host_id)
                .unwrap_or(0);

            let host_options: Vec<SelectOption> = hosts
                .iter()
                .map(|(hid, label)| {
                    SelectOption::new(label.clone()).leading_icon(if hid.is_some() {
                        IconName::Cloud
                    } else {
                        IconName::Monitor
                    })
                })
                .collect();

            let host_ids: Vec<Option<DeviceId>> = hosts.into_iter().map(|(hid, _)| hid).collect();

            body = body.child(FormField::new(
                tr!(cx, "bot.host_label"),
                Select::auto("bot-form-host-select", host_options, host_idx)
                    .align(SelectAlign::Left)
                    .min_width(px(260.0))
                    .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
                    .on_select(move |&idx, _window, cx| {
                        if let Some(next_host) = host_ids.get(idx).cloned() {
                            this_host.update(cx, |this, cx| {
                                if this.target_host_id != next_host {
                                    this.target_host_id = next_host;
                                    let next_providers = this.available_providers(cx);
                                    this.selected_provider_id =
                                        next_providers.first().map(|(pid, _)| pid.clone());
                                    this.model_override = None;
                                    this.thought_level_override = None;

                                    if this.target_host_id.is_none()
                                        && let Some(pid) = this.selected_provider_id.clone()
                                    {
                                        defer_ensure_bot_provider_models_loaded(
                                            &this.store,
                                            pid,
                                            cx,
                                        );
                                    }

                                    cx.notify();
                                }
                            });
                        }
                    }),
            ));
        }

        body = body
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
                            let mut load_local_models = false;

                            this_select.update(cx, |this, cx| {
                                if this.selected_provider_id.as_ref() != Some(&pid) {
                                    this.selected_provider_id = Some(pid.clone());
                                    this.model_override = None;
                                    this.thought_level_override = None;
                                    load_local_models = this.target_host_id.is_none();
                                    cx.notify();
                                }
                            });

                            if load_local_models {
                                ensure_bot_provider_models_loaded(&store_for_provider, &pid, cx);
                            }
                        }
                    }),
            ));

        body = body.child(FormField::new(tr!(cx, "bot.model_label"), model_select));

        if let Some(thought_el) = thought_select {
            body = body.child(FormField::new(tr!(cx, "bot.thought_label"), thought_el));
        }

        if !is_editing {
            body = body.child(FormField::new(
                tr!(cx, "bot.specialty_label"),
                self.specialty_input.clone(),
            ));
        }

        ModalDialog::new("bot-form-modal")
            .open(self.open)
            .width(px(520.0))
            .title(title)
            .subtitle(subtitle)
            .scrollable_body()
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
