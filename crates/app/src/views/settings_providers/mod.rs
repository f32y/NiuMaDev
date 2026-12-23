//! Full-stack `Settings -> Agent -> Providers` management view supporting native multi-profile
//! drivers, 11 ACP presets, live CLI verification, model catalog curation, prompt cache TTL,
//! and encrypted per-provider + global environment variables.

mod detail_view;
mod env_editor;
mod helpers;
mod model_edit_modal;
mod models_section;
mod wizard_modal;

use gpui::{
    App, AppContext, Context, Entity, IntoElement, Render, ScrollHandle, SharedString,
    Subscription, Window, px,
};
#[cfg(test)]
use gpui::{EntityInputHandler, Pixels, point};
use nmd_base::id::ProviderId;
#[cfg(test)]
use nmd_chat::drivers::ACP_PRESETS;
use nmd_chat::provider_ops::{
    build_command_preview_from_parts, format_shell_args, is_provider_runtime_equal,
    parse_shell_args,
};
use nmd_chat_ui::ProviderLogo;
use nmd_i18n::tr;
use nmd_protocol::provider::{ModelDiscoverySource, ProviderApiProtocol, ProviderStatusSnapshot};
use nmd_storage::provider::{
    DEFAULT_CUSTOM_CACHE_TTL_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES, PROMPT_CACHE_TTL_MIN_MINUTES,
    PromptCacheTtl, ProviderApiConfig, ProviderConfig, ProviderOptions,
};
use nmd_ui::{
    MasterDetailLayout, OVERLAY_PRIORITY_DIALOG, TextInputEvent, TextInputView, ToastTone,
};

use self::env_editor::{EnvDraftList, EnvEditorTarget, GlobalEnvDraft, PasteEnvDialog};
use self::helpers::{custom_api_endpoint_placeholder, default_command_hint};
use self::model_edit_modal::ModelEditDialog;
use self::models_section::ModelsSectionCache;
use self::wizard_modal::AddProviderWizard;
#[cfg(test)]
use self::wizard_modal::WizardTemplate;
use super::ShellOverlayState;
use super::settings_dialog::SettingsSection;
use super::settings_helpers::{
    SETTINGS_SELECT_PRIORITY, observe_section_theme_and_locale, pick_single_path,
    probe_provider_and_warm_models, rounded_text_input,
};
use crate::app_state::{AppState, ProviderModelNotice};

const PROVIDERS_SELECT_PRIORITY: usize = SETTINGS_SELECT_PRIORITY;
const PROVIDERS_SUBMODAL_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG + 10;

const ACP_ICON_OPTIONS: &[(&str, ProviderLogo)] = &[
    ("antigravity", ProviderLogo::Antigravity),
    ("claudecode", ProviderLogo::ClaudeCode),
    ("codex", ProviderLogo::Codex),
    ("deepseek", ProviderLogo::DeepSeek),
    ("geminicli", ProviderLogo::GeminiCli),
    ("opencode", ProviderLogo::OpenCode),
    ("cursor", ProviderLogo::Cursor),
    ("githubcopilot", ProviderLogo::GitHubCopilot),
    ("kiro", ProviderLogo::Kiro),
    ("goose", ProviderLogo::Goose),
    ("amp", ProviderLogo::Amp),
    ("cline", ProviderLogo::Cline),
    ("roocode", ProviderLogo::RooCode),
    ("windsurf", ProviderLogo::Windsurf),
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum RailSelection {
    Provider(ProviderId),
    GlobalEnv,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ActiveSelectMenu {
    ApiProtocol,
    Permission,
    Model,
    Effort,
    EnvPreset(EnvEditorTarget),
    EnvRowType(EnvEditorTarget, String),
}

struct ProviderDraft {
    base: ProviderConfig,
    name_input: Entity<TextInputView>,
    binary_input: Entity<TextInputView>,
    dir_input: Entity<TextInputView>,
    api_endpoint_input: Entity<TextInputView>,
    api_key_input: Entity<TextInputView>,
    api_key_redacted: bool,
    api_key_revealed: bool,
    args_input: Entity<TextInputView>,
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
    active_select: Option<ActiveSelectMenu>,
    submodal: Option<ProvidersSubmodal>,
    probing_all: bool,
    has_probed_once: bool,
    _subscriptions: Vec<Subscription>,
}

impl ProviderDraft {
    pub(super) fn bump_preview_rev(&mut self) {
        self.preview_rev = self.preview_rev.wrapping_add(1);
    }

    fn custom_cache_ttl(&self, cx: &App) -> PromptCacheTtl {
        let minutes = self
            .cache_minutes_input
            .read(cx)
            .text()
            .trim()
            .parse::<u32>()
            .unwrap_or(DEFAULT_CUSTOM_CACHE_TTL_MINUTES)
            .clamp(PROMPT_CACHE_TTL_MIN_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES);

        PromptCacheTtl::Custom { minutes }
    }

    pub(super) fn sync_api_key_redaction(
        &mut self,
        redacted: bool,
        clear_value: bool,
        cx: &mut App,
    ) {
        let placeholder = if redacted {
            tr!(cx, "providers_page.env_redacted_placeholder")
        } else {
            tr!(cx, "providers_page.custom_api_key_placeholder")
        };

        self.api_key_redacted = redacted;
        self.api_key_revealed = false;

        let input = self.api_key_input.clone();

        input.update(cx, |view, cx| {
            if clear_value {
                view.set_value("", cx);
            }

            view.set_masked(true, cx);
            view.set_placeholder(placeholder, cx);
        });
    }
}

fn resolve_custom_api_config(
    endpoint: String,
    api_key: String,
    api_key_redacted: bool,
    protocol: Option<ProviderApiProtocol>,
) -> Option<ProviderApiConfig> {
    Some(if !api_key.is_empty() {
        ProviderApiConfig::with_plaintext_key(endpoint, api_key).with_protocol(protocol)
    } else {
        ProviderApiConfig::redacted(endpoint, api_key_redacted).with_protocol(protocol)
    })
    .filter(|cfg| !cfg.is_empty())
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

        let mut last_revs = {
            let s = store.read(cx);

            (
                s.settings_revision(),
                s.provider_model_notices_revision(),
                s.provider_status_revision(),
            )
        };

        let store_sub = cx.observe(&store, move |this, store, cx| {
            if !this
                .overlays
                .read(cx)
                .is_settings_section_active(super::settings_dialog::SettingsSection::Providers)
            {
                return;
            }

            let revs = {
                let s = store.read(cx);

                (
                    s.settings_revision(),
                    s.provider_model_notices_revision(),
                    s.provider_status_revision(),
                )
            };

            if revs == last_revs {
                return;
            }

            let settings_changed = revs.0 != last_revs.0;

            last_revs = revs;

            if settings_changed {
                this.sync_after_store_change(&store, cx);
            } else {
                cx.notify();
            }
        });

        let [theme_sub, locale_sub] =
            observe_section_theme_and_locale(&overlays, SettingsSection::Providers, cx);

        let quit_sub = cx.on_app_quit(|this, cx| {
            this.flush_pending_saves_in_app(None, cx, false, false);

            async {}
        });

        let panel_weak_on_close = cx.entity().downgrade();

        let window_closed_sub = cx.on_window_closed(move |cx, _window_id| {
            let panel_weak = panel_weak_on_close.clone();

            let _ = panel_weak_on_close.update(cx, |this, cx| {
                this.flush_pending_saves_in_app(Some(panel_weak), cx, false, false);
            });
        });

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
            active_select: None,
            submodal: None,
            probing_all: false,
            has_probed_once: false,
            _subscriptions: vec![
                store_sub,
                theme_sub,
                locale_sub,
                quit_sub,
                window_closed_sub,
            ],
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

        if !self.has_probed_once && !self.probing_all {
            self.has_probed_once = true;

            self.refresh_all_statuses(cx);
        }
    }

    pub fn has_active_submodal(&self) -> bool {
        self.submodal.is_some() || self.active_select.is_some()
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.active_select.take().is_some() {
            cx.notify();

            return true;
        }

        if self.submodal.take().is_some() {
            cx.notify();

            return true;
        }

        false
    }

    fn sync_after_store_change(&mut self, store: &Entity<AppState>, cx: &mut Context<Self>) {
        let providers = store.read(cx).providers().to_vec();
        let global_env = store.read(cx).global_env().to_vec();

        if let RailSelection::Provider(selected_id) = &self.selection {
            if let Some(stored) = providers.iter().find(|entry| &entry.id == selected_id) {
                let has_pending_edits = self
                    .provider_draft
                    .as_ref()
                    .is_some_and(|draft| draft.text_dirty || draft.env.dirty);

                if !has_pending_edits {
                    let existing_verify = self
                        .provider_draft
                        .as_ref()
                        .and_then(|draft| draft.verify_result.clone());

                    let existing_verifying = self
                        .provider_draft
                        .as_ref()
                        .is_some_and(|draft| draft.verifying);

                    let existing_refreshing = self
                        .provider_draft
                        .as_ref()
                        .is_some_and(|draft| draft.refreshing_models);

                    let existing_preset_index = self
                        .provider_draft
                        .as_ref()
                        .map_or(0, |draft| draft.env.selected_preset_index);

                    let needs_rebuild = self
                        .provider_draft
                        .as_ref()
                        .is_none_or(|draft| &draft.base != stored);

                    if needs_rebuild {
                        let mut next_draft = self.build_provider_draft(stored.clone(), cx);

                        next_draft.verify_result = existing_verify;
                        next_draft.verifying = existing_verifying;
                        next_draft.refreshing_models = existing_refreshing;
                        next_draft.env.selected_preset_index = existing_preset_index;

                        self.provider_draft = Some(next_draft);
                    }
                }
            } else if let Some(first) = providers.first().cloned() {
                self.selection = RailSelection::Provider(first.id.clone());
                self.provider_draft = Some(self.build_provider_draft(first, cx));
            } else {
                self.selection = RailSelection::GlobalEnv;
                self.provider_draft = None;
            }
        }

        if !self.global_env_draft.env.dirty && self.global_env_draft.last_saved != global_env {
            self.global_env_draft.env.rows =
                self.build_env_rows(&global_env, EnvEditorTarget::Global, cx);

            self.global_env_draft.last_saved = global_env;
        }

        cx.notify();
    }

    fn build_provider_draft(
        &mut self,
        provider: ProviderConfig,
        cx: &mut Context<Self>,
    ) -> ProviderDraft {
        self.models_cache = None;
        self.command_preview_cache = None;

        let (binary_val, dir_val, args_list) = match &provider.options {
            ProviderOptions::Antigravity(opts) => {
                (opts.binary_path.as_str(), "", opts.extra_args.as_slice())
            }
            ProviderOptions::Claude(opts) => (
                opts.binary_path.as_str(),
                opts.config_dir.as_str(),
                opts.extra_args.as_slice(),
            ),
            ProviderOptions::Codex(opts) => (
                opts.binary_path.as_str(),
                opts.home_path.as_str(),
                opts.extra_args.as_slice(),
            ),
            ProviderOptions::Dsh(opts) => (
                opts.binary_path.as_str(),
                opts.home_path.as_str(),
                opts.extra_args.as_slice(),
            ),
            ProviderOptions::Acp(opts) => (opts.command.as_str(), "", opts.args.as_slice()),
        };

        let binary_placeholder = tr!(
            cx,
            "providers_page.binary_placeholder",
            default = default_command_hint(&provider.options)
        );

        let dir_placeholder = tr!(cx, "providers_page.config_dir_placeholder");
        let args_placeholder = tr!(cx, "providers_page.args_placeholder");
        let name_placeholder = tr!(cx, "providers_page.display_name_placeholder");
        let search_placeholder = tr!(cx, "providers_page.search_models");
        let api_endpoint_placeholder = custom_api_endpoint_placeholder(&provider.options);
        let api_endpoint_val = provider.options.custom_api_endpoint().to_string();

        let api_key_val = provider
            .options
            .custom_api()
            .and_then(|api| api.plaintext_key())
            .map(str::to_string)
            .unwrap_or_default();

        let api_key_redacted = provider
            .options
            .custom_api()
            .is_some_and(ProviderApiConfig::is_redacted);

        let api_key_placeholder = if api_key_redacted {
            tr!(cx, "providers_page.env_redacted_placeholder")
        } else {
            tr!(cx, "providers_page.custom_api_key_placeholder")
        };

        let cache_minutes_text = match provider.prompt_cache_ttl {
            Some(PromptCacheTtl::Custom { minutes }) => minutes.to_string(),
            _ => DEFAULT_CUSTOM_CACHE_TTL_MINUTES.to_string(),
        };

        let name_input = rounded_text_input(name_placeholder, &provider.name, cx);
        let binary_input = rounded_text_input(binary_placeholder, binary_val, cx);
        let dir_input = rounded_text_input(dir_placeholder, dir_val, cx);
        let api_endpoint_input = rounded_text_input(api_endpoint_placeholder, api_endpoint_val, cx);

        let api_key_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(api_key_placeholder)
                .value(api_key_val)
                .masked(true)
        });

        let args_input = rounded_text_input(args_placeholder, format_shell_args(args_list), cx);
        let cache_minutes_input = rounded_text_input("15", cache_minutes_text, cx);

        let model_search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .placeholder(search_placeholder)
        });

        let mut subs = Vec::new();

        for input in [&name_input, &cache_minutes_input] {
            subs.push(cx.subscribe(input, |this, _input, event, cx| {
                if matches!(event, TextInputEvent::Changed(_))
                    && let Some(draft) = &mut this.provider_draft
                {
                    draft.text_dirty = true;

                    cx.notify();
                }
            }));
        }

        for input in [
            &binary_input,
            &dir_input,
            &api_endpoint_input,
            &api_key_input,
            &args_input,
        ] {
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
            name_input,
            binary_input,
            dir_input,
            api_endpoint_input,
            api_key_input,
            api_key_redacted,
            api_key_revealed: false,
            args_input,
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

    fn apply_text_inputs_to_options(
        draft: &ProviderDraft,
        options: &mut ProviderOptions,
        cx: &App,
    ) {
        let binary = draft.binary_input.read(cx).text().trim().to_string();
        let dir = draft.dir_input.read(cx).text().trim().to_string();
        let api_endpoint = draft.api_endpoint_input.read(cx).text().trim().to_string();
        let api_key = draft.api_key_input.read(cx).text().trim().to_string();

        let protocol = options.custom_api_protocol();

        let custom_api =
            resolve_custom_api_config(api_endpoint, api_key, draft.api_key_redacted, protocol);

        let args = parse_shell_args(draft.args_input.read(cx).text());

        match options {
            ProviderOptions::Antigravity(opts) => {
                opts.binary_path = binary;
                opts.extra_args = args;
                opts.custom_api = custom_api;
            }
            ProviderOptions::Claude(opts) => {
                opts.binary_path = binary;
                opts.config_dir = dir;
                opts.extra_args = args;
                opts.custom_api = custom_api;
            }
            ProviderOptions::Codex(opts) => {
                opts.binary_path = binary;
                opts.home_path = dir;
                opts.extra_args = args;
                opts.custom_api = custom_api;
            }
            ProviderOptions::Dsh(opts) => {
                opts.binary_path = binary;
                opts.home_path = dir;
                opts.extra_args = args;
                opts.custom_api = custom_api;
            }
            ProviderOptions::Acp(opts) => {
                opts.command = binary;
                opts.args = args;
                opts.custom_api = custom_api;
            }
        }
    }

    fn apply_text_inputs_to_config(draft: &ProviderDraft, config: &mut ProviderConfig, cx: &App) {
        let trimmed_name = draft.name_input.read(cx).text().trim().to_string();

        if !trimmed_name.is_empty() {
            config.name = trimmed_name;
        }

        Self::apply_text_inputs_to_options(draft, &mut config.options, cx);

        if let Some(PromptCacheTtl::Custom { .. }) = config.prompt_cache_ttl {
            config.prompt_cache_ttl = Some(draft.custom_cache_ttl(cx));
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

        Self::apply_text_inputs_to_options(draft, &mut options, cx);

        let provider_env = self.materialize_env_rows(&draft.env.rows, cx);

        let preview = build_command_preview_from_parts(
            &options,
            &provider_env,
            self.store.read(cx).global_env(),
        );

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

        Self::apply_text_inputs_to_config(draft, &mut config, cx);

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

        self.active_select = None;
        self.selection = RailSelection::Provider(provider_id);
        self.provider_draft = Some(self.build_provider_draft(provider, cx));

        cx.notify();
    }

    fn select_global_env(&mut self, cx: &mut Context<Self>) {
        if self.selection == RailSelection::GlobalEnv {
            return;
        }

        self.flush_pending_saves(cx);

        self.active_select = None;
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

        let bridge = self.store.read(cx).runtime().clone();
        let store = self.store.clone();
        let panel_weak = cx.entity().downgrade();

        bridge.probe_all_providers(cx, move |snapshots, async_cx| {
            store.update(async_cx, |store, cx| {
                store.apply_provider_statuses(snapshots, cx);
            });

            let _ = panel_weak.update(async_cx, |panel, cx| {
                panel.probing_all = false;

                cx.notify();
            });
        });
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

    fn set_active_select(&mut self, next: Option<ActiveSelectMenu>, cx: &mut Context<Self>) {
        if self.active_select != next {
            self.active_select = next;

            cx.notify();
        }
    }

    fn select_cache_ttl(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(draft) = &mut self.provider_draft else {
            return;
        };

        let next = match index {
            0 => None,
            1 => Some(PromptCacheTtl::FiveMinutes),
            2 => Some(PromptCacheTtl::OneHour),
            3 => Some(draft.custom_cache_ttl(cx)),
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

            Self::apply_text_inputs_to_config(draft, &mut updated, cx);

            let next_api = match updated.options.custom_api().cloned() {
                Some(cfg) => cfg.with_protocol(protocol),
                None => ProviderApiConfig::redacted("", false).with_protocol(protocol),
            };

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

        let has_dirty = self
            .provider_draft
            .as_ref()
            .is_some_and(|draft| draft.text_dirty || draft.env.dirty);

        if has_dirty {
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

        store.update(cx, |store, cx| {
            store.set_provider_models_refreshing(provider_id.clone(), true, cx);
            store.set_provider_model_notice(provider_id.clone(), None, cx);
        });

        bridge.refresh_provider_models_for_draft(draft_config, cx, move |outcome, async_cx| {
            match outcome {
                Ok(result) => {
                    let count = result.models.len();
                    let is_fallback = result.source == ModelDiscoverySource::HarnessCliFallback;

                    let notice = is_fallback.then(|| {
                        ProviderModelNotice::FallbackWarning(
                            result
                                .endpoint_error
                                .unwrap_or_else(|| "Unsupported model list endpoint".to_string()),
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
                        if is_fallback {
                            overlays.push_toast(
                                ToastTone::Warning,
                                tr!(cx, "providers_page.toast_models_fallback", count = count),
                                None,
                                cx,
                            );
                        } else if count > 0 {
                            overlays.push_toast(
                                ToastTone::Success,
                                tr!(cx, "providers_page.toast_models_updated", count = count),
                                None,
                                cx,
                            );
                        } else {
                            overlays.push_toast(
                                ToastTone::Info,
                                tr!(cx, "providers_page.toast_models_empty"),
                                None,
                                cx,
                            );
                        }
                    });
                }
                Err(error) => {
                    let notice = Some(ProviderModelNotice::FetchError(error.clone()));

                    store.update(async_cx, |store, cx| {
                        store.complete_provider_models_refresh(target_id.clone(), None, notice, cx);
                    });

                    overlays.update(async_cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "providers_page.toast_models_failed"),
                            Some(SharedString::from(error)),
                            cx,
                        );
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
        });
    }

    fn persist_provider_config_in_app(
        &mut self,
        panel: Option<gpui::WeakEntity<Self>>,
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

        cx.spawn(async move |cx| match task.await {
            Ok(saved) => {
                let provider_id = saved.id.clone();

                let runtime_changed = submitted_new_api_key
                    || previous_base
                        .as_ref()
                        .is_none_or(|prev| !is_provider_runtime_equal(prev, &saved));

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
            Err(error) => {
                if show_errors {
                    overlays.update(cx, |overlays, cx| {
                        let title = tr!(cx, "providers_page.toast_error");
                        let detail = Some(SharedString::from(error.to_string()));

                        overlays.push_toast(ToastTone::Error, title, detail, cx);
                    });
                }
            }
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
        panel: Option<gpui::WeakEntity<Self>>,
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

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(ToastTone::Error, msg, None, cx);
                });
            }

            let save_env = env_dirty && !env_invalid;

            if text_dirty || save_env {
                let mut restore_empty_name: Option<(Entity<TextInputView>, String)> = None;

                let next_config = self.provider_draft.as_ref().map(|draft| {
                    let mut config = draft.base.clone();

                    if text_dirty {
                        if draft.name_input.read(cx).text().trim().is_empty() {
                            restore_empty_name =
                                Some((draft.name_input.clone(), draft.base.name.clone()));
                        }

                        Self::apply_text_inputs_to_config(draft, &mut config, cx);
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
                        if text_dirty {
                            draft.text_dirty = false;
                        }

                        if save_env {
                            draft.env.dirty = false;
                        }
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

                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(ToastTone::Error, msg, None, cx);
                    });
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
                Err(error) => {
                    this.push_error_toast(
                        tr!(cx, "providers_page.toast_error"),
                        Some(SharedString::from(error.to_string())),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn set_as_default_provider(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        if let Err(error) = self.store.update(cx, |store, cx| {
            store.set_default_provider_id(provider_id, cx)
        }) {
            self.push_error_toast(
                tr!(cx, "providers_page.toast_error"),
                Some(SharedString::from(error.to_string())),
                cx,
            );
        }
    }

    fn confirm_reset_provider(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        self.submodal = None;

        match self.store.update(cx, |store, cx| {
            store.reset_builtin_provider(&provider_id, cx)
        }) {
            Ok(restored) => {
                self.provider_draft = Some(self.build_provider_draft(restored, cx));

                self.push_toast(
                    ToastTone::Success,
                    tr!(cx, "providers_page.toast_reset"),
                    None,
                    cx,
                );

                cx.notify();
            }
            Err(error) => {
                self.push_error_toast(
                    tr!(cx, "providers_page.toast_error"),
                    Some(SharedString::from(error.to_string())),
                    cx,
                );
            }
        }
    }

    fn confirm_delete_provider(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        self.submodal = None;

        match self
            .store
            .update(cx, |store, cx| store.delete_provider(&provider_id, cx))
        {
            Ok(()) => {
                if let Some(first) = self.store.read(cx).providers().first().cloned() {
                    self.selection = RailSelection::Provider(first.id.clone());
                    self.provider_draft = Some(self.build_provider_draft(first, cx));
                } else {
                    self.selection = RailSelection::GlobalEnv;
                    self.provider_draft = None;
                }

                self.push_toast(
                    ToastTone::Success,
                    tr!(cx, "providers_page.toast_deleted"),
                    None,
                    cx,
                );

                cx.notify();
            }
            Err(error) => {
                self.push_error_toast(
                    tr!(cx, "providers_page.toast_error"),
                    Some(SharedString::from(error.to_string())),
                    cx,
                );
            }
        }
    }

    fn browse_directory_for_input(
        &self,
        input: Entity<TextInputView>,
        prompt_label: SharedString,
        save_immediately: bool,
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
                    let display = chosen.to_string_lossy();

                    if save_immediately {
                        let Some(draft) = &mut panel.provider_draft else {
                            return;
                        };

                        // A new draft can have the same provider ID after switching away and back.
                        if draft.dir_input != input
                            || !matches!(&panel.selection, RailSelection::Provider(id) if *id == draft.base.id)
                        {
                            return;
                        }

                        input.update(cx, |view, cx| view.set_value(&display, cx));

                        if draft.base.options.config_dir() == Some(display.as_ref()) {
                            return;
                        }

                        draft.base.options.set_config_dir(display.into_owned());
                        draft.bump_preview_rev();
                        panel.save_discrete_provider_change(cx);
                    } else if let Some(ProvidersSubmodal::AddProvider(wizard)) = &panel.submodal
                        && wizard.dir_input == input && input.read(cx).text() != display
                    {
                        input.update(cx, |view, cx| view.set_value(&display, cx));

                        cx.notify();
                    }
                });
            },
        );
    }

    fn push_toast(
        &self,
        tone: ToastTone,
        title: SharedString,
        detail: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.overlays.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }

    fn push_error_toast(
        &self,
        title: SharedString,
        detail: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.push_toast(ToastTone::Error, title, detail, cx);
    }

    // --- Render Sections ---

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
        let target = match self.selection {
            RailSelection::Provider(_) => EnvEditorTarget::Provider,
            RailSelection::GlobalEnv => EnvEditorTarget::Global,
        };

        self.set_selected_env_preset_index(target, index, cx);
    }

    #[cfg(test)]
    pub(crate) fn add_selected_env_preset_for_test(&mut self, cx: &mut Context<Self>) {
        let target = match self.selection {
            RailSelection::Provider(_) => EnvEditorTarget::Provider,
            RailSelection::GlobalEnv => EnvEditorTarget::Global,
        };

        self.add_selected_env_preset(target, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_env_row_unset_for_test(
        &mut self,
        row_id: &str,
        unset: bool,
        cx: &mut Context<Self>,
    ) {
        let target = match self.selection {
            RailSelection::Provider(_) => EnvEditorTarget::Provider,
            RailSelection::GlobalEnv => EnvEditorTarget::Global,
        };

        self.set_env_row_unset(target, row_id, unset, cx);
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
        let target = match self.selection {
            RailSelection::Provider(_) => EnvEditorTarget::Provider,
            RailSelection::GlobalEnv => EnvEditorTarget::Global,
        };

        self.apply_dotenv_text(target, raw, cx);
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
    pub(crate) fn set_api_endpoint_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self
            .provider_draft
            .as_ref()
            .map(|d| d.api_endpoint_input.clone());

        Self::replace_input_for_test(input, value, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_api_key_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self
            .provider_draft
            .as_ref()
            .map(|d| d.api_key_input.clone());

        Self::replace_input_for_test(input, value, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_binary_path_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.provider_draft.as_ref().map(|d| d.binary_input.clone());

        Self::replace_input_for_test(input, value, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_display_name_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.provider_draft.as_ref().map(|d| d.name_input.clone());

        Self::replace_input_for_test(input, value, window, cx);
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
                .update(cx, |input, cx| input.set_value(new_name, cx));

            dialog
                .slug_input
                .update(cx, |input, cx| input.set_value(new_slug, cx));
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

        if let Some(preset) = ACP_PRESETS.iter().find(|entry| entry.id == preset_id) {
            self.select_wizard_template(WizardTemplate::Acp(preset), cx);
        }

        if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut self.submodal {
            wizard
                .name_input
                .update(cx, |input, cx| input.set_value(custom_name, cx));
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
        .detail_padding(px(20.0), px(18.0))
        .on_detail_mouse_down(cx.listener(|this, _event, _window, cx| {
            if this.active_select.take().is_some() {
                cx.notify();
            }
        }));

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
    use nmd_storage::provider::CustomModelEntry;
    use tempfile::TempDir;

    use super::*;
    use crate::app_runtime::AppRuntime;
    use crate::views::test_support::{init_test_app, mount_main_view};

    #[gpui::test]
    async fn provider_default_reselection_skips_save_and_preserves_unset_fields(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let panel = view.read_with(cx, |v, app| {
            v.settings_dialog()
                .read(app)
                .providers_panel_for_test()
                .clone()
        });

        let count = Rc::new(Cell::new(0));
        let observed = count.clone();

        let _sub =
            cx.update(|_, app| app.observe(&panel, move |_, _| observed.set(observed.get() + 1)));

        panel.update(cx, |p, cx| {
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

        panel.update(cx, |p, cx| {
            p.active_select = Some(ActiveSelectMenu::Permission);

            p.select_model_default(&None, |s| &mut s.default_mode, cx);

            assert!(p.active_select.is_none());
        });

        assert_eq!(count.get(), 1);

        panel.update(cx, |p, cx| {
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

        assert_eq!(count.get(), 2);
    }

    #[test]
    fn resolve_custom_api_config_handles_unmodified_cleared_overwritten_and_redacted() {
        // 1. Unmodified empty stays None.
        assert_eq!(
            resolve_custom_api_config(String::new(), String::new(), false, None),
            None
        );

        // 2. Preserved redacted key keeps redacted flag without plaintext key.
        let preserved =
            resolve_custom_api_config("https://proxy.example".into(), String::new(), true, None)
                .expect("redacted config preserved");

        assert!(preserved.is_redacted());
        assert!(preserved.plaintext_key().is_none());
        assert_eq!(preserved.endpoint, "https://proxy.example");

        // 3. Overwriting with a plaintext key replaces redaction and preserves protocol.
        let overwritten = resolve_custom_api_config(
            "https://proxy.example".into(),
            "sk-new".into(),
            true,
            Some(ProviderApiProtocol::Anthropic),
        )
        .expect("plaintext config");

        assert_eq!(overwritten.plaintext_key(), Some("sk-new"));
        assert!(!overwritten.is_redacted());
        assert_eq!(overwritten.protocol, Some(ProviderApiProtocol::Anthropic));

        // 4. Clearing a redacted key drops redaction while keeping endpoint (or None if empty).
        let cleared_keep_ep =
            resolve_custom_api_config("https://proxy.example".into(), String::new(), false, None)
                .expect("endpoint kept");

        assert!(!cleared_keep_ep.is_redacted());
        assert!(cleared_keep_ep.plaintext_key().is_none());

        assert_eq!(
            resolve_custom_api_config(String::new(), String::new(), false, None),
            None
        );
    }

    #[gpui::test]
    async fn late_directory_pick_does_not_modify_a_replacement_provider_draft(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, visual_cx) = mount_main_view(runtime, cx);

        let (store, panel) = view.read_with(visual_cx, |view, cx| {
            (
                view.state().clone(),
                view.settings_dialog()
                    .read(cx)
                    .providers_panel_for_test()
                    .clone(),
            )
        });

        let claude = ProviderId::from("claude");
        let codex = ProviderId::from("codex");
        let before = store.read_with(visual_cx, |s, _| s.providers_revision());

        for switch_back in [false, true] {
            let input = visual_cx.update(|window, cx| {
                panel.update(cx, |p, cx| {
                    p.select_provider(claude.clone(), cx);

                    let input = p.provider_draft.as_ref().unwrap().dir_input.clone();

                    p.browse_directory_for_input(input.clone(), "Config".into(), true, window, cx);
                    p.select_provider(codex.clone(), cx);

                    if switch_back {
                        p.select_provider(claude.clone(), cx);
                    }

                    input
                })
            });

            visual_cx.simulate_path_prompt_response(|_| Some(vec![dir.path().join("claude-home")]));
            visual_cx.run_until_parked();

            panel.read_with(visual_cx, |p, cx| {
                let draft = p.provider_draft.as_ref().unwrap();

                assert_ne!(draft.dir_input, input);
                assert!(input.read(cx).text().is_empty());
                assert_eq!(draft.base.options.config_dir(), Some(""));
                assert!(draft.dir_input.read(cx).text().is_empty());
            });

            assert_eq!(
                store.read_with(visual_cx, |s, _| s.providers_revision()),
                before
            );
        }
    }

    #[gpui::test]
    async fn provider_panel_path_cancel_save_failure_redacted_clear_and_unset_roundtrip(
        cx: &mut TestAppContext,
    ) {
        use crate::views::settings_dialog::SettingsSection;
        use crate::views::test_support::pump_until;

        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, visual_cx) = mount_main_view(runtime, cx);

        let (store, overlays, settings_dialog, panel) = view.read_with(visual_cx, |v, app| {
            let dlg = v.settings_dialog().clone();

            (
                v.state().clone(),
                v.overlays().clone(),
                dlg.clone(),
                dlg.read(app).providers_panel_for_test().clone(),
            )
        });

        overlays.update(visual_cx, |o, cx| o.open_settings(cx));

        settings_dialog.update(visual_cx, |dlg, cx| {
            dlg.set_section_for_test(SettingsSection::Providers, cx);
        });

        visual_cx.run_until_parked();

        let claude_id = ProviderId::from("claude");

        panel.update(visual_cx, |p, cx| p.select_provider(claude_id.clone(), cx));
        visual_cx.run_until_parked();

        // 1. Reselecting the active provider with uncommitted text keeps draft & avoids extra notify.
        visual_cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.set_binary_path_input_for_test("/custom/claude", window, cx);
            });
        });

        visual_cx.run_until_parked();

        let notify_count = Rc::new(Cell::new(0));
        let observed = notify_count.clone();

        let _sub = visual_cx
            .update(|_, cx| cx.observe(&panel, move |_, _| observed.set(observed.get() + 1)));

        panel.update(visual_cx, |p, cx| p.select_provider(claude_id.clone(), cx));

        assert_eq!(notify_count.get(), 0);

        panel.read_with(visual_cx, |p, cx| {
            let draft = p.provider_draft.as_ref().unwrap();

            assert!(draft.text_dirty);
            assert_eq!(draft.binary_input.read(cx).text(), "/custom/claude");
        });

        // 2. Canceling config-dir browse leaves dir_input & store untouched; picking persists it.
        let dir_input = panel.read_with(visual_cx, |p, _| {
            p.provider_draft.as_ref().unwrap().dir_input.clone()
        });

        let rev_before = store.read_with(visual_cx, |s, _| s.settings_revision());

        visual_cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.browse_directory_for_input(dir_input.clone(), "Config".into(), true, window, cx);
            });
        });

        assert!(visual_cx.did_prompt_for_paths());

        visual_cx.simulate_path_prompt_response(|_| None);
        visual_cx.run_until_parked();

        assert!(dir_input.read_with(visual_cx, |i, _| i.text().is_empty()));
        assert_eq!(
            store.read_with(visual_cx, |s, _| s.settings_revision()),
            rev_before
        );

        let chosen_cfg = dir.path().join("claude-home");

        visual_cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.browse_directory_for_input(dir_input.clone(), "Config".into(), true, window, cx);
            });
        });

        assert!(visual_cx.did_prompt_for_paths());

        visual_cx.simulate_path_prompt_response({
            let chosen = chosen_cfg.clone();

            move |_| Some(vec![chosen])
        });

        assert!(
            pump_until(visual_cx, |vcx| {
                store.read_with(vcx, |s, _| {
                    matches!(
                        s.provider_by_id(&claude_id).map(|p| &p.options),
                        Some(ProviderOptions::Claude(opts))
                            if opts.config_dir == chosen_cfg.to_string_lossy()
                    )
                })
            })
            .await,
            "confirming directory browse must persist config_dir"
        );

        // 3. Redacted API key save -> clear roundtrip.
        visual_cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.set_api_endpoint_input_for_test("https://api.example", window, cx);
                p.set_api_key_input_for_test("sk-secret-roundtrip", window, cx);
            });
        });

        panel.update(visual_cx, |p, cx| p.flush_pending_saves(cx));

        assert!(
            pump_until(visual_cx, |vcx| {
                panel.read_with(vcx, |p, _| {
                    p.provider_draft
                        .as_ref()
                        .is_some_and(|d| d.api_key_redacted)
                })
            })
            .await,
            "saving custom API key must mark draft redacted"
        );

        panel.update(visual_cx, |p, cx| {
            if let Some(draft) = &mut p.provider_draft {
                draft.sync_api_key_redaction(false, true, cx);

                draft.text_dirty = true;
            }

            p.flush_pending_saves(cx);
        });

        assert!(
            pump_until(visual_cx, |vcx| {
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
        panel.update(visual_cx, |p, cx| {
            p.import_dotenv_for_test("MY_FLAG=initial", cx);
        });

        assert!(
            pump_until(visual_cx, |vcx| {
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

        let row_id = panel.read_with(visual_cx, |p, _| {
            p.provider_env_row_ids_for_test()[0].clone()
        });

        panel.update(visual_cx, |p, cx| {
            p.set_env_row_unset_for_test(&row_id, true, cx);
        });

        assert!(
            pump_until(visual_cx, |vcx| {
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
        panel.update(visual_cx, |p, cx| {
            p.select_provider(ProviderId::from("codex"), cx);
            p.select_provider(claude_id.clone(), cx);
        });

        visual_cx.run_until_parked();

        let rebuilt_row_id = panel.read_with(visual_cx, |p, _| {
            let row = &p.provider_draft.as_ref().unwrap().env.rows[0];

            assert!(row.unset);

            row.id.clone()
        });

        panel.update(visual_cx, |p, cx| {
            p.set_env_row_unset_for_test(&rebuilt_row_id, false, cx);
        });

        assert!(
            pump_until(visual_cx, |vcx| {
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
        panel.update(visual_cx, |p, cx| {
            p.add_env_row(EnvEditorTarget::Provider, None, cx);

            let row = p.provider_draft.as_mut().unwrap().env.rows.last().unwrap();

            row.name_input
                .update(cx, |input, cx| input.set_value("123-INVALID", cx));

            p.provider_draft.as_mut().unwrap().env.dirty = true;

            p.flush_pending_saves(cx);
        });

        visual_cx.run_until_parked();

        panel.read_with(visual_cx, |p, _| {
            assert!(p.provider_draft.as_ref().unwrap().env.dirty);
        });

        assert_eq!(
            overlays.read_with(visual_cx, |o, cx| o
                .toasts
                .read(cx)
                .entries()
                .back()
                .map(|e| e.tone)),
            Some(ToastTone::Error)
        );
        assert!(store.read_with(visual_cx, |s, _| {
            s.provider_by_id(&claude_id)
                .is_some_and(|p| !p.env.iter().any(|e| e.name == "123-INVALID"))
        }));
    }

    #[gpui::test]
    async fn models_section_and_wizard_reuse_cached_catalog_across_renders_and_search(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let panel = view.read_with(cx, |v, app| {
            v.settings_dialog()
                .read(app)
                .providers_panel_for_test()
                .clone()
        });

        let (rows_ptr_before, initial_count) = panel.update(cx, |p, cx| {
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
        panel.update(cx, |p, cx| {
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
        panel.update(cx, |p, cx| {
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
        panel.update(cx, |p, cx| {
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
        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let panel = view.read_with(cx, |v, app| {
            v.settings_dialog()
                .read(app)
                .providers_panel_for_test()
                .clone()
        });

        // 1. Command preview stays cached when editing non-launch fields (e.g. display name)
        // and updates when launch-affecting fields (e.g. args) change.
        let initial_preview = panel.update(cx, |p, cx| {
            p.ensure_command_preview_cache(cx);

            p.command_preview_cache
                .as_ref()
                .unwrap()
                .preview_text
                .clone()
        });

        let (name_input, args_input) = panel.read_with(cx, |p, _| {
            let draft = p.provider_draft.as_ref().unwrap();

            (draft.name_input.clone(), draft.args_input.clone())
        });

        cx.update(|window, app| {
            name_input.update(app, |input, cx| {
                EntityInputHandler::replace_text_in_range(input, None, " Renamed", window, cx);
            });
        });

        cx.run_until_parked();

        panel.update(cx, |p, cx| {
            let rev_before = p.command_preview_cache.as_ref().unwrap().draft_preview_rev;

            p.ensure_command_preview_cache(cx);

            let cache = p.command_preview_cache.as_ref().unwrap();

            assert_eq!(cache.draft_preview_rev, rev_before);
            assert_eq!(cache.preview_text, initial_preview);
        });

        cx.update(|window, app| {
            args_input.update(app, |input, cx| {
                EntityInputHandler::replace_text_in_range(input, None, "--verbose", window, cx);
            });
        });

        cx.run_until_parked();

        panel.update(cx, |p, cx| {
            p.ensure_command_preview_cache(cx);

            let cache = p.command_preview_cache.as_ref().unwrap();

            assert!(cache.preview_text.contains("--verbose"));
        });

        // 2. Paste-env modal parses dotenv off the UI thread and consumes cached entries on import.
        let textarea = panel.update(cx, |p, cx| {
            p.open_paste_env_modal(EnvEditorTarget::Provider, cx);

            let ProvidersSubmodal::PasteEnv(dialog) = p.submodal.as_ref().unwrap() else {
                panic!("expected paste env modal");
            };

            dialog.textarea.clone()
        });

        cx.update(|window, app| {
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

        cx.run_until_parked();

        panel.update(cx, |p, cx| {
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
        use std::cell::Cell;
        use std::rc::Rc;

        init_test_app(cx);

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let panel = view.read_with(cx, |v, app| {
            v.settings_dialog()
                .read(app)
                .providers_panel_for_test()
                .clone()
        });

        let notify_count = Rc::new(Cell::new(0usize));
        let counter = Rc::clone(&notify_count);

        let _sub = cx.update(|_window, app| {
            app.observe(&panel, move |_, _| {
                counter.set(counter.get() + 1);
            })
        });

        panel.update(cx, |p, cx| {
            p.flush_pending_saves(cx);
        });

        assert_eq!(notify_count.get(), 0);
    }
}
