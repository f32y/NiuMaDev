//! Full-stack `Settings -> Agent -> Providers` management view supporting native multi-profile
//! drivers, 11 ACP presets, live CLI verification, model catalog curation, prompt cache TTL,
//! and encrypted per-provider + global environment variables.

mod detail_view;
mod env_editor;
mod helpers;
mod model_edit_modal;
mod models_section;
mod wizard_modal;

use std::fmt::Display;
use std::sync::Arc;

use gpui::{
    App, AppContext, Context, Entity, IntoElement, Pixels, Render, ScrollHandle, SharedString,
    Subscription, WeakEntity, Window, px,
};
#[cfg(test)]
use gpui::{EntityInputHandler, point};
use nmd_app_core::providers_form::{
    ProviderFormTextFields, apply_text_fields_to_config, apply_text_fields_to_options,
    parse_custom_cache_ttl,
};
use nmd_base::id::ProviderId;
use nmd_chat::provider_ops::build_command_preview_from_parts_with_harness;
use nmd_i18n::tr;
use nmd_protocol::provider::{ModelDiscoverySource, ProviderApiProtocol, ProviderStatusSnapshot};
use nmd_storage::provider::{
    DEFAULT_CUSTOM_CACHE_TTL_MINUTES, PromptCacheTtl, ProviderApiConfig, ProviderConfig,
};
use nmd_ui::{
    Button, MasterDetailLayout, ModalDialog, OVERLAY_PRIORITY_SUBMODAL, TextInputEvent,
    TextInputView, ToastTone, UiSize, dismiss_active_select,
};

use self::env_editor::{EnvDraftList, EnvEditorTarget, GlobalEnvDraft, PasteEnvDialog};
use self::helpers::{ProviderRuntimeInputs, api_key_placeholder, push_provider_error_async};
use self::model_edit_modal::ModelEditDialog;
use self::models_section::ModelsSectionCache;
use self::wizard_modal::AddProviderWizard;
use crate::app_runtime::bridge_tokio;
use crate::app_state::{AppState, ProviderModelNotice};
use crate::views::ShellOverlayState;
use crate::views::settings_dialog::SettingsSection;
use crate::views::settings_helpers::{observe_section_entity_revisions, observe_section_revisions};
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::{pick_single_path, probe_provider_and_warm_models};

const PROVIDERS_SUBMODAL_PRIORITY: usize = OVERLAY_PRIORITY_SUBMODAL;

#[derive(Clone, Debug, PartialEq, Eq)]
enum RailSelection {
    Provider(ProviderId),
    GlobalEnv,
}

struct ProviderDraft {
    base: ProviderConfig,
    inputs: ProviderRuntimeInputs,
    api_key_redacted: bool,
    api_key_revealed: bool,
    cache_minutes_input: Entity<TextInputView>,
    model_search_input: Entity<TextInputView>,
    env: EnvDraftList,
    models_rev: u64,
    preview_rev: u64,
    text_dirty: bool,
    verifying: bool,
    verify_result: Option<ProviderStatusSnapshot>,
    refreshing_models: bool,
    _subs: Vec<Subscription>,
}

enum ProvidersSubmodal {
    AddProvider(Box<AddProviderWizard>),
    EditModel(Box<ModelEditDialog>),
    PasteEnv(PasteEnvDialog),
    ConfirmReset {
        provider_id: ProviderId,
        name: String,
    },
    ConfirmDelete {
        provider_id: ProviderId,
        name: String,
    },
}

struct CommandPreviewCache {
    provider_id: ProviderId,
    draft_preview_rev: u64,
    settings_revision: u64,
    preview_text: SharedString,
}

/// Master-detail Providers settings panel mounted inside `SettingsDialog` under `Agent -> Providers`.
pub(crate) struct ProvidersSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    rail_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    selection: RailSelection,
    provider_draft: Option<ProviderDraft>,
    models_cache: Option<ModelsSectionCache>,
    command_preview_cache: Option<CommandPreviewCache>,
    global_env_draft: GlobalEnvDraft,
    submodal: Option<ProvidersSubmodal>,
    probing_all: bool,
    has_probed_once: bool,
    _subscriptions: Vec<Subscription>,
}

impl ProviderDraft {
    pub(super) fn bump_preview_rev(&mut self) {
        self.preview_rev = self.preview_rev.wrapping_add(1);
    }

    fn text_fields(&self, cx: &App) -> ProviderFormTextFields {
        self.inputs.text_fields(
            self.api_key_redacted,
            self.cache_minutes_input.read(cx).text().to_string(),
            cx,
        )
    }

    pub(super) fn sync_api_key_redaction(
        &mut self,
        redacted: bool,
        clear_value: bool,
        cx: &mut App,
    ) {
        let placeholder = api_key_placeholder(redacted, cx);
        self.api_key_redacted = redacted;
        self.api_key_revealed = false;
        let input = self.inputs.api_key.clone();

        input.update(cx, |view, cx| {
            if clear_value {
                view.set_value("", cx);
            }
            view.set_masked(true, cx);
            view.set_placeholder(placeholder, cx);
        });
    }
}

impl ProvidersSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_provider = store.read(cx).providers().first().cloned();
        let initial_global_env = store.read(cx).global_env().to_vec();

        let selection = initial_provider
            .as_ref()
            .map_or(RailSelection::GlobalEnv, |p| {
                RailSelection::Provider(p.id.clone())
            });

        let mut subscriptions = observe_section_revisions(
            &store,
            &overlays,
            SettingsSection::Providers,
            AppState::settings_revision,
            cx,
            |this, store, cx| {
                this.sync_after_store_change(store, cx);
            },
        );

        let provider_health_store = store.read(cx).provider_health_store().clone();

        subscriptions.push(observe_section_entity_revisions(
            &provider_health_store,
            &overlays,
            SettingsSection::Providers,
            Some(|health| (health.notices_revision(), health.status_revision())),
            cx,
            |_, _, _| {},
        ));

        subscriptions.push(cx.on_app_quit(|this, cx| {
            this.flush_pending_saves_in_app(None, cx, false, false);
            async {}
        }));

        let panel_weak_on_close = cx.entity().downgrade();

        subscriptions.push(cx.on_window_closed(move |cx, _window_id| {
            let panel_weak = panel_weak_on_close.clone();
            let _ = panel_weak_on_close.update(cx, |this, cx| {
                this.flush_pending_saves_in_app(Some(panel_weak), cx, false, false);
            });
        }));

        // Flush pending text edits if the panel entity is released directly.
        cx.on_release(|this, cx| {
            this.flush_pending_saves_in_app(None, cx, false, false);
        })
        .detach();

        let mut panel = Self {
            store,
            overlays,
            rail_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            selection,
            provider_draft: None,
            models_cache: None,
            command_preview_cache: None,
            global_env_draft: GlobalEnvDraft {
                env: EnvDraftList::new(Vec::new()),
                last_saved: Vec::new(),
            },
            submodal: None,
            probing_all: false,
            has_probed_once: false,
            _subscriptions: subscriptions,
        };

        if let Some(provider) = initial_provider {
            panel.provider_draft = Some(panel.build_provider_draft(provider, cx));
        }

        panel.global_env_draft = GlobalEnvDraft {
            env: EnvDraftList::new(panel.build_env_rows(
                &initial_global_env,
                EnvEditorTarget::Global,
                cx,
            )),
            last_saved: initial_global_env,
        };

        panel
    }

    /// Triggered when `Settings -> Agent -> Providers` becomes visible.
    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        let store = self.store.clone();
        self.sync_after_store_change(&store, cx);
        cx.notify();

        if !self.has_probed_once && !self.probing_all {
            self.has_probed_once = true;
            self.refresh_all_statuses(cx);
        }
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.submodal.take().is_some() {
            cx.notify();
            return true;
        }
        false
    }

    pub(super) fn submodal_dialog(
        &self,
        id: &'static str,
        width: Pixels,
        title: SharedString,
        cx: &Context<Self>,
    ) -> ModalDialog {
        let entity = cx.entity().clone();

        ModalDialog::new(id)
            .width(width)
            .priority(PROVIDERS_SUBMODAL_PRIORITY)
            .title(title)
            .on_close(move |_window, cx| {
                entity.update(cx, |this, cx| {
                    this.dismiss_active_submodal(cx);
                });
            })
    }

    pub(super) fn submodal_cancel_button(&self, id: &'static str, cx: &Context<Self>) -> Button {
        Button::new(id, tr!(cx, "common.cancel"))
            .size(UiSize::Md)
            .secondary()
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.dismiss_active_submodal(cx);
            }))
    }

    pub(super) fn toast_provider_error(&self, error: impl Display, cx: &mut App) {
        let title = tr!(cx, "providers_page.toast_error");
        self.overlays
            .toast_err(title, Some(SharedString::from(error.to_string())), cx);
    }

    fn select_first_or_global(&mut self, first: Option<ProviderConfig>, cx: &mut Context<Self>) {
        if let Some(provider) = first {
            self.selection = RailSelection::Provider(provider.id.clone());
            self.provider_draft = Some(self.build_provider_draft(provider, cx));
        } else {
            self.selection = RailSelection::GlobalEnv;
            self.provider_draft = None;
        }
    }

    fn sync_after_store_change(&mut self, store: &Entity<AppState>, cx: &mut Context<Self>) {
        let providers = store.read(cx).providers().to_vec();
        let global_env = store.read(cx).global_env().to_vec();

        if let RailSelection::Provider(selected_id) = &self.selection {
            if let Some(stored) = providers.iter().find(|entry| &entry.id == selected_id) {
                let prev = self.provider_draft.as_ref().map(|d| {
                    (
                        d.base == *stored,
                        d.text_dirty || d.env.dirty,
                        d.verify_result.clone(),
                        d.verifying,
                        d.refreshing_models,
                        d.env.selected_preset_index,
                    )
                });

                if !prev.as_ref().is_some_and(|p| p.0 || p.1) {
                    let mut next = self.build_provider_draft(stored.clone(), cx);

                    if let Some((_, _, verify_result, verifying, refreshing_models, preset_idx)) =
                        prev
                    {
                        next.verify_result = verify_result;
                        next.verifying = verifying;
                        next.refreshing_models = refreshing_models;
                        next.env.selected_preset_index = preset_idx;
                    }

                    self.provider_draft = Some(next);
                }
            } else {
                self.select_first_or_global(providers.into_iter().next(), cx);
            }
        }

        if !self.global_env_draft.env.dirty && self.global_env_draft.last_saved != global_env {
            self.global_env_draft.env.rows =
                self.build_env_rows(&global_env, EnvEditorTarget::Global, cx);
            self.global_env_draft.last_saved = global_env;
        }
    }

    fn build_provider_draft(
        &mut self,
        provider: ProviderConfig,
        cx: &mut Context<Self>,
    ) -> ProviderDraft {
        self.models_cache = None;
        self.command_preview_cache = None;

        let api_key_redacted = provider
            .options
            .custom_api()
            .is_some_and(ProviderApiConfig::is_redacted);
        let harnesses = self.store.read(cx).runtime().harnesses().clone();
        let inputs = ProviderRuntimeInputs::new(&harnesses, Some(&provider), api_key_redacted, cx);

        let cache_minutes_text = match provider.prompt_cache_ttl {
            Some(PromptCacheTtl::Custom { minutes }) => minutes.to_string(),
            _ => DEFAULT_CUSTOM_CACHE_TTL_MINUTES.to_string(),
        };

        let cache_minutes_input =
            cx.new(|cx| TextInputView::with_rounded("15", cache_minutes_text, cx));

        let model_search_input =
            cx.new(|cx| TextInputView::with_search(tr!(cx, "providers_page.search_models"), cx));

        let mut subs = Vec::with_capacity(8);

        for input in [&inputs.name, &cache_minutes_input] {
            subs.push(cx.subscribe(input, |this, _input, event, cx| {
                if matches!(event, TextInputEvent::Changed(_))
                    && let Some(draft) = &mut this.provider_draft
                {
                    draft.text_dirty = true;
                    cx.notify();
                }
            }));
        }

        for input in inputs.launch_inputs() {
            subs.push(cx.subscribe(input, |this, _input, event, cx| {
                if matches!(event, TextInputEvent::Changed(_))
                    && let Some(draft) = &mut this.provider_draft
                {
                    draft.text_dirty = true;
                    draft.bump_preview_rev();
                    cx.notify();
                }
            }));
        }

        subs.push(
            cx.subscribe(&model_search_input, |_this, _input, event, cx| {
                if matches!(event, TextInputEvent::Changed(_)) {
                    cx.notify();
                }
            }),
        );

        let env_rows = self.build_env_rows(&provider.env, EnvEditorTarget::Provider, cx);

        ProviderDraft {
            base: provider,
            inputs,
            api_key_redacted,
            api_key_revealed: false,
            cache_minutes_input,
            model_search_input,
            env: EnvDraftList::new(env_rows),
            models_rev: 0,
            preview_rev: 0,
            text_dirty: false,
            verifying: false,
            verify_result: None,
            refreshing_models: false,
            _subs: subs,
        }
    }

    fn ensure_command_preview_cache(&mut self, cx: &App) {
        let Some(draft) = &self.provider_draft else {
            self.command_preview_cache = None;
            return;
        };

        let settings_revision = self.store.read(cx).settings_revision();

        if let Some(cache) = &self.command_preview_cache
            && cache.provider_id == draft.base.id
            && cache.draft_preview_rev == draft.preview_rev
            && cache.settings_revision == settings_revision
        {
            return;
        }

        let mut options = draft.base.options.clone();
        apply_text_fields_to_options(&draft.text_fields(cx), &mut options);
        let provider_env = self.materialize_env_rows(&draft.env.rows, cx);

        let store_ref = self.store.read(cx);

        let preview = store_ref
            .runtime()
            .harnesses()
            .get(options.ty())
            .map(|harness| {
                build_command_preview_from_parts_with_harness(
                    harness.as_ref(),
                    &options,
                    &provider_env,
                    store_ref.global_env(),
                )
            })
            .unwrap_or_default();

        self.command_preview_cache = Some(CommandPreviewCache {
            provider_id: draft.base.id.clone(),
            draft_preview_rev: draft.preview_rev,
            settings_revision,
            preview_text: SharedString::from(preview),
        });
    }

    fn materialize_provider_draft(&self, cx: &App) -> Option<ProviderConfig> {
        let draft = self.provider_draft.as_ref()?;
        let mut config = draft.base.clone();
        apply_text_fields_to_config(&draft.text_fields(cx), &mut config);
        config.env = self.materialize_env_rows(&draft.env.rows, cx);
        Some(config)
    }

    pub(crate) fn select_provider(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        if self.selection == RailSelection::Provider(provider_id.clone()) {
            return;
        }

        self.flush_pending_saves(cx);

        let Some(provider) = self.store.read(cx).provider_by_id(&provider_id).cloned() else {
            return;
        };

        dismiss_active_select(cx);
        self.selection = RailSelection::Provider(provider_id);
        self.provider_draft = Some(self.build_provider_draft(provider, cx));
        cx.notify();
    }

    fn select_global_env(&mut self, cx: &mut Context<Self>) {
        if self.selection == RailSelection::GlobalEnv {
            return;
        }

        self.flush_pending_saves(cx);
        dismiss_active_select(cx);
        self.selection = RailSelection::GlobalEnv;

        if !self.global_env_draft.env.dirty {
            let env = self.store.read(cx).global_env().to_vec();
            self.global_env_draft.env.rows = self.build_env_rows(&env, EnvEditorTarget::Global, cx);
            self.global_env_draft.last_saved = env;
        }

        cx.notify();
    }

    fn refresh_all_statuses(&mut self, cx: &mut Context<Self>) {
        if self.probing_all {
            return;
        }

        self.probing_all = true;
        cx.notify();
        let rt = Arc::clone(self.store.read(cx).runtime().chat_runtime_ref());
        let store = self.store.clone();
        let panel_weak = cx.entity().downgrade();

        bridge_tokio(
            cx,
            async move { rt.probe_all_providers().await.unwrap_or_default() },
            Result::unwrap_or_default,
            move |snapshots, async_cx| {
                store.update(async_cx, |store, cx| {
                    store.apply_provider_statuses(snapshots, cx);
                });
                let _ = panel_weak.update(async_cx, |panel, cx| {
                    panel.probing_all = false;
                    cx.notify();
                });
            },
        );
    }

    fn verify_current_draft(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.materialize_provider_draft(cx) else {
            return;
        };

        let target_id = config.id.clone();

        if let Some(draft) = &mut self.provider_draft {
            draft.verifying = true;
            draft.verify_result = None;
        }

        cx.notify();
        let bridge = self.store.read(cx).runtime().clone();
        let store = self.store.clone();
        let panel_weak = cx.entity().downgrade();

        bridge.verify_provider_draft(config, cx, move |snapshot, async_cx| {
            store.update(async_cx, |store, cx| {
                if store.provider_by_id(&snapshot.provider_id).is_some() {
                    store.apply_provider_status(snapshot.clone(), cx);
                }
            });

            let _ = panel_weak.update(async_cx, |panel, cx| {
                if let Some(draft) = &mut panel.provider_draft
                    && draft.base.id == target_id
                {
                    draft.verifying = false;
                    draft.verify_result = Some(snapshot);
                    cx.notify();
                }
            });
        });
    }

    fn select_cache_ttl(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(draft) = &mut self.provider_draft else {
            return;
        };

        let next = match index {
            0 => None,
            1 => Some(PromptCacheTtl::FiveMinutes),
            2 => Some(PromptCacheTtl::OneHour),
            3 => Some(parse_custom_cache_ttl(
                draft.cache_minutes_input.read(cx).text(),
            )),
            _ => return,
        };

        if draft.base.prompt_cache_ttl != next {
            draft.base.prompt_cache_ttl = next;
            self.save_discrete_provider_change(cx);
        }
    }

    pub(super) fn set_draft_api_protocol(
        &mut self,
        protocol: Option<ProviderApiProtocol>,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = self.provider_draft.as_mut().is_some_and(|draft| {
            if draft.base.options.custom_api_protocol() == protocol {
                return false;
            }

            let mut updated = draft.base.clone();
            apply_text_fields_to_config(&draft.text_fields(cx), &mut updated);

            let next_api = updated
                .options
                .custom_api()
                .cloned()
                .unwrap_or_else(|| ProviderApiConfig::redacted("", false))
                .with_protocol(protocol);

            updated.options.set_custom_api(Some(next_api));
            draft.base = updated;
            draft.text_dirty = false;
            draft.bump_preview_rev();

            true
        });

        if changed {
            self.save_discrete_provider_change(cx);
        }

        changed
    }

    fn refresh_current_provider_models(&mut self, cx: &mut Context<Self>) {
        if self
            .provider_draft
            .as_ref()
            .is_none_or(|draft| draft.refreshing_models)
        {
            return;
        }
        let Some(draft_config) = self.materialize_provider_draft(cx) else {
            return;
        };

        if self
            .provider_draft
            .as_ref()
            .is_some_and(|draft| draft.text_dirty || draft.env.dirty)
        {
            let weak = cx.weak_entity();
            self.flush_pending_saves_in_app(Some(weak), cx, true, true);
        }

        let provider_id = draft_config.id.clone();

        if let Some(draft) = &mut self.provider_draft {
            draft.refreshing_models = true;
        }

        cx.notify();
        let bridge = self.store.read(cx).runtime().clone();
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let panel_weak = cx.entity().downgrade();
        let target_id = provider_id.clone();
        let req_epoch = store.update(cx, |store, cx| {
            store.begin_provider_models_refresh(provider_id.clone(), true, cx)
        });

        bridge.bridge_ready_runtime(
            cx,
            "Model discovery failed",
            || Err("Runtime is still starting".to_string()),
            move |rt| async move { rt.refresh_provider_models_for_draft(&draft_config).await },
            move |outcome, async_cx| {
                let is_current = store.read_with(async_cx, |store, cx| {
                    store.is_provider_models_refresh_current(&target_id, req_epoch, cx)
                });

                if !is_current {
                    return;
                }

                match outcome {
                    Ok(result) if result.stale => {
                        store.update(async_cx, |store, cx| {
                            store.set_provider_models_refreshing(target_id.clone(), false, cx);
                        });
                    }
                    Ok(result) => {
                        let count = result.models.len();
                        let is_fallback = result.source == ModelDiscoverySource::HarnessCliFallback;

                        let notice = is_fallback.then(|| {
                            ProviderModelNotice::FallbackWarning(
                                result.endpoint_error.unwrap_or_else(|| {
                                    "Unsupported model list endpoint".to_string()
                                }),
                            )
                        });

                        store.update(async_cx, |store, cx| {
                            store.complete_provider_models_refresh(
                                target_id.clone(),
                                Some(result.models),
                                notice,
                                cx,
                            );
                        });

                        overlays.update(async_cx, |overlays, cx| {
                            let (tone, title) = if is_fallback {
                                (
                                    ToastTone::Warning,
                                    tr!(cx, "providers_page.toast_models_fallback", count = count),
                                )
                            } else if count > 0 {
                                (
                                    ToastTone::Success,
                                    tr!(cx, "providers_page.toast_models_updated", count = count),
                                )
                            } else {
                                (
                                    ToastTone::Info,
                                    tr!(cx, "providers_page.toast_models_empty"),
                                )
                            };

                            overlays.push_toast(tone, title, None, cx);
                        });
                    }
                    Err(error) => {
                        let notice = Some(ProviderModelNotice::FetchError(error.clone()));

                        store.update(async_cx, |store, cx| {
                            store.complete_provider_models_refresh(
                                target_id.clone(),
                                None,
                                notice,
                                cx,
                            );
                        });

                        overlays.update(async_cx, |overlays, cx| {
                            let title = tr!(cx, "providers_page.toast_models_failed");
                            overlays.push_toast(ToastTone::Error, title, Some(error.into()), cx);
                        });
                    }
                }

                let _ = panel_weak.update(async_cx, |panel, cx| {
                    if let Some(draft) = &mut panel.provider_draft
                        && draft.base.id == target_id
                        && draft.refreshing_models
                    {
                        draft.refreshing_models = false;
                        cx.notify();
                    }
                });
            },
        );
    }

    fn persist_provider_config_in_app(
        &mut self,
        panel: Option<WeakEntity<Self>>,
        config: ProviderConfig,
        allow_probe: bool,
        show_errors: bool,
        cx: &mut App,
    ) {
        let previous_base = self
            .provider_draft
            .as_ref()
            .filter(|draft| draft.base.id == config.id)
            .map(|draft| draft.base.clone());

        let submitted_new_api_key = config
            .options
            .custom_api()
            .is_some_and(|api| api.plaintext_key().is_some());
        let task = self
            .store
            .update(cx, |store, cx| store.save_provider(config, cx));
        let store = self.store.clone();
        let overlays = self.overlays.clone();

        let harnesses = self.store.read(cx).runtime().harnesses().clone();

        cx.spawn(async move |cx| match task.await {
            Ok(saved) => {
                let provider_id = saved.id.clone();
                let runtime_changed = submitted_new_api_key
                    || previous_base
                        .as_ref()
                        .is_none_or(|prev| !harnesses.is_runtime_config_equal(prev, &saved));

                if let Some(panel) = panel {
                    let _ = panel.update(cx, |this, cx| {
                        if let Some(draft) = &mut this.provider_draft
                            && draft.base.id == saved.id
                        {
                            if draft.base.models != saved.models {
                                draft.models_rev = draft.models_rev.wrapping_add(1);
                            }
                            if draft.base.options != saved.options || draft.base.env != saved.env {
                                draft.bump_preview_rev();
                            }

                            draft.base = saved.clone();

                            Self::sync_redacted_env_rows_in_app(
                                &mut draft.env.rows,
                                &saved.env,
                                cx,
                            );

                            let saved_key_redacted = saved
                                .options
                                .custom_api()
                                .is_some_and(ProviderApiConfig::is_redacted);

                            if saved_key_redacted {
                                draft.sync_api_key_redaction(true, true, cx);
                            } else if draft.api_key_redacted {
                                draft.sync_api_key_redaction(false, false, cx);
                            }

                            cx.notify();
                        }
                    });
                }

                if allow_probe && runtime_changed {
                    cx.update(|cx| {
                        let bridge = store.read(cx).runtime().clone();
                        let store_for_probe = store.clone();

                        bridge.probe_provider(provider_id, cx, move |snapshot, async_cx| {
                            if let Some(snap) = snapshot {
                                store_for_probe.update(async_cx, |store, cx| {
                                    store.apply_provider_status(snap, cx);
                                });
                            }
                        });
                    });
                }
            }
            Err(error) if show_errors => push_provider_error_async(&overlays, error, cx),
            Err(_) => {}
        })
        .detach();
    }

    fn save_discrete_provider_change(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.provider_draft.as_ref().map(|draft| draft.base.clone()) else {
            return;
        };
        let weak = cx.weak_entity();
        self.persist_provider_config_in_app(Some(weak), config, true, true, cx);
        cx.notify();
    }

    /// Flushes any pending text-input edits for the active Provider and Global Environment.
    pub(crate) fn flush_pending_saves(&mut self, cx: &mut Context<Self>) {
        let weak = cx.weak_entity();
        if self.flush_pending_saves_in_app(Some(weak), cx, true, true) {
            cx.notify();
        }
    }

    fn flush_pending_saves_in_app(
        &mut self,
        panel: Option<WeakEntity<Self>>,
        cx: &mut App,
        allow_probe: bool,
        show_errors: bool,
    ) -> bool {
        let mut flushed = false;

        if let Some((text_dirty, env_dirty)) = self
            .provider_draft
            .as_ref()
            .map(|draft| (draft.text_dirty, draft.env.dirty))
            && (text_dirty || env_dirty)
        {
            let env_invalid =
                env_dirty && self.has_invalid_env_names(EnvEditorTarget::Provider, cx);

            if env_invalid && show_errors {
                let msg = tr!(cx, "providers_page.env_invalid_name");
                self.overlays.toast_err(msg, None, cx);
            }

            let save_env = env_dirty && !env_invalid;

            if text_dirty || save_env {
                let mut restore_empty_name = None;

                let next_config = self.provider_draft.as_ref().map(|draft| {
                    let mut config = draft.base.clone();

                    if text_dirty {
                        if draft.inputs.name.read(cx).text().trim().is_empty() {
                            restore_empty_name =
                                Some((draft.inputs.name.clone(), draft.base.name.clone()));
                        }
                        apply_text_fields_to_config(&draft.text_fields(cx), &mut config);
                    }

                    if save_env {
                        config.env = self.materialize_env_rows(&draft.env.rows, cx);
                    }

                    config
                });

                if let Some((name_input, fallback_name)) = restore_empty_name {
                    name_input.update(cx, |input, cx| input.set_value(fallback_name, cx));
                }

                if let Some(config) = next_config {
                    if let Some(draft) = &mut self.provider_draft {
                        draft.text_dirty &= !text_dirty;
                        draft.env.dirty &= !save_env;
                    }

                    self.persist_provider_config_in_app(
                        panel.clone(),
                        config,
                        allow_probe,
                        show_errors,
                        cx,
                    );

                    flushed = true;
                }
            }
        }

        if self.global_env_draft.env.dirty {
            if self.has_invalid_env_names(EnvEditorTarget::Global, cx) {
                if show_errors {
                    let msg = tr!(cx, "providers_page.env_invalid_name");
                    self.overlays.toast_err(msg, None, cx);
                }
            } else {
                let entries = self.materialize_env_rows(&self.global_env_draft.env.rows, cx);
                self.global_env_draft.env.dirty = false;
                self.persist_global_env_in_app(panel, entries, show_errors, cx);
                flushed = true;
            }
        }

        flushed
    }

    fn toggle_provider_enabled(
        &mut self,
        provider_id: &ProviderId,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let task = self.store.update(cx, |store, cx| {
            store.set_provider_enabled(provider_id, enabled, cx)
        });
        let provider_id = provider_id.clone();

        cx.spawn(async move |this, cx| {
            let result = task.await;

            let _ = this.update(cx, |this, cx| match result {
                Ok(saved) => {
                    if let Some(draft) = &mut this.provider_draft
                        && draft.base.id == saved.id
                    {
                        draft.base.enabled = saved.enabled;
                    }

                    probe_provider_and_warm_models(&this.store, provider_id, enabled, cx);
                    cx.notify();
                }
                Err(error) => this.toast_provider_error(error, cx),
            });
        })
        .detach();
    }

    fn set_as_default_provider(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        if let Err(error) = self.store.update(cx, |store, cx| {
            store.set_default_provider_id(provider_id, cx)
        }) {
            self.toast_provider_error(error, cx);
        }
    }

    fn confirm_reset_provider(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        self.submodal = None;

        match self.store.update(cx, |store, cx| {
            store.reset_builtin_provider(&provider_id, cx)
        }) {
            Ok(restored) => {
                self.provider_draft = Some(self.build_provider_draft(restored, cx));
                let title = tr!(cx, "providers_page.toast_reset");
                self.overlays.toast_ok(title, None, cx);
                cx.notify();
            }
            Err(error) => self.toast_provider_error(error, cx),
        }
    }

    fn confirm_delete_provider(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        self.submodal = None;

        match self
            .store
            .update(cx, |store, cx| store.delete_provider(&provider_id, cx))
        {
            Ok(()) => {
                let first = self.store.read(cx).providers().first().cloned();
                self.select_first_or_global(first, cx);
                let title = tr!(cx, "providers_page.toast_deleted");
                self.overlays.toast_ok(title, None, cx);
                cx.notify();
            }
            Err(error) => self.toast_provider_error(error, cx),
        }
    }

    fn browse_provider_dir(
        &self,
        input: Entity<TextInputView>,
        prompt_label: SharedString,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        pick_single_path(
            false,
            true,
            prompt_label,
            Vec::new(),
            cx,
            move |this, chosen, cx| {
                let _ = this.update(cx, |panel, cx| {
                    let Some(draft) = &mut panel.provider_draft else {
                        return;
                    };

                    // A new draft can have the same provider ID after switching away and back.
                    if draft.inputs.dir != input
                        || !matches!(&panel.selection, RailSelection::Provider(id) if *id == draft.base.id)
                    {
                        return;
                    }

                    let display = chosen.to_string_lossy();
                    input.update(cx, |view, cx| view.set_value(&display, cx));

                    if draft.base.options.config_dir() == Some(display.as_ref()) {
                        return;
                    }

                    draft.base.options.set_config_dir(display.into_owned());
                    draft.bump_preview_rev();
                    panel.save_discrete_provider_change(cx);
                });
            },
        );
    }

    #[cfg(test)]
    fn active_env_target(&self) -> EnvEditorTarget {
        match self.selection {
            RailSelection::Provider(_) => EnvEditorTarget::Provider,
            RailSelection::GlobalEnv => EnvEditorTarget::Global,
        }
    }

    #[cfg(test)]
    pub(crate) fn select_provider_for_test(
        &mut self,
        provider_id: ProviderId,
        cx: &mut Context<Self>,
    ) {
        self.select_provider(provider_id, cx);
    }

    #[cfg(test)]
    pub(crate) fn selected_provider_id_for_test(&self) -> Option<ProviderId> {
        match &self.selection {
            RailSelection::Provider(id) => Some(id.clone()),
            RailSelection::GlobalEnv => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn select_global_env_for_test(&mut self, cx: &mut Context<Self>) {
        self.select_global_env(cx);
    }

    #[cfg(test)]
    pub(crate) fn select_env_preset_for_test(&mut self, index: usize, cx: &mut Context<Self>) {
        self.set_selected_env_preset_index(self.active_env_target(), index, cx);
    }

    #[cfg(test)]
    pub(crate) fn add_selected_env_preset_for_test(&mut self, cx: &mut Context<Self>) {
        self.add_selected_env_preset(self.active_env_target(), cx);
    }

    #[cfg(test)]
    pub(crate) fn set_env_row_unset_for_test(
        &mut self,
        row_id: &str,
        unset: bool,
        cx: &mut Context<Self>,
    ) {
        self.set_env_row_unset(self.active_env_target(), row_id, unset, cx);
    }

    #[cfg(test)]
    pub(crate) fn provider_env_row_ids_for_test(&self) -> Vec<String> {
        self.provider_draft
            .as_ref()
            .map(|draft| draft.env.rows.iter().map(|row| row.id.clone()).collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn import_dotenv_for_test(&mut self, raw: &str, cx: &mut Context<Self>) {
        self.apply_dotenv_text(self.active_env_target(), raw, cx);
    }

    #[cfg(test)]
    fn replace_input_for_test(
        input: Option<Entity<TextInputView>>,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(input) = input {
            input.update(cx, |view, cx| {
                view.clear(window, cx);
                EntityInputHandler::replace_text_in_range(view, None, value, window, cx);
            });
        }
    }

    #[cfg(test)]
    fn replace_draft_input_for_test(
        &self,
        pick: fn(&ProviderRuntimeInputs) -> &Entity<TextInputView>,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self
            .provider_draft
            .as_ref()
            .map(|d| pick(&d.inputs).clone());
        Self::replace_input_for_test(input, value, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_api_endpoint_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_draft_input_for_test(|i| &i.api_endpoint, value, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_api_key_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_draft_input_for_test(|i| &i.api_key, value, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_binary_path_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_draft_input_for_test(|i| &i.binary, value, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_display_name_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.replace_draft_input_for_test(|i| &i.name, value, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_global_env_row_value_for_test(
        &mut self,
        var_name: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self
            .global_env_draft
            .env
            .rows
            .iter()
            .find(|row| row.name_input.read(cx).text().trim() == var_name)
            .map(|row| row.value_input.clone());
        Self::replace_input_for_test(target, value, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn edit_model_via_modal_for_test(
        &mut self,
        existing_slug: &str,
        new_name: &str,
        new_slug: &str,
        cx: &mut Context<Self>,
    ) {
        let row = self
            .resolved_models(cx)
            .into_iter()
            .find(|item| item.slug == existing_slug);
        self.open_model_edit_modal(row.as_ref(), cx);

        if let Some(ProvidersSubmodal::EditModel(dialog)) = &self.submodal {
            dialog
                .name_input
                .update(cx, |i, cx| i.set_value(new_name, cx));
            dialog
                .slug_input
                .update(cx, |i, cx| i.set_value(new_slug, cx));
        }

        self.save_model_edit_modal(cx);
    }

    #[cfg(test)]
    pub(crate) fn create_acp_provider_for_test(
        &mut self,
        preset_id: &str,
        custom_name: &str,
        cx: &mut Context<Self>,
    ) {
        self.open_add_provider_wizard(cx);

        let template = self
            .store
            .read(cx)
            .runtime()
            .harnesses()
            .all()
            .iter()
            .flat_map(|h| h.templates().iter().copied())
            .find(|tpl| tpl.preset_id == Some(preset_id));

        if let Some(tpl) = template {
            self.select_wizard_template(tpl, cx);
        }

        if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut self.submodal {
            wizard
                .inputs
                .name
                .update(cx, |i, cx| i.set_value(custom_name, cx));
        }

        self.submit_wizard(cx);
    }

    #[cfg(test)]
    pub(crate) fn set_api_protocol_for_test(
        &mut self,
        protocol: Option<ProviderApiProtocol>,
        cx: &mut Context<Self>,
    ) {
        self.set_draft_api_protocol(protocol, cx);
    }

    #[cfg(test)]
    pub(crate) fn scroll_detail_to_offset_for_test(
        &self,
        offset_y: Pixels,
        cx: &mut Context<Self>,
    ) {
        self.detail_scroll.set_offset(point(px(0.0), offset_y));
        cx.notify();
    }
}

impl Render for ProvidersSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if matches!(self.selection, RailSelection::Provider(_)) {
            self.ensure_models_section_cache(cx);
            self.ensure_command_preview_cache(cx);
        }
        if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut self.submodal {
            wizard.sync_search_filter(cx);
        }

        let detail_body = match self.selection {
            RailSelection::Provider(_) => self.render_provider_detail(cx),
            RailSelection::GlobalEnv => self.render_global_env_detail(cx),
        };

        let (toolbar_left, toolbar_right) = self.render_toolbar_sides(cx);

        let mut layout = MasterDetailLayout::new(
            "settings-providers-panel",
            self.rail_scroll.clone(),
            self.render_master_rail(cx),
            self.detail_scroll.clone(),
            detail_body,
        )
        .debug_selector(|| "settings-providers-panel".to_string())
        .toolbar_bar(toolbar_left, toolbar_right)
        .rail_width(px(224.0))
        .rail_scroll_id("providers-rail-scroll")
        .detail_scroll_id("providers-detail-scroll")
        .detail_padding(px(20.0), px(18.0));

        if let Some(submodal) = self.render_submodal(cx) {
            layout = layout.overlay(submodal);
        }

        layout
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::TestAppContext;
    use nmd_protocol::provider::ProviderType;
    use nmd_storage::provider::CustomModelEntry;

    use super::*;
    use crate::views::settings_dialog::SettingsSection;
    use crate::views::test_support::{AppTestHarness, pump_until};

    #[gpui::test]
    async fn provider_default_reselection_skips_save_and_preserves_unset_fields(
        cx: &mut TestAppContext,
    ) {
        let h = AppTestHarness::new(cx);
        let dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));
        let panel = dialog.update(h.visual_cx, |d, cx| d.providers_panel_for_test(cx));

        let count = Rc::new(Cell::new(0));
        let observed = count.clone();
        let _sub = h
            .visual_cx
            .update(|_, app| app.observe(&panel, move |_, _| observed.set(observed.get() + 1)));

        panel.update(h.visual_cx, |p, cx| {
            let draft = p.provider_draft.as_mut().unwrap();
            draft.base.models = None;
            draft.base.prompt_cache_ttl = Some(PromptCacheTtl::FiveMinutes);
            p.select_model_default(&None, |s| &mut s.default_model, cx);
            assert!(p.provider_draft.as_ref().unwrap().base.models.is_none());

            let models = p
                .provider_draft
                .as_mut()
                .unwrap()
                .base
                .models
                .get_or_insert_default();
            models.default_model = Some("model".into());
            models.default_thought_level = Some("high".into());

            p.select_model_default(&Some("model".into()), |s| &mut s.default_model, cx);
            p.select_model_default(&Some("high".into()), |s| &mut s.default_thought_level, cx);
            p.select_model_default(&None, |s| &mut s.default_mode, cx);
            p.select_cache_ttl(1, cx);
        });

        assert_eq!(count.get(), 0);

        panel.update(h.visual_cx, |p, cx| {
            p.select_model_default(&Some("auto".into()), |s| &mut s.default_mode, cx);

            let models = p
                .provider_draft
                .as_ref()
                .unwrap()
                .base
                .models
                .as_ref()
                .unwrap();
            assert_eq!(models.default_mode.as_deref(), Some("auto"));
        });

        assert_eq!(count.get(), 1);
    }

    #[gpui::test]
    async fn late_directory_pick_does_not_modify_a_replacement_provider_draft(
        cx: &mut TestAppContext,
    ) {
        let mut h = AppTestHarness::new(cx);
        let store = h.store();
        let dialog = h
            .view
            .update(h.visual_cx, |view, cx| view.settings_dialog(cx));
        let panel = dialog.update(h.visual_cx, |d, cx| d.providers_panel_for_test(cx));
        let chosen_home = h.temp_dir.path().join("claude-home");

        let claude = ProviderId::from("claude");
        let codex = ProviderId::from("codex");
        let before = store.read_with(h.visual_cx, |s, _| s.providers_revision());

        for switch_back in [false, true] {
            let input = h.visual_cx.update(|window, cx| {
                panel.update(cx, |p, cx| {
                    p.select_provider(claude.clone(), cx);
                    let input = p.provider_draft.as_ref().unwrap().inputs.dir.clone();
                    p.browse_provider_dir(input.clone(), "Config".into(), window, cx);
                    p.select_provider(codex.clone(), cx);

                    if switch_back {
                        p.select_provider(claude.clone(), cx);
                    }

                    input
                })
            });

            h.visual_cx.simulate_path_prompt_response({
                let chosen = chosen_home.clone();
                move |_| Some(vec![chosen])
            });
            h.park();

            panel.read_with(h.visual_cx, |p, cx| {
                let draft = p.provider_draft.as_ref().unwrap();
                assert_ne!(draft.inputs.dir, input);
                assert!(input.read(cx).text().is_empty());
                assert_eq!(draft.base.options.config_dir(), None);
                assert!(draft.inputs.dir.read(cx).text().is_empty());
            });

            assert_eq!(
                store.read_with(h.visual_cx, |s, _| s.providers_revision()),
                before
            );
        }
    }

    #[gpui::test]
    async fn provider_panel_path_cancel_save_failure_redacted_clear_and_unset_roundtrip(
        cx: &mut TestAppContext,
    ) {
        let mut h = AppTestHarness::new(cx);
        let store = h.store();
        let overlays = h.overlays();
        let settings_dialog = h.open_settings_section(SettingsSection::Providers);
        let panel = settings_dialog.update(h.visual_cx, |d, cx| d.providers_panel_for_test(cx));
        let chosen_cfg = h.temp_dir.path().join("claude-home");

        let claude_id = ProviderId::from("claude");
        panel.update(h.visual_cx, |p, cx| {
            p.select_provider(claude_id.clone(), cx)
        });
        h.park();

        // 1. Reselecting the active provider with uncommitted text keeps draft & avoids extra notify.
        h.visual_cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.set_binary_path_input_for_test("/custom/claude", window, cx);
            });
        });

        h.park();
        let notify_count = Rc::new(Cell::new(0));
        let observed = notify_count.clone();
        let _sub = h
            .visual_cx
            .update(|_, cx| cx.observe(&panel, move |_, _| observed.set(observed.get() + 1)));
        panel.update(h.visual_cx, |p, cx| {
            p.select_provider(claude_id.clone(), cx)
        });
        assert_eq!(notify_count.get(), 0);

        panel.read_with(h.visual_cx, |p, cx| {
            let draft = p.provider_draft.as_ref().unwrap();
            assert!(draft.text_dirty);
            assert_eq!(draft.inputs.binary.read(cx).text(), "/custom/claude");
        });

        // 2. Canceling config-dir browse leaves dir_input & store untouched; picking persists it.
        let dir_input = panel.read_with(h.visual_cx, |p, _| {
            p.provider_draft.as_ref().unwrap().inputs.dir.clone()
        });
        let rev_before = store.read_with(h.visual_cx, |s, _| s.settings_revision());

        h.visual_cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.browse_provider_dir(dir_input.clone(), "Config".into(), window, cx);
            });
        });

        assert!(h.visual_cx.did_prompt_for_paths());
        h.visual_cx.simulate_path_prompt_response(|_| None);
        h.park();
        assert!(dir_input.read_with(h.visual_cx, |i, _| i.text().is_empty()));
        assert_eq!(
            store.read_with(h.visual_cx, |s, _| s.settings_revision()),
            rev_before
        );

        h.visual_cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.browse_provider_dir(dir_input.clone(), "Config".into(), window, cx);
            });
        });

        assert!(h.visual_cx.did_prompt_for_paths());
        h.visual_cx.simulate_path_prompt_response({
            let chosen = chosen_cfg.clone();
            move |_| Some(vec![chosen])
        });

        assert!(
            pump_until(h.visual_cx, |vcx| {
                store.read_with(vcx, |s, _| {
                    s.provider_by_id(&claude_id).is_some_and(|p| {
                        p.ty() == ProviderType::Claude
                            && p.options.config_dir == chosen_cfg.to_string_lossy()
                    })
                })
            })
            .await,
            "confirming directory browse must persist config_dir"
        );

        // 3. Redacted API key save -> clear roundtrip.
        h.visual_cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.set_api_endpoint_input_for_test("https://api.example", window, cx);
                p.set_api_key_input_for_test("sk-secret-roundtrip", window, cx);
            });
        });

        panel.update(h.visual_cx, |p, cx| p.flush_pending_saves(cx));

        assert!(
            pump_until(h.visual_cx, |vcx| {
                panel.read_with(vcx, |p, _| {
                    p.provider_draft
                        .as_ref()
                        .is_some_and(|d| d.api_key_redacted)
                })
            })
            .await,
            "saving custom API key must mark draft redacted"
        );

        panel.update(h.visual_cx, |p, cx| {
            if let Some(draft) = &mut p.provider_draft {
                draft.sync_api_key_redaction(false, true, cx);
                draft.text_dirty = true;
            }
            p.flush_pending_saves(cx);
        });

        assert!(
            pump_until(h.visual_cx, |vcx| {
                store.read_with(vcx, |s, _| {
                    s.provider_by_id(&claude_id)
                        .and_then(|p| p.options.custom_api())
                        .is_some_and(|api| !api.is_redacted() && api.plaintext_key().is_none())
                })
            })
            .await,
            "clearing redacted API key must persist cleared state"
        );

        // 4. Unset env var full roundtrip (set -> unset -> switch away & return -> re-enable).
        panel.update(h.visual_cx, |p, cx| {
            p.import_dotenv_for_test("MY_FLAG=initial", cx);
        });

        assert!(
            pump_until(h.visual_cx, |vcx| {
                store.read_with(vcx, |s, _| {
                    s.provider_by_id(&claude_id).is_some_and(|p| {
                        p.env
                            .iter()
                            .any(|e| e.name == "MY_FLAG" && e.value == "initial")
                    })
                })
            })
            .await,
            "env var imported"
        );

        let row_id = panel.read_with(h.visual_cx, |p, _| {
            p.provider_env_row_ids_for_test()[0].clone()
        });
        panel.update(h.visual_cx, |p, cx| {
            p.set_env_row_unset_for_test(&row_id, true, cx);
        });

        assert!(
            pump_until(h.visual_cx, |vcx| {
                store.read_with(vcx, |s, _| {
                    s.provider_by_id(&claude_id).is_some_and(|p| {
                        p.env.iter().any(|e| {
                            e.name == "MY_FLAG"
                                && e.unset == Some(true)
                                && !e.sensitive
                                && e.value.is_empty()
                        })
                    })
                })
            })
            .await,
            "toggling env var to unset must persist unset=Some(true) with cleared value"
        );

        // Switch away and back to confirm unset survives draft rebuild.
        panel.update(h.visual_cx, |p, cx| {
            p.select_provider(ProviderId::from("codex"), cx);
            p.select_provider(claude_id.clone(), cx);
        });
        h.park();

        let rebuilt_row_id = panel.read_with(h.visual_cx, |p, _| {
            let row = &p.provider_draft.as_ref().unwrap().env.rows[0];
            assert!(row.unset);
            row.id.clone()
        });

        panel.update(h.visual_cx, |p, cx| {
            p.set_env_row_unset_for_test(&rebuilt_row_id, false, cx);
        });

        assert!(
            pump_until(h.visual_cx, |vcx| {
                store.read_with(vcx, |s, _| {
                    s.provider_by_id(&claude_id).is_some_and(|p| {
                        p.env
                            .iter()
                            .any(|e| e.name == "MY_FLAG" && e.unset.is_none())
                    })
                })
            })
            .await,
            "toggling env var off unset must clear unset flag"
        );

        // 5. Save failure: invalid env var name blocks save, keeps dirty, and pushes error toast.
        panel.update(h.visual_cx, |p, cx| {
            p.add_env_row(EnvEditorTarget::Provider, None, cx);
            let row = p.provider_draft.as_mut().unwrap().env.rows.last().unwrap();
            row.name_input
                .update(cx, |input, cx| input.set_value("123-INVALID", cx));
            p.provider_draft.as_mut().unwrap().env.dirty = true;
            p.flush_pending_saves(cx);
        });

        h.park();
        panel.read_with(h.visual_cx, |p, _| {
            assert!(p.provider_draft.as_ref().unwrap().env.dirty);
        });

        assert_eq!(
            overlays.read_with(h.visual_cx, |o, cx| o
                .toasts
                .read(cx)
                .entries()
                .back()
                .map(|e| e.tone)),
            Some(ToastTone::Error)
        );
        assert!(store.read_with(h.visual_cx, |s, _| {
            s.provider_by_id(&claude_id)
                .is_some_and(|p| !p.env.iter().any(|e| e.name == "123-INVALID"))
        }));
    }

    #[gpui::test]
    async fn models_section_and_wizard_reuse_cached_catalog_across_renders_and_search(
        cx: &mut TestAppContext,
    ) {
        let h = AppTestHarness::new(cx);
        let dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));
        let panel = dialog.update(h.visual_cx, |d, cx| d.providers_panel_for_test(cx));

        let (rows_ptr_before, initial_count) = panel.update(h.visual_cx, |p, cx| {
            p.mutate_model_settings(cx, |settings| {
                settings.custom_models.push(CustomModelEntry {
                    slug: "alpha-pro".into(),
                    name: Some("Alpha Pro".into()),
                    options: None,
                });

                settings.custom_models.push(CustomModelEntry {
                    slug: "beta-mini".into(),
                    name: Some("Beta Mini".into()),
                    options: None,
                });

                settings.favorite_models.push("alpha-pro".into());
            });

            p.ensure_models_section_cache(cx);
            let cache = p.models_cache.as_ref().unwrap();
            assert_eq!(cache.fav_indices.len(), 1);
            assert_eq!(cache.other_indices.len(), 1);

            (cache.rows.as_ptr(), cache.rows.len())
        });

        // Search-only updates keep the resolved rows allocation intact and only re-partition indices.
        panel.update(h.visual_cx, |p, cx| {
            let search = p
                .provider_draft
                .as_ref()
                .unwrap()
                .model_search_input
                .clone();
            search.update(cx, |input, cx| input.set_value("BETA", cx));

            p.ensure_models_section_cache(cx);
            let cache = p.models_cache.as_ref().unwrap();
            assert_eq!(cache.rows.as_ptr(), rows_ptr_before);
            assert_eq!(cache.rows.len(), initial_count);
            assert!(cache.fav_indices.is_empty());
            assert_eq!(cache.other_indices.len(), 1);
            assert_eq!(cache.rows[cache.other_indices[0]].row.slug, "beta-mini");
        });

        // Mutating model settings bumps draft.models_rev and refreshes the cached catalog.
        panel.update(h.visual_cx, |p, cx| {
            let search = p
                .provider_draft
                .as_ref()
                .unwrap()
                .model_search_input
                .clone();
            search.update(cx, |input, cx| input.set_value("", cx));
            p.mutate_model_settings(cx, |settings| {
                settings.favorite_models.push("beta-mini".into());
            });
            p.ensure_models_section_cache(cx);

            let cache = p.models_cache.as_ref().unwrap();
            assert_eq!(cache.fav_indices.len(), 2);
            assert!(cache.other_indices.is_empty());
        });

        // Wizard modal filters against the static catalog and updates indices when query changes.
        panel.update(h.visual_cx, |p, cx| {
            p.open_add_provider_wizard(cx);

            let ProvidersSubmodal::AddProvider(wizard) = p.submodal.as_mut().unwrap() else {
                panic!("expected wizard submodal");
            };

            let all_acp = wizard.filtered_acp.len();
            assert!(all_acp > 1);
            let search = wizard.search_input.clone();
            search.update(cx, |input, cx| input.set_value("KIRO", cx));

            wizard.sync_search_filter(cx);
            assert!(wizard.filtered_native.is_empty());
            assert_eq!(wizard.filtered_acp.len(), 1);
        });
    }

    #[gpui::test]
    async fn paste_env_parses_off_thread_and_command_preview_caches_launch_edits(
        cx: &mut TestAppContext,
    ) {
        let mut h = AppTestHarness::new(cx);
        let dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));
        let panel = dialog.update(h.visual_cx, |d, cx| d.providers_panel_for_test(cx));

        // 1. Command preview stays cached when editing non-launch fields (e.g. display name)
        // and updates when launch-affecting fields (e.g. args) change.
        let initial_preview = panel.update(h.visual_cx, |p, cx| {
            p.ensure_command_preview_cache(cx);
            p.command_preview_cache
                .as_ref()
                .unwrap()
                .preview_text
                .clone()
        });

        let (name_input, args_input) = panel.read_with(h.visual_cx, |p, _| {
            let draft = p.provider_draft.as_ref().unwrap();
            (draft.inputs.name.clone(), draft.inputs.args.clone())
        });

        h.visual_cx.update(|window, app| {
            name_input.update(app, |input, cx| {
                EntityInputHandler::replace_text_in_range(input, None, " Renamed", window, cx);
            });
        });

        h.park();

        panel.update(h.visual_cx, |p, cx| {
            let rev_before = p.command_preview_cache.as_ref().unwrap().draft_preview_rev;
            p.ensure_command_preview_cache(cx);
            let cache = p.command_preview_cache.as_ref().unwrap();
            assert_eq!(cache.draft_preview_rev, rev_before);
            assert_eq!(cache.preview_text, initial_preview);
        });

        h.visual_cx.update(|window, app| {
            args_input.update(app, |input, cx| {
                EntityInputHandler::replace_text_in_range(input, None, "--verbose", window, cx);
            });
        });

        h.park();

        panel.update(h.visual_cx, |p, cx| {
            p.ensure_command_preview_cache(cx);
            let cache = p.command_preview_cache.as_ref().unwrap();
            assert!(cache.preview_text.contains("--verbose"));
        });

        // 2. Paste-env modal parses dotenv off the UI thread and consumes cached entries on import.
        let textarea = panel.update(h.visual_cx, |p, cx| {
            p.open_paste_env_modal(EnvEditorTarget::Provider, cx);
            let ProvidersSubmodal::PasteEnv(dialog) = p.submodal.as_ref().unwrap() else {
                panic!("expected paste env modal");
            };
            dialog.textarea.clone()
        });

        h.visual_cx.update(|window, app| {
            textarea.update(app, |area, cx| {
                EntityInputHandler::replace_text_in_range(
                    area,
                    None,
                    "FOO=bar\nOPENAI_API_KEY=sk-secret",
                    window,
                    cx,
                );
            });
        });

        h.park();

        panel.update(h.visual_cx, |p, cx| {
            let ProvidersSubmodal::PasteEnv(dialog) = p.submodal.as_ref().unwrap() else {
                panic!("expected paste env modal");
            };

            assert_eq!(dialog.parsed_seq, dialog.parse_seq);
            assert_eq!(dialog.parsed.len(), 2);
            assert_eq!(dialog.secret_count, 1);
            p.import_pasted_env(cx);
            assert!(p.submodal.is_none());

            let names: Vec<String> = p
                .provider_draft
                .as_ref()
                .unwrap()
                .env
                .rows
                .iter()
                .map(|row| row.name_input.read(cx).text().to_string())
                .collect();
            assert!(names.contains(&"FOO".to_string()));
            assert!(names.contains(&"OPENAI_API_KEY".to_string()));
        });
    }

    #[gpui::test]
    async fn flush_pending_saves_skips_notify_when_no_draft_is_dirty(cx: &mut TestAppContext) {
        let h = AppTestHarness::new(cx);
        let dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));
        let panel = dialog.update(h.visual_cx, |d, cx| d.providers_panel_for_test(cx));

        let notify_count = Rc::new(Cell::new(0usize));
        let counter = Rc::clone(&notify_count);

        let _sub = h.visual_cx.update(|_window, app| {
            app.observe(&panel, move |_, _| {
                counter.set(counter.get() + 1);
            })
        });

        panel.update(h.visual_cx, |p, cx| {
            p.flush_pending_saves(cx);
        });
        assert_eq!(notify_count.get(), 0);
    }
}
