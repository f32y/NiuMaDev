//! Full-stack `Settings -> Agent -> Providers` management view supporting native multi-profile
//! drivers, 11 ACP presets, live CLI verification, model catalog curation, prompt cache TTL,
//! and encrypted per-provider + global environment variables.

use std::collections::{HashMap, HashSet};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, AppContext, ClickEvent, ClipboardItem, Context, Entity, FontWeight,
    InteractiveElement, IntoElement, MouseButton, ParentElement, PathPromptOptions, Pixels, Point,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, px,
};
#[cfg(test)]
use gpui::{EntityInputHandler, point};
use nmd_protocol::id::ProviderId;
use nmd_protocol::provider::{
    ACP_PRESETS, AcpPreset, AcpProviderOptions, AntigravityProviderOptions, ClaudeProviderOptions,
    CodexProviderOptions, CustomModelEntry, DEFAULT_CUSTOM_CACHE_TTL_MINUTES, DshProviderOptions,
    ModelOptionDescriptor, ModelThoughtLevelSpec, ModelThoughtLevelsPolicy,
    PROMPT_CACHE_TTL_MAX_MINUTES, PROMPT_CACHE_TTL_MIN_MINUTES, PromptCacheTtl, ProviderApiConfig,
    ProviderConfig, ProviderEnvVar, ProviderKind, ProviderModelSettings, ProviderOptions,
    ProviderStatusSnapshot, ProviderStatusState, STANDARD_THOUGHT_LEVELS, ThoughtLevelOption,
    format_thought_level_label, is_valid_provider_env_name, thought_level_sort_rank,
};
use nmd_runtime::dsh::normalize::DSH_DEFAULT_COMMAND;
use nmd_runtime::provider_ops::{
    build_command_preview, default_mode_option_for_provider, format_shell_args,
    is_provider_runtime_equal, is_sensitive_env_name, parse_dotenv, parse_shell_args,
    provider_custom_api_env_names, resolve_provider_default_mode,
};
use nmd_runtime::thought_level_memory::is_thought_level_option_id;
use nmd_ui::{
    ActiveTheme, Badge, Banner, Button, Checkbox, ConfirmDialog, Disableable, Divider, Icon,
    IconButton, IconName, ModalDialog, OVERLAY_PRIORITY_DIALOG, ProviderIcon, ProviderLogo,
    Scrollbar, SegmentOption, SegmentedControl, Select, SelectAlign, SelectOption, Selectable,
    SettingGroup, SettingRow, Spinner, StatusDot, TextAreaView, TextInputEvent, TextInputView,
    Theme, ToastTone, ToggleSwitch, UiLocale, UiSize, UiTone, tr,
};
use uuid::Uuid;

use super::ShellOverlayState;
use super::composer_view::is_full_access_mode;
use crate::app_store::{AppStore, format_relative_time};
use crate::runtime_bridge::now_ms;

const PROVIDERS_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG + 5;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnvEditorTarget {
    Provider,
    Global,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ActiveSelectMenu {
    Permission,
    Model,
    Effort,
    EnvPreset(EnvEditorTarget),
    EnvRowType(EnvEditorTarget, String),
}

struct EnvRowDraft {
    id: String,
    name_input: Entity<TextInputView>,
    value_input: Entity<TextInputView>,
    enabled: bool,
    sensitive: bool,
    unset: bool,
    redacted: bool,
    revealed: bool,
    _subs: Vec<Subscription>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelThoughtPolicyMode {
    Inherit,
    Custom,
    Disabled,
}

impl ModelThoughtPolicyMode {
    const ALL: [Self; 3] = [Self::Inherit, Self::Custom, Self::Disabled];

    fn index(self) -> usize {
        match self {
            Self::Inherit => 0,
            Self::Custom => 1,
            Self::Disabled => 2,
        }
    }

    fn from_index(index: usize) -> Self {
        Self::ALL.get(index).copied().unwrap_or(Self::Inherit)
    }
}

struct ModelEditDialog {
    editing_slug: Option<String>,
    is_discovered: bool,
    preserved_options: Option<Vec<ModelOptionDescriptor>>,
    discovered_efforts: Vec<ThoughtLevelOption>,
    name_input: Entity<TextInputView>,
    slug_input: Entity<TextInputView>,
    thought_mode: ModelThoughtPolicyMode,
    custom_levels: Vec<ThoughtLevelOption>,
    default_level: Option<String>,
    default_level_select_open: bool,
    custom_value_input: Entity<TextInputView>,
    custom_label_input: Entity<TextInputView>,
    custom_add_error: Option<SharedString>,
    scroll_handle: ScrollHandle,
    _subs: Vec<Subscription>,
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
    env_rows: Vec<EnvRowDraft>,
    selected_env_preset_index: usize,
    text_dirty: bool,
    env_dirty: bool,
    verifying: bool,
    verify_result: Option<ProviderStatusSnapshot>,
    refreshing_models: bool,
    _subs: Vec<Subscription>,
}

struct GlobalEnvDraft {
    rows: Vec<EnvRowDraft>,
    last_saved: Vec<ProviderEnvVar>,
    selected_preset_index: usize,
    dirty: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WizardStep {
    ChooseTemplate,
    Configure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WizardTemplate {
    Native(ProviderKind),
    Acp(&'static AcpPreset),
}

struct AddProviderWizard {
    step: WizardStep,
    template: Option<WizardTemplate>,
    search_input: Entity<TextInputView>,
    name_input: Entity<TextInputView>,
    binary_input: Entity<TextInputView>,
    dir_input: Entity<TextInputView>,
    api_endpoint_input: Entity<TextInputView>,
    api_key_input: Entity<TextInputView>,
    args_input: Entity<TextInputView>,
    verifying: bool,
    verify_result: Option<ProviderStatusSnapshot>,
    scroll_handle: ScrollHandle,
    _subs: Vec<Subscription>,
}

struct PasteEnvDialog {
    target: EnvEditorTarget,
    textarea: Entity<TextAreaView>,
    _sub: Subscription,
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

struct ResolvedModelRow {
    slug: String,
    name: String,
    is_discovered: bool,
    is_favorite: bool,
    is_hidden: bool,
    options: Option<Vec<ModelOptionDescriptor>>,
}

#[derive(Clone, Debug)]
struct DraggedModelItem {
    slug: String,
    name: String,
    is_favorite: bool,
    group_index: usize,
}

struct DraggedModelPreview {
    name: String,
    slug: String,
    cursor_offset: Point<Pixels>,
}

impl Render for DraggedModelPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let show_slug = !self.name.eq_ignore_ascii_case(&self.slug);

        let mut pill = div()
            .flex()
            .items_baseline()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.accent_border)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .child(
                div()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(self.name.clone()),
            );

        if show_slug {
            pill = pill.child(
                div()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(10.5))
                    .text_color(theme.fg_muted)
                    .child(self.slug.clone()),
            );
        }

        // Offset by the grab point so the floating pill follows directly next to the pointer
        // regardless of where horizontally along the row the drag began.
        div()
            .pl(self.cursor_offset.x + px(12.0))
            .pt(self.cursor_offset.y + px(8.0))
            .child(pill)
    }
}

/// Master-detail Providers settings panel mounted inside `SettingsDialog` under `Agent -> Providers`.
pub(crate) struct ProvidersSettingsPanel {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    rail_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    selection: RailSelection,
    provider_draft: Option<ProviderDraft>,
    global_env_draft: GlobalEnvDraft,
    active_select: Option<ActiveSelectMenu>,
    submodal: Option<ProvidersSubmodal>,
    probing_all: bool,
    has_probed_once: bool,
    _subscriptions: Vec<Subscription>,
}

impl ProvidersSettingsPanel {
    pub fn new(
        store: Entity<AppStore>,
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

        let store_sub = cx.observe(&store, |this, store, cx| {
            this.sync_after_store_change(&store, cx);
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        let quit_sub = cx.on_app_quit(|this, cx| {
            this.flush_pending_saves_in_app(cx, false, false);

            async {}
        });

        let panel_weak_on_close = cx.entity().downgrade();

        let window_closed_sub = cx.on_window_closed(move |cx, _window_id| {
            let _ = panel_weak_on_close.update(cx, |this, cx| {
                this.flush_pending_saves_in_app(cx, false, false);
            });
        });

        // Flush pending text edits if the panel entity is released directly.
        cx.on_release(|this, cx| {
            this.flush_pending_saves_in_app(cx, false, false);
        })
        .detach();

        let mut panel = Self {
            store,
            overlays,
            rail_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            selection,
            provider_draft: None,
            global_env_draft: GlobalEnvDraft {
                rows: Vec::new(),
                last_saved: Vec::new(),
                selected_preset_index: 0,
                dirty: false,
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
            rows: panel.build_env_rows(&initial_global_env, EnvEditorTarget::Global, cx),
            last_saved: initial_global_env,
            selected_preset_index: 0,
            dirty: false,
        };

        panel
    }

    /// Triggered when `Settings -> Agent -> Providers` becomes visible.
    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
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

    fn sync_after_store_change(&mut self, store: &Entity<AppStore>, cx: &mut Context<Self>) {
        let providers = store.read(cx).providers().to_vec();
        let global_env = store.read(cx).global_env().to_vec();

        if let RailSelection::Provider(selected_id) = &self.selection {
            if let Some(stored) = providers.iter().find(|entry| &entry.id == selected_id) {
                let has_pending_edits = self
                    .provider_draft
                    .as_ref()
                    .is_some_and(|draft| draft.text_dirty || draft.env_dirty);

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
                        .map_or(0, |draft| draft.selected_env_preset_index);

                    let needs_rebuild = self
                        .provider_draft
                        .as_ref()
                        .is_none_or(|draft| &draft.base != stored);

                    if needs_rebuild {
                        let mut next_draft = self.build_provider_draft(stored.clone(), cx);

                        next_draft.verify_result = existing_verify;
                        next_draft.verifying = existing_verifying;
                        next_draft.refreshing_models = existing_refreshing;
                        next_draft.selected_env_preset_index = existing_preset_index;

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

        if !self.global_env_draft.dirty && self.global_env_draft.last_saved != global_env {
            self.global_env_draft.rows =
                self.build_env_rows(&global_env, EnvEditorTarget::Global, cx);

            self.global_env_draft.last_saved = global_env;
        }

        cx.notify();
    }

    fn build_provider_draft(
        &self,
        provider: ProviderConfig,
        cx: &mut Context<Self>,
    ) -> ProviderDraft {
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
            .map(|api| api.api_key.clone())
            .unwrap_or_default();

        let api_key_redacted = provider
            .options
            .custom_api()
            .is_some_and(|api| api.api_key_redacted == Some(true) && api.api_key.is_empty());

        let api_key_placeholder = if api_key_redacted {
            tr!(cx, "providers_page.env_redacted_placeholder")
        } else {
            tr!(cx, "providers_page.custom_api_key_placeholder")
        };

        let cache_minutes_text = match provider.prompt_cache_ttl {
            Some(PromptCacheTtl::Custom { minutes }) => minutes.to_string(),
            _ => DEFAULT_CUSTOM_CACHE_TTL_MINUTES.to_string(),
        };

        let name_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(name_placeholder)
                .value(&provider.name)
        });

        let binary_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(binary_placeholder)
                .value(binary_val)
        });

        let dir_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(dir_placeholder)
                .value(dir_val)
        });

        let api_endpoint_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(api_endpoint_placeholder)
                .value(api_endpoint_val)
        });

        let api_key_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(api_key_placeholder)
                .value(api_key_val)
                .masked(true)
        });

        let args_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(args_placeholder)
                .value(format_shell_args(args_list))
        });

        let cache_minutes_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder("15")
                .value(cache_minutes_text)
        });

        let model_search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .placeholder(search_placeholder)
        });

        let mut subs = Vec::new();

        for input in [
            &name_input,
            &binary_input,
            &dir_input,
            &api_endpoint_input,
            &api_key_input,
            &args_input,
            &cache_minutes_input,
        ] {
            subs.push(cx.subscribe(input, |this, _input, event, cx| {
                if matches!(event, TextInputEvent::Changed(_))
                    && let Some(draft) = &mut this.provider_draft
                {
                    draft.text_dirty = true;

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
            env_rows,
            selected_env_preset_index: 0,
            text_dirty: false,
            env_dirty: false,
            verifying: false,
            verify_result: None,
            refreshing_models: false,
            _subs: subs,
        }
    }

    fn build_env_rows(
        &self,
        entries: &[ProviderEnvVar],
        target: EnvEditorTarget,
        cx: &mut Context<Self>,
    ) -> Vec<EnvRowDraft> {
        entries
            .iter()
            .map(|entry| self.create_env_row_draft(entry, target, cx))
            .collect()
    }

    fn create_env_row_draft(
        &self,
        entry: &ProviderEnvVar,
        target: EnvEditorTarget,
        cx: &mut Context<Self>,
    ) -> EnvRowDraft {
        let unset = entry.unset == Some(true);
        let redacted = entry.redacted == Some(true) && entry.value.is_empty();
        let name_placeholder = tr!(cx, "providers_page.env_name_placeholder");

        let value_placeholder = if unset {
            tr!(cx, "providers_page.env_unset_placeholder")
        } else if redacted {
            tr!(cx, "providers_page.env_redacted_placeholder")
        } else {
            tr!(cx, "providers_page.env_value_placeholder")
        };

        let name_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(name_placeholder)
                .value(&entry.name)
        });

        let value_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(value_placeholder)
                .value(&entry.value)
                .masked(entry.sensitive && !unset)
                .disabled(unset)
        });

        let row_id = if entry.id.trim().is_empty() {
            format!("env-{}", Uuid::new_v4())
        } else {
            entry.id.clone()
        };

        let row_id_name = row_id.clone();

        let sub_name = cx.subscribe(&name_input, move |this, _input, event, cx| {
            if let TextInputEvent::Changed(next_name) = event {
                this.mark_env_dirty(target);

                // Auto-enable secret masking when the user types a credential-like env var name.
                if let Some(row) = this.find_env_row_mut(target, &row_id_name)
                    && !row.unset
                    && !row.sensitive
                    && is_sensitive_env_name(next_name.as_ref())
                {
                    row.sensitive = true;

                    let masked = !row.revealed;
                    let val_entity = row.value_input.clone();

                    val_entity.update(cx, |input, cx| input.set_masked(masked, cx));
                }

                cx.notify();
            }
        });

        let sub_value = cx.subscribe(&value_input, move |this, _input, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                this.mark_env_dirty(target);

                cx.notify();
            }
        });

        EnvRowDraft {
            id: row_id,
            name_input,
            value_input,
            enabled: entry.enabled,
            sensitive: entry.sensitive && !unset,
            unset,
            redacted,
            revealed: false,
            _subs: vec![sub_name, sub_value],
        }
    }

    fn mark_env_dirty(&mut self, target: EnvEditorTarget) {
        match target {
            EnvEditorTarget::Provider => {
                if let Some(draft) = &mut self.provider_draft {
                    draft.env_dirty = true;
                }
            }
            EnvEditorTarget::Global => {
                self.global_env_draft.dirty = true;
            }
        }
    }

    fn find_env_row_mut(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
    ) -> Option<&mut EnvRowDraft> {
        let rows = match target {
            EnvEditorTarget::Provider => &mut self.provider_draft.as_mut()?.env_rows,
            EnvEditorTarget::Global => &mut self.global_env_draft.rows,
        };

        rows.iter_mut().find(|row| row.id == row_id)
    }

    fn materialize_env_rows(&self, rows: &[EnvRowDraft], cx: &App) -> Vec<ProviderEnvVar> {
        rows.iter()
            .filter_map(|row| {
                let name = row.name_input.read(cx).text().trim().to_string();

                if name.is_empty() {
                    return None;
                }

                let value = if row.unset {
                    String::new()
                } else {
                    row.value_input.read(cx).text().to_string()
                };

                let redacted = if row.sensitive && !row.unset && value.is_empty() && row.redacted {
                    Some(true)
                } else {
                    None
                };

                Some(ProviderEnvVar {
                    id: row.id.clone(),
                    name,
                    value,
                    enabled: row.enabled,
                    sensitive: row.sensitive && !row.unset,
                    unset: row.unset.then_some(true),
                    redacted,
                })
            })
            .collect()
    }

    fn apply_text_inputs_to_config(draft: &ProviderDraft, config: &mut ProviderConfig, cx: &App) {
        let trimmed_name = draft.name_input.read(cx).text().trim().to_string();

        if !trimmed_name.is_empty() {
            config.name = trimmed_name;
        }

        let binary = draft.binary_input.read(cx).text().trim().to_string();
        let dir = draft.dir_input.read(cx).text().trim().to_string();
        let api_endpoint = draft.api_endpoint_input.read(cx).text().trim().to_string();
        let api_key = draft.api_key_input.read(cx).text().trim().to_string();
        let api_key_redacted = (api_key.is_empty() && draft.api_key_redacted).then_some(true);

        let custom_api = Some(ProviderApiConfig {
            endpoint: api_endpoint,
            api_key,
            api_key_redacted,
        })
        .filter(|cfg| !cfg.is_empty());

        let args = parse_shell_args(draft.args_input.read(cx).text());

        match &mut config.options {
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

        if let Some(PromptCacheTtl::Custom { .. }) = config.prompt_cache_ttl {
            let parsed = draft
                .cache_minutes_input
                .read(cx)
                .text()
                .trim()
                .parse::<u32>()
                .unwrap_or(DEFAULT_CUSTOM_CACHE_TTL_MINUTES)
                .clamp(PROMPT_CACHE_TTL_MIN_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES);

            config.prompt_cache_ttl = Some(PromptCacheTtl::Custom { minutes: parsed });
        }
    }

    fn materialize_provider_draft(&self, cx: &App) -> Option<ProviderConfig> {
        let draft = self.provider_draft.as_ref()?;

        let mut config = draft.base.clone();

        Self::apply_text_inputs_to_config(draft, &mut config, cx);

        config.env = self.materialize_env_rows(&draft.env_rows, cx);

        Some(config)
    }

    pub fn select_provider_by_id(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        self.select_provider(provider_id, cx);
    }

    fn select_provider(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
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

        if !self.global_env_draft.dirty {
            let env = self.store.read(cx).global_env().to_vec();

            self.global_env_draft.rows = self.build_env_rows(&env, EnvEditorTarget::Global, cx);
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

        let bridge = self.store.read(cx).bridge().clone();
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

        let bridge = self.store.read(cx).bridge().clone();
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

    fn refresh_current_provider_models(&mut self, cx: &mut Context<Self>) {
        self.flush_pending_saves(cx);

        let Some(provider_id) = self
            .provider_draft
            .as_ref()
            .map(|draft| draft.base.id.clone())
        else {
            return;
        };

        if let Some(draft) = &mut self.provider_draft {
            if draft.refreshing_models {
                return;
            }

            draft.refreshing_models = true;
        }

        cx.notify();

        let bridge = self.store.read(cx).bridge().clone();
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let panel_weak = cx.entity().downgrade();
        let target_id = provider_id.clone();

        store.update(cx, |store, cx| {
            store.set_provider_models_refreshing(provider_id.clone(), true, cx);
        });

        bridge.refresh_provider_models(provider_id, cx, move |outcome, async_cx| {
            match outcome {
                Ok(models) => {
                    let count = models.len();

                    store.update(async_cx, |store, cx| {
                        store.set_provider_models_refreshing(target_id.clone(), false, cx);
                        store.set_provider_discovered_models(target_id.clone(), models, cx);
                    });

                    overlays.update(async_cx, |overlays, cx| {
                        if count > 0 {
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
                    store.update(async_cx, |store, cx| {
                        store.set_provider_models_refreshing(target_id.clone(), false, cx);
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
                {
                    draft.refreshing_models = false;

                    cx.notify();
                }
            });
        });
    }

    fn sync_redacted_env_rows_in_app(
        rows: &mut [EnvRowDraft],
        saved: &[ProviderEnvVar],
        cx: &mut App,
    ) {
        let placeholder_redacted = tr!(cx, "providers_page.env_redacted_placeholder");

        for row in rows {
            let Some(saved_entry) = saved.iter().find(|entry| entry.id == row.id) else {
                continue;
            };

            if saved_entry.redacted == Some(true) {
                row.redacted = true;
                row.revealed = false;

                let val_input = row.value_input.clone();

                val_input.update(cx, |input, cx| {
                    input.set_value("", cx);
                    input.set_masked(true, cx);
                    input.set_placeholder(placeholder_redacted.clone(), cx);
                });
            }
        }
    }

    fn persist_provider_config_in_app(
        &mut self,
        config: ProviderConfig,
        allow_probe: bool,
        show_errors: bool,
        cx: &mut App,
    ) -> Option<ProviderConfig> {
        let previous_base = self
            .provider_draft
            .as_ref()
            .filter(|draft| draft.base.id == config.id)
            .map(|draft| draft.base.clone());

        let submitted_new_api_key = config
            .options
            .custom_api()
            .is_some_and(|api| !api.api_key.trim().is_empty());

        let result = self
            .store
            .update(cx, |store, cx| store.save_provider(config, cx));

        match result {
            Ok(saved) => {
                let provider_id = saved.id.clone();

                let runtime_changed = submitted_new_api_key
                    || previous_base
                        .as_ref()
                        .is_none_or(|prev| !is_provider_runtime_equal(prev, &saved));

                if let Some(draft) = &mut self.provider_draft
                    && draft.base.id == saved.id
                {
                    draft.base = saved.clone();

                    Self::sync_redacted_env_rows_in_app(&mut draft.env_rows, &saved.env, cx);

                    let saved_key_redacted = saved
                        .options
                        .custom_api()
                        .is_some_and(|api| api.api_key_redacted == Some(true));

                    if saved_key_redacted {
                        let placeholder_redacted =
                            tr!(cx, "providers_page.env_redacted_placeholder");

                        draft.api_key_redacted = true;
                        draft.api_key_revealed = false;

                        let key_input = draft.api_key_input.clone();

                        key_input.update(cx, |input, cx| {
                            input.set_value("", cx);
                            input.set_masked(true, cx);
                            input.set_placeholder(placeholder_redacted, cx);
                        });
                    } else if draft.api_key_redacted {
                        let placeholder_default =
                            tr!(cx, "providers_page.custom_api_key_placeholder");

                        draft.api_key_redacted = false;
                        draft.api_key_revealed = false;

                        let key_input = draft.api_key_input.clone();

                        key_input.update(cx, |input, cx| {
                            input.set_masked(true, cx);
                            input.set_placeholder(placeholder_default, cx);
                        });
                    }
                }

                if allow_probe && runtime_changed {
                    let bridge = self.store.read(cx).bridge().clone();
                    let store = self.store.clone();

                    bridge.probe_provider(provider_id, cx, move |snapshot, async_cx| {
                        if let Some(snap) = snapshot {
                            store.update(async_cx, |store, cx| {
                                store.apply_provider_status(snap, cx);
                            });
                        }
                    });
                }

                Some(saved)
            }
            Err(error) => {
                if show_errors {
                    let title = tr!(cx, "providers_page.toast_error");
                    let detail = Some(SharedString::from(error.to_string()));

                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(ToastTone::Error, title, detail, cx);
                    });
                }

                None
            }
        }
    }

    fn persist_global_env_in_app(
        &mut self,
        entries: Vec<ProviderEnvVar>,
        show_errors: bool,
        cx: &mut App,
    ) -> Option<Vec<ProviderEnvVar>> {
        let result = self
            .store
            .update(cx, |store, cx| store.set_global_env(entries, cx));

        match result {
            Ok(saved) => {
                Self::sync_redacted_env_rows_in_app(&mut self.global_env_draft.rows, &saved, cx);

                self.global_env_draft.last_saved = saved.clone();

                Some(saved)
            }
            Err(error) => {
                if show_errors {
                    let title = tr!(cx, "providers_page.toast_error");
                    let detail = Some(SharedString::from(error.to_string()));

                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(ToastTone::Error, title, detail, cx);
                    });
                }

                None
            }
        }
    }

    /// Persists an immediate discrete change already written into `draft.base` without flushing
    /// unrelated half-typed text inputs or tearing down active `TextInputView` entities.
    fn save_discrete_provider_change(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.provider_draft.as_ref().map(|draft| draft.base.clone()) else {
            return;
        };

        self.persist_provider_config_in_app(config, true, true, cx);

        cx.notify();
    }

    /// Persists an immediate discrete environment-row change when all variable names are valid;
    /// otherwise keeps the env draft marked dirty until the user fixes the name or leaves.
    fn save_discrete_env_change(&mut self, target: EnvEditorTarget, cx: &mut Context<Self>) {
        if self.has_invalid_env_names(target, cx) {
            self.mark_env_dirty(target);

            cx.notify();

            return;
        }

        match target {
            EnvEditorTarget::Provider => {
                let Some(mut config) = self.provider_draft.as_ref().map(|draft| draft.base.clone())
                else {
                    return;
                };

                if let Some(draft) = &self.provider_draft {
                    config.env = self.materialize_env_rows(&draft.env_rows, cx);
                }

                if self
                    .persist_provider_config_in_app(config, true, true, cx)
                    .is_some()
                    && let Some(draft) = &mut self.provider_draft
                {
                    draft.env_dirty = false;
                }
            }
            EnvEditorTarget::Global => {
                let entries = self.materialize_env_rows(&self.global_env_draft.rows, cx);

                if self.persist_global_env_in_app(entries, true, cx).is_some() {
                    self.global_env_draft.dirty = false;
                }
            }
        }

        cx.notify();
    }

    /// Flushes any pending text-input edits for the active Provider and Global Environment.
    pub(crate) fn flush_pending_saves(&mut self, cx: &mut Context<Self>) {
        self.flush_pending_saves_in_app(cx, true, true);

        cx.notify();
    }

    fn flush_pending_saves_in_app(&mut self, cx: &mut App, allow_probe: bool, show_errors: bool) {
        if let Some((text_dirty, env_dirty)) = self
            .provider_draft
            .as_ref()
            .map(|draft| (draft.text_dirty, draft.env_dirty))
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
                        config.env = self.materialize_env_rows(&draft.env_rows, cx);
                    }

                    config
                });

                if let Some((name_input, fallback_name)) = restore_empty_name {
                    name_input.update(cx, |input, cx| input.set_value(fallback_name, cx));
                }

                if let Some(config) = next_config
                    && self
                        .persist_provider_config_in_app(config, allow_probe, show_errors, cx)
                        .is_some()
                    && let Some(draft) = &mut self.provider_draft
                {
                    if text_dirty {
                        draft.text_dirty = false;
                    }

                    if save_env {
                        draft.env_dirty = false;
                    }
                }
            }
        }

        if self.global_env_draft.dirty {
            if self.has_invalid_env_names(EnvEditorTarget::Global, cx) {
                if show_errors {
                    let msg = tr!(cx, "providers_page.env_invalid_name");

                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(ToastTone::Error, msg, None, cx);
                    });
                }
            } else {
                let entries = self.materialize_env_rows(&self.global_env_draft.rows, cx);

                if self
                    .persist_global_env_in_app(entries, show_errors, cx)
                    .is_some()
                {
                    self.global_env_draft.dirty = false;
                }
            }
        }
    }

    fn has_invalid_env_names(&self, target: EnvEditorTarget, cx: &App) -> bool {
        let rows: &[EnvRowDraft] = match target {
            EnvEditorTarget::Provider => self
                .provider_draft
                .as_ref()
                .map_or(&[], |draft| draft.env_rows.as_slice()),
            EnvEditorTarget::Global => self.global_env_draft.rows.as_slice(),
        };

        rows.iter().any(|row| {
            let trimmed = row.name_input.read(cx).text().trim();

            !trimmed.is_empty() && !is_valid_provider_env_name(trimmed)
        })
    }

    fn toggle_provider_enabled(
        &mut self,
        provider_id: &ProviderId,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let result = self.store.update(cx, |store, cx| {
            store.set_provider_enabled(provider_id, enabled, cx)
        });

        match result {
            Ok(saved) => {
                if let Some(draft) = &mut self.provider_draft
                    && draft.base.id == saved.id
                {
                    draft.base.enabled = saved.enabled;
                }

                let bridge = self.store.read(cx).bridge().clone();
                let bridge_for_models = bridge.clone();
                let store = self.store.clone();
                let id_clone = provider_id.clone();

                bridge.probe_provider(id_clone, cx, move |snapshot, async_cx| {
                    if let Some(snap) = snapshot {
                        let ready_provider_id = (enabled
                            && snap.installed
                            && snap.status == ProviderStatusState::Ready)
                            .then(|| snap.provider_id.clone());

                        store.update(async_cx, |store, cx| {
                            store.apply_provider_status(snap, cx);
                        });

                        if let Some(ready_id) = ready_provider_id {
                            let should_refresh = store.read_with(async_cx, |store, _| {
                                store.runtime_ready()
                                    && store.provider_models(&ready_id).is_empty()
                                    && !store.is_provider_models_refreshing(&ready_id)
                            });

                            if should_refresh {
                                let store_refresh = store.clone();
                                let target_id = ready_id.clone();

                                async_cx.update(|cx| {
                                    store_refresh.update(cx, |store, cx| {
                                        store.set_provider_models_refreshing(
                                            ready_id.clone(),
                                            true,
                                            cx,
                                        );
                                    });

                                    bridge_for_models.refresh_provider_models(
                                        ready_id,
                                        cx,
                                        move |outcome, async_cx| {
                                            store_refresh.update(async_cx, |store, cx| {
                                                store.set_provider_models_refreshing(
                                                    target_id.clone(),
                                                    false,
                                                    cx,
                                                );

                                                if let Ok(models) = outcome
                                                    && !models.is_empty()
                                                {
                                                    store.set_provider_discovered_models(
                                                        target_id.clone(),
                                                        models,
                                                        cx,
                                                    );
                                                }
                                            });
                                        },
                                    );
                                });
                            }
                        }
                    }
                });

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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt_label),
            file_types: Vec::new(),
        });

        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };

            let Some(chosen) = paths.into_iter().next() else {
                return;
            };

            let display = chosen.to_string_lossy().into_owned();

            let _ = cx.update(|window, cx| {
                if save_immediately {
                    input.update(cx, |view, cx| {
                        view.set_value(display.clone(), cx);
                    });

                    let _ = this.update(cx, |panel, cx| {
                        if let Some(draft) = &mut panel.provider_draft {
                            set_option_directory(&mut draft.base.options, display);
                        }

                        panel.save_discrete_provider_change(cx);
                    });
                } else {
                    input.update(cx, |view, cx| {
                        view.set_text(display, window, cx);
                    });

                    let _ = this.update(cx, |_panel, cx| {
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    fn add_env_row(
        &mut self,
        target: EnvEditorTarget,
        preset_name: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let name = preset_name.unwrap_or("").to_string();
        let sensitive = is_sensitive_env_name(&name);

        let existing = match target {
            EnvEditorTarget::Provider => {
                self.provider_draft.as_ref().map(|d| d.env_rows.as_slice())
            }
            EnvEditorTarget::Global => Some(self.global_env_draft.rows.as_slice()),
        };

        if !name.is_empty()
            && existing.is_some_and(|rows| {
                rows.iter()
                    .any(|row| row.name_input.read(cx).text().trim() == name)
            })
        {
            return;
        }

        let entry = ProviderEnvVar {
            id: format!("env-{}", Uuid::new_v4()),
            name,
            value: String::new(),
            enabled: true,
            sensitive,
            unset: None,
            redacted: None,
        };

        let row = self.create_env_row_draft(&entry, target, cx);

        match target {
            EnvEditorTarget::Provider => {
                if let Some(draft) = &mut self.provider_draft {
                    draft.env_rows.push(row);

                    if preset_name.is_some() {
                        draft.env_dirty = true;
                    }
                }
            }
            EnvEditorTarget::Global => {
                self.global_env_draft.rows.push(row);

                if preset_name.is_some() {
                    self.global_env_draft.dirty = true;
                }
            }
        }

        cx.notify();
    }

    fn set_selected_env_preset_index(
        &mut self,
        target: EnvEditorTarget,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        match target {
            EnvEditorTarget::Provider => {
                if let Some(draft) = &mut self.provider_draft {
                    draft.selected_env_preset_index = index;
                }
            }
            EnvEditorTarget::Global => {
                self.global_env_draft.selected_preset_index = index;
            }
        }

        cx.notify();
    }

    fn add_selected_env_preset(&mut self, target: EnvEditorTarget, cx: &mut Context<Self>) {
        let (presets, selected_index): (&[&str], usize) = match target {
            EnvEditorTarget::Provider => {
                let Some(draft) = &self.provider_draft else {
                    return;
                };

                (
                    quick_add_env_presets(Some(draft.base.kind())),
                    draft.selected_env_preset_index,
                )
            }
            EnvEditorTarget::Global => (
                quick_add_env_presets(None),
                self.global_env_draft.selected_preset_index,
            ),
        };

        let Some(&preset_key) = presets.get(selected_index).or_else(|| presets.first()) else {
            return;
        };

        self.add_env_row(target, Some(preset_key), cx);

        let existing_names: HashSet<String> = match target {
            EnvEditorTarget::Provider => self
                .provider_draft
                .as_ref()
                .map(|draft| {
                    draft
                        .env_rows
                        .iter()
                        .map(|row| row.name_input.read(cx).text().trim().to_string())
                        .collect()
                })
                .unwrap_or_default(),
            EnvEditorTarget::Global => self
                .global_env_draft
                .rows
                .iter()
                .map(|row| row.name_input.read(cx).text().trim().to_string())
                .collect(),
        };

        let next_index = (1..=presets.len())
            .map(|offset| (selected_index + offset) % presets.len())
            .find(|&idx| !existing_names.contains(presets[idx]))
            .unwrap_or(selected_index);

        self.set_selected_env_preset_index(target, next_index, cx);
    }

    fn remove_env_row(&mut self, target: EnvEditorTarget, row_id: &str, cx: &mut Context<Self>) {
        if self.active_select == Some(ActiveSelectMenu::EnvRowType(target, row_id.to_string())) {
            self.active_select = None;
        }

        match target {
            EnvEditorTarget::Provider => {
                if let Some(draft) = &mut self.provider_draft {
                    draft.env_rows.retain(|row| row.id != row_id);
                }
            }
            EnvEditorTarget::Global => {
                self.global_env_draft.rows.retain(|row| row.id != row_id);
            }
        }

        self.save_discrete_env_change(target, cx);
    }

    fn toggle_env_row_enabled(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        checked: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.find_env_row_mut(target, row_id) {
            row.enabled = checked;

            self.save_discrete_env_change(target, cx);
        }
    }

    fn set_env_row_unset(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        unset: bool,
        cx: &mut Context<Self>,
    ) {
        let placeholder_unset = tr!(cx, "providers_page.env_unset_placeholder");
        let placeholder_value = tr!(cx, "providers_page.env_value_placeholder");

        if let Some(row) = self.find_env_row_mut(target, row_id) {
            if row.unset == unset {
                return;
            }

            row.unset = unset;

            if row.unset {
                row.sensitive = false;
                row.redacted = false;
                row.revealed = false;
            }

            let is_unset = row.unset;
            let is_masked = row.sensitive && !row.unset && !row.revealed;
            let val_input = row.value_input.clone();

            val_input.update(cx, |input, cx| {
                input.set_disabled(is_unset, cx);
                input.set_masked(is_masked, cx);

                input.set_placeholder(
                    if is_unset {
                        placeholder_unset
                    } else {
                        placeholder_value
                    },
                    cx,
                );
            });

            self.save_discrete_env_change(target, cx);
        }
    }

    fn toggle_env_row_sensitive(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        cx: &mut Context<Self>,
    ) {
        let placeholder_redacted = tr!(cx, "providers_page.env_redacted_placeholder");
        let placeholder_value = tr!(cx, "providers_page.env_value_placeholder");

        if let Some(row) = self.find_env_row_mut(target, row_id) {
            if row.unset {
                return;
            }

            row.sensitive = !row.sensitive;

            if !row.sensitive {
                row.redacted = false;
                row.revealed = false;
            }

            let is_masked = row.sensitive && !row.revealed;
            let show_redacted_ph = row.sensitive && row.redacted;
            let val_input = row.value_input.clone();

            val_input.update(cx, |input, cx| {
                input.set_masked(is_masked, cx);

                input.set_placeholder(
                    if show_redacted_ph {
                        placeholder_redacted
                    } else {
                        placeholder_value
                    },
                    cx,
                );
            });

            self.save_discrete_env_change(target, cx);
        }
    }

    fn toggle_env_row_reveal(
        &mut self,
        target: EnvEditorTarget,
        row_id: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.find_env_row_mut(target, row_id) {
            if !row.sensitive || row.unset {
                return;
            }

            row.revealed = !row.revealed;

            let is_masked = !row.revealed;
            let val_input = row.value_input.clone();

            val_input.update(cx, |input, cx| input.set_masked(is_masked, cx));

            cx.notify();
        }
    }

    fn open_paste_env_modal(&mut self, target: EnvEditorTarget, cx: &mut Context<Self>) {
        let placeholder = tr!(cx, "providers_page.paste_env_placeholder");

        let textarea = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(6)
                .max_lines(12)
                .placeholder(placeholder)
        });

        let sub = cx.subscribe(&textarea, |_this, _area, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                cx.notify();
            }
        });

        self.submodal = Some(ProvidersSubmodal::PasteEnv(PasteEnvDialog {
            target,
            textarea,
            _sub: sub,
        }));

        cx.notify();
    }

    fn import_pasted_env(&mut self, cx: &mut Context<Self>) {
        let Some(ProvidersSubmodal::PasteEnv(dialog)) = self.submodal.take() else {
            return;
        };

        let raw = dialog.textarea.read(cx).text().to_string();
        let target = dialog.target;

        self.apply_dotenv_text(target, &raw, cx);
    }

    fn apply_dotenv_text(&mut self, target: EnvEditorTarget, raw: &str, cx: &mut Context<Self>) {
        let parsed = parse_dotenv(raw);

        if parsed.is_empty() {
            cx.notify();

            return;
        }

        for (name, value) in parsed {
            let sensitive = is_sensitive_env_name(&name);

            let existing_input = {
                let rows = match target {
                    EnvEditorTarget::Provider => self
                        .provider_draft
                        .as_mut()
                        .map(|draft| &mut draft.env_rows),
                    EnvEditorTarget::Global => Some(&mut self.global_env_draft.rows),
                };

                rows.and_then(|list| {
                    list.iter_mut()
                        .find(|row| row.name_input.read(cx).text().trim() == name)
                        .map(|row| {
                            row.enabled = true;
                            row.unset = false;
                            row.sensitive = row.sensitive || sensitive;
                            row.redacted = false;

                            (row.value_input.clone(), row.sensitive && !row.revealed)
                        })
                })
            };

            if let Some((val_input, is_masked)) = existing_input {
                val_input.update(cx, |input, cx| {
                    input.set_disabled(false, cx);
                    input.set_masked(is_masked, cx);
                    input.set_value(value, cx);
                });
            } else {
                let entry = ProviderEnvVar {
                    id: format!("env-{}", Uuid::new_v4()),
                    name,
                    value,
                    enabled: true,
                    sensitive,
                    unset: None,
                    redacted: None,
                };

                let row = self.create_env_row_draft(&entry, target, cx);

                match target {
                    EnvEditorTarget::Provider => {
                        if let Some(draft) = &mut self.provider_draft {
                            draft.env_rows.push(row);
                        }
                    }
                    EnvEditorTarget::Global => {
                        self.global_env_draft.rows.push(row);
                    }
                }
            }
        }

        self.save_discrete_env_change(target, cx);
    }

    fn open_add_provider_wizard(&mut self, cx: &mut Context<Self>) {
        let search_ph = tr!(cx, "providers_page.wizard_search_placeholder");
        let name_ph = tr!(cx, "providers_page.display_name_placeholder");
        let dir_ph = tr!(cx, "providers_page.config_dir_placeholder");
        let api_key_ph = tr!(cx, "providers_page.custom_api_key_placeholder");
        let args_ph = tr!(cx, "providers_page.args_placeholder");

        let search_input = cx.new(|cx| TextInputView::new(cx).search().placeholder(search_ph));
        let name_input = cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(name_ph));
        let binary_input = cx.new(|cx| TextInputView::new(cx).rounded_rect());
        let dir_input = cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(dir_ph));
        let api_endpoint_input = cx.new(|cx| TextInputView::new(cx).rounded_rect());

        let api_key_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(api_key_ph)
                .masked(true)
        });

        let args_input = cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(args_ph));

        let sub_search = cx.subscribe(&search_input, |_this, _input, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                cx.notify();
            }
        });

        let sub_name = cx.subscribe(&name_input, |_this, _input, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                cx.notify();
            }
        });

        self.submodal = Some(ProvidersSubmodal::AddProvider(Box::new(
            AddProviderWizard {
                step: WizardStep::ChooseTemplate,
                template: None,
                search_input,
                name_input,
                binary_input,
                dir_input,
                api_endpoint_input,
                api_key_input,
                args_input,
                verifying: false,
                verify_result: None,
                scroll_handle: ScrollHandle::new(),
                _subs: vec![sub_search, sub_name],
            },
        )));

        cx.notify();
    }

    fn select_wizard_template(&mut self, template: WizardTemplate, cx: &mut Context<Self>) {
        let (default_name, default_cmd, default_args) = match template {
            WizardTemplate::Native(ProviderKind::Antigravity) => ("Antigravity Profile", "agy", ""),
            WizardTemplate::Native(ProviderKind::Claude) => ("Claude Profile", "claude", ""),
            WizardTemplate::Native(ProviderKind::Codex) => ("Codex Profile", "codex", ""),
            WizardTemplate::Native(ProviderKind::Dsh) => {
                ("DeepSeek Profile", DSH_DEFAULT_COMMAND, "")
            }
            WizardTemplate::Native(ProviderKind::Acp) => ("Custom ACP", "", ""),
            WizardTemplate::Acp(preset) => (preset.label, preset.default_command, ""),
        };

        let args_str = match template {
            WizardTemplate::Acp(preset) => preset.default_args.join(" "),
            WizardTemplate::Native(_) => default_args.to_string(),
        };

        let cmd_placeholder = if default_cmd.is_empty() {
            tr!(cx, "providers_page.command_label")
        } else {
            tr!(
                cx,
                "providers_page.binary_placeholder",
                default = default_cmd
            )
        };

        if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut self.submodal {
            wizard.template = Some(template);
            wizard.step = WizardStep::Configure;
            wizard.verifying = false;
            wizard.verify_result = None;

            wizard
                .name_input
                .update(cx, |input, cx| input.set_value(default_name, cx));

            let initial_binary = match template {
                WizardTemplate::Acp(preset) => preset.default_command,
                WizardTemplate::Native(_) => "",
            };

            wizard.binary_input.update(cx, |input, cx| {
                input.set_placeholder(cmd_placeholder, cx);
                input.set_value(initial_binary, cx);
            });

            wizard
                .dir_input
                .update(cx, |input, cx| input.set_value("", cx));

            let endpoint_ph = wizard_template_api_endpoint_placeholder(template);

            wizard.api_endpoint_input.update(cx, |input, cx| {
                input.set_placeholder(endpoint_ph, cx);
                input.set_value("", cx);
            });

            wizard
                .api_key_input
                .update(cx, |input, cx| input.set_value("", cx));

            wizard
                .args_input
                .update(cx, |input, cx| input.set_value(args_str, cx));
        }

        cx.notify();
    }

    fn build_wizard_provider_config(&self, cx: &App) -> Option<ProviderConfig> {
        let Some(ProvidersSubmodal::AddProvider(wizard)) = &self.submodal else {
            return None;
        };

        let template = wizard.template?;

        let name = wizard.name_input.read(cx).text().trim().to_string();
        let binary = wizard.binary_input.read(cx).text().trim().to_string();
        let dir = wizard.dir_input.read(cx).text().trim().to_string();
        let api_endpoint = wizard.api_endpoint_input.read(cx).text().trim().to_string();
        let api_key = wizard.api_key_input.read(cx).text().trim().to_string();

        let custom_api = Some(ProviderApiConfig {
            endpoint: api_endpoint,
            api_key,
            api_key_redacted: None,
        })
        .filter(|cfg| !cfg.is_empty());

        let args = parse_shell_args(wizard.args_input.read(cx).text());

        let next_sort = self
            .store
            .read(cx)
            .providers()
            .iter()
            .map(|p| p.sort_order)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        let (id_prefix, icon, options) = match template {
            WizardTemplate::Native(ProviderKind::Antigravity) => (
                "antigravity",
                "antigravity".to_string(),
                ProviderOptions::Antigravity(AntigravityProviderOptions {
                    binary_path: binary,
                    allow_bypass_permissions: true,
                    auto_allow_mcp_in_auto_mode: false,
                    extra_args: args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Native(ProviderKind::Claude) => (
                "claude",
                "claudecode".to_string(),
                ProviderOptions::Claude(ClaudeProviderOptions {
                    binary_path: binary,
                    config_dir: dir,
                    allow_bypass_permissions: true,
                    extra_args: args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Native(ProviderKind::Codex) => (
                "codex",
                "codex".to_string(),
                ProviderOptions::Codex(CodexProviderOptions {
                    binary_path: binary,
                    home_path: dir,
                    allow_bypass_permissions: true,
                    extra_args: args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Native(ProviderKind::Dsh) => (
                "dsh",
                "deepseek".to_string(),
                ProviderOptions::Dsh(DshProviderOptions {
                    binary_path: binary,
                    home_path: dir,
                    allow_bypass_permissions: true,
                    extra_args: args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Native(ProviderKind::Acp) => (
                "acp",
                "acp".to_string(),
                ProviderOptions::Acp(AcpProviderOptions {
                    preset: Some("custom".to_string()),
                    command: binary,
                    args,
                    debug_log: false,
                    custom_api,
                }),
            ),
            WizardTemplate::Acp(preset) => (
                preset.id,
                preset.id.to_string(),
                ProviderOptions::Acp(AcpProviderOptions {
                    preset: Some(preset.id.to_string()),
                    command: binary,
                    args,
                    debug_log: false,
                    custom_api,
                }),
            ),
        };

        let short_uid = &Uuid::new_v4().to_string()[..8];

        Some(ProviderConfig {
            id: ProviderId::from(format!("{id_prefix}-{short_uid}")),
            name,
            icon,
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options,
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: next_sort,
        })
    }

    fn verify_wizard_draft(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.build_wizard_provider_config(cx) else {
            return;
        };

        if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut self.submodal {
            wizard.verifying = true;
            wizard.verify_result = None;
        }

        cx.notify();

        let bridge = self.store.read(cx).bridge().clone();
        let panel_weak = cx.entity().downgrade();

        bridge.verify_provider_draft(config, cx, move |snapshot, async_cx| {
            let _ = panel_weak.update(async_cx, |panel, cx| {
                if let Some(ProvidersSubmodal::AddProvider(wizard)) = &mut panel.submodal {
                    wizard.verifying = false;
                    wizard.verify_result = Some(snapshot);

                    cx.notify();
                }
            });
        });
    }

    fn submit_wizard(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.build_wizard_provider_config(cx) else {
            return;
        };

        if config.name.is_empty() {
            self.push_error_toast(
                tr!(cx, "providers_page.toast_error"),
                Some(SharedString::from("Provider name cannot be empty")),
                cx,
            );

            return;
        }

        self.flush_pending_saves(cx);

        match self
            .store
            .update(cx, |store, cx| store.save_provider(config, cx))
        {
            Ok(saved) => {
                let saved_id = saved.id.clone();

                self.submodal = None;
                self.selection = RailSelection::Provider(saved_id.clone());
                self.provider_draft = Some(self.build_provider_draft(saved, cx));

                self.push_toast(
                    ToastTone::Success,
                    tr!(cx, "providers_page.toast_created"),
                    None,
                    cx,
                );

                let bridge = self.store.read(cx).bridge().clone();
                let bridge_for_models = bridge.clone();
                let store = self.store.clone();

                bridge.probe_provider(saved_id, cx, move |snapshot, async_cx| {
                    if let Some(snap) = snapshot {
                        let ready_provider_id = (snap.installed
                            && snap.status == ProviderStatusState::Ready)
                            .then(|| snap.provider_id.clone());

                        store.update(async_cx, |store, cx| {
                            store.apply_provider_status(snap, cx);
                        });

                        if let Some(ready_id) = ready_provider_id {
                            let should_refresh = store.read_with(async_cx, |store, _| {
                                store.runtime_ready()
                                    && store.provider_models(&ready_id).is_empty()
                                    && !store.is_provider_models_refreshing(&ready_id)
                            });

                            if should_refresh {
                                let store_refresh = store.clone();
                                let target_id = ready_id.clone();

                                async_cx.update(|cx| {
                                    store_refresh.update(cx, |store, cx| {
                                        store.set_provider_models_refreshing(
                                            ready_id.clone(),
                                            true,
                                            cx,
                                        );
                                    });

                                    bridge_for_models.refresh_provider_models(
                                        ready_id,
                                        cx,
                                        move |outcome, async_cx| {
                                            store_refresh.update(async_cx, |store, cx| {
                                                store.set_provider_models_refreshing(
                                                    target_id.clone(),
                                                    false,
                                                    cx,
                                                );

                                                if let Ok(models) = outcome
                                                    && !models.is_empty()
                                                {
                                                    store.set_provider_discovered_models(
                                                        target_id.clone(),
                                                        models,
                                                        cx,
                                                    );
                                                }
                                            });
                                        },
                                    );
                                });
                            }
                        }
                    }
                });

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

    fn mutate_model_settings(
        &mut self,
        cx: &mut Context<Self>,
        mutator: impl FnOnce(&mut ProviderModelSettings),
    ) {
        if let Some(draft) = &mut self.provider_draft {
            let settings = draft
                .base
                .models
                .get_or_insert_with(ProviderModelSettings::default);

            mutator(settings);

            self.save_discrete_provider_change(cx);
        }
    }

    fn open_model_edit_modal(&mut self, row: Option<&ResolvedModelRow>, cx: &mut Context<Self>) {
        let name_ph = tr!(cx, "providers_page.custom_model_name");
        let slug_ph = tr!(cx, "providers_page.custom_model_slug");
        let value_ph = tr!(cx, "providers_page.thought_custom_value_placeholder");
        let label_ph = tr!(cx, "providers_page.thought_custom_label_placeholder");

        let (editing_slug, is_discovered, preserved_options, name_val, slug_val) = match row {
            Some(existing) => (
                Some(existing.slug.clone()),
                existing.is_discovered,
                existing.options.clone(),
                existing.name.clone(),
                existing.slug.clone(),
            ),
            None => (None, false, None, String::new(), String::new()),
        };

        let discovered_efforts = extract_discovered_thought_levels(preserved_options.as_deref());

        let existing_spec = editing_slug.as_deref().and_then(|slug| {
            self.provider_draft
                .as_ref()
                .and_then(|draft| draft.base.models.as_ref())
                .and_then(|settings| settings.thought_level_spec(slug))
                .cloned()
        });

        let (thought_mode, custom_levels, default_level) = match existing_spec {
            Some(spec) => match spec.supported {
                ModelThoughtLevelsPolicy::Inherit => (
                    ModelThoughtPolicyMode::Inherit,
                    Vec::new(),
                    spec.default_level,
                ),
                ModelThoughtLevelsPolicy::Disabled => {
                    (ModelThoughtPolicyMode::Disabled, Vec::new(), None)
                }
                ModelThoughtLevelsPolicy::Custom { levels } => {
                    (ModelThoughtPolicyMode::Custom, levels, spec.default_level)
                }
            },
            None => (ModelThoughtPolicyMode::Inherit, Vec::new(), None),
        };

        let name_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(name_ph)
                .value(name_val)
        });

        let slug_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(slug_ph)
                .value(slug_val)
        });

        let custom_value_input =
            cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(value_ph));

        let custom_label_input =
            cx.new(|cx| TextInputView::new(cx).rounded_rect().placeholder(label_ph));

        let sub_name = cx.subscribe(&name_input, |this, _input, event, cx| match event {
            TextInputEvent::Changed(_) => cx.notify(),
            TextInputEvent::Submit(_) => this.save_model_edit_modal(cx),
            TextInputEvent::Escape => {
                this.submodal = None;

                cx.notify();
            }
        });

        let sub_slug = cx.subscribe(&slug_input, |this, _input, event, cx| match event {
            TextInputEvent::Changed(_) => cx.notify(),
            TextInputEvent::Submit(_) => this.save_model_edit_modal(cx),
            TextInputEvent::Escape => {
                this.submodal = None;

                cx.notify();
            }
        });

        let sub_custom_val =
            cx.subscribe(&custom_value_input, |this, _input, event, cx| match event {
                TextInputEvent::Changed(_) => {
                    if let Some(ProvidersSubmodal::EditModel(dialog)) = &mut this.submodal {
                        dialog.custom_add_error = None;
                    }

                    cx.notify();
                }
                TextInputEvent::Submit(_) => this.add_model_edit_custom_level(cx),
                TextInputEvent::Escape => {
                    this.submodal = None;

                    cx.notify();
                }
            });

        let sub_custom_label =
            cx.subscribe(&custom_label_input, |this, _input, event, cx| match event {
                TextInputEvent::Changed(_) => cx.notify(),
                TextInputEvent::Submit(_) => this.add_model_edit_custom_level(cx),
                TextInputEvent::Escape => {
                    this.submodal = None;

                    cx.notify();
                }
            });

        self.submodal = Some(ProvidersSubmodal::EditModel(Box::new(ModelEditDialog {
            editing_slug,
            is_discovered,
            preserved_options,
            discovered_efforts,
            name_input,
            slug_input,
            thought_mode,
            custom_levels,
            default_level,
            default_level_select_open: false,
            custom_value_input,
            custom_label_input,
            custom_add_error: None,
            scroll_handle: ScrollHandle::new(),
            _subs: vec![sub_name, sub_slug, sub_custom_val, sub_custom_label],
        })));

        cx.notify();
    }

    fn add_model_edit_custom_level(&mut self, cx: &mut Context<Self>) {
        let Some(ProvidersSubmodal::EditModel(dialog)) = &mut self.submodal else {
            return;
        };

        let raw_value = dialog.custom_value_input.read(cx).text().trim().to_string();
        let raw_label = dialog.custom_label_input.read(cx).text().trim().to_string();

        if raw_value.is_empty() {
            return;
        }

        if dialog
            .custom_levels
            .iter()
            .any(|existing| existing.value.eq_ignore_ascii_case(&raw_value))
        {
            dialog.custom_add_error = Some(tr!(cx, "providers_page.thought_custom_duplicate"));

            cx.notify();

            return;
        }

        dialog.custom_levels.push(ThoughtLevelOption {
            value: raw_value,
            label: (!raw_label.is_empty()).then_some(raw_label),
            description: None,
        });

        dialog.custom_add_error = None;

        dialog.custom_value_input.update(cx, |input, cx| {
            input.set_value("", cx);
        });

        dialog.custom_label_input.update(cx, |input, cx| {
            input.set_value("", cx);
        });

        cx.notify();
    }

    fn save_model_edit_modal(&mut self, cx: &mut Context<Self>) {
        let extracted = match &self.submodal {
            Some(ProvidersSubmodal::EditModel(dialog)) => {
                let slug = dialog.slug_input.read(cx).text().trim().to_string();
                let name = dialog.name_input.read(cx).text().trim().to_string();

                let spec = match dialog.thought_mode {
                    ModelThoughtPolicyMode::Inherit => ModelThoughtLevelSpec {
                        supported: ModelThoughtLevelsPolicy::Inherit,
                        default_level: dialog
                            .default_level
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                            .map(str::to_string),
                    },
                    ModelThoughtPolicyMode::Disabled => ModelThoughtLevelSpec {
                        supported: ModelThoughtLevelsPolicy::Disabled,
                        default_level: None,
                    },
                    ModelThoughtPolicyMode::Custom => {
                        if dialog.custom_levels.is_empty() {
                            return;
                        }

                        let default_level = dialog
                            .default_level
                            .as_deref()
                            .map(str::trim)
                            .filter(|val| {
                                !val.is_empty()
                                    && dialog.custom_levels.iter().any(|level| level.value == *val)
                            })
                            .map(str::to_string);

                        ModelThoughtLevelSpec {
                            supported: ModelThoughtLevelsPolicy::Custom {
                                levels: dialog.custom_levels.clone(),
                            },
                            default_level,
                        }
                    }
                };

                Some((
                    dialog.editing_slug.clone(),
                    dialog.is_discovered,
                    dialog.preserved_options.clone(),
                    slug,
                    name,
                    spec,
                ))
            }
            _ => None,
        };

        let Some((editing_slug, is_discovered, preserved_options, slug, name, thought_spec)) =
            extracted
        else {
            return;
        };

        if slug.is_empty() {
            return;
        }

        let entry = CustomModelEntry {
            slug: slug.clone(),
            name: (!name.is_empty()).then_some(name),
            options: preserved_options,
        };

        if let Some(draft) = &mut self.provider_draft {
            let settings = draft
                .base
                .models
                .get_or_insert_with(ProviderModelSettings::default);

            if let Some(old_slug) = editing_slug {
                settings.custom_models.retain(|item| item.slug != old_slug);

                if old_slug != slug {
                    if is_discovered && !settings.hidden_models.iter().any(|item| item == &old_slug)
                    {
                        settings.hidden_models.push(old_slug.clone());
                    }

                    replace_slug_in_vec(&mut settings.favorite_models, &old_slug, &slug);
                    replace_slug_in_vec(&mut settings.model_order, &old_slug, &slug);

                    if settings.default_model.as_deref() == Some(old_slug.as_str()) {
                        settings.default_model = Some(slug.clone());
                    }

                    settings.model_thought_specs.remove(&old_slug);
                }
            }

            if thought_spec.is_default() {
                settings.model_thought_specs.remove(&slug);
            } else {
                settings
                    .model_thought_specs
                    .insert(slug.clone(), thought_spec);
            }

            settings.hidden_models.retain(|item| item != &slug);
            settings.custom_models.retain(|item| item.slug != slug);
            settings.custom_models.push(entry);
        }

        self.submodal = None;

        self.save_discrete_provider_change(cx);
    }

    fn reorder_model_to_target(
        &mut self,
        source_slug: &str,
        target_slug: &str,
        cx: &mut Context<Self>,
    ) {
        if source_slug == target_slug {
            return;
        }

        let mut all_slugs: Vec<String> = self
            .resolved_models(cx)
            .into_iter()
            .map(|row| row.slug)
            .collect();

        let Some(src_idx) = all_slugs.iter().position(|item| item == source_slug) else {
            return;
        };

        let Some(dst_idx) = all_slugs.iter().position(|item| item == target_slug) else {
            return;
        };

        let moved = all_slugs.remove(src_idx);

        all_slugs.insert(dst_idx, moved);

        self.mutate_model_settings(cx, |settings| {
            settings.model_order = all_slugs;
        });
    }

    fn resolved_models(&self, cx: &App) -> Vec<ResolvedModelRow> {
        let Some(draft) = &self.provider_draft else {
            return Vec::new();
        };

        let discovered = self.store.read(cx).provider_models(&draft.base.id);
        let settings = draft.base.models.as_ref();

        let favorites: HashSet<&str> = settings
            .map(|s| s.favorite_models.iter().map(String::as_str).collect())
            .unwrap_or_default();

        let hidden: HashSet<&str> = settings
            .map(|s| s.hidden_models.iter().map(String::as_str).collect())
            .unwrap_or_default();

        let mut by_slug: HashMap<String, ResolvedModelRow> = HashMap::new();
        let mut natural_order: Vec<String> = Vec::new();

        for item in discovered {
            natural_order.push(item.slug.clone());

            by_slug.insert(
                item.slug.clone(),
                ResolvedModelRow {
                    slug: item.slug.clone(),
                    name: item.name.clone(),
                    is_discovered: true,
                    is_favorite: favorites.contains(item.slug.as_str()),
                    is_hidden: hidden.contains(item.slug.as_str()),
                    options: item.options.clone(),
                },
            );
        }

        if let Some(s) = settings {
            for custom in &s.custom_models {
                let existed_as_discovered = by_slug
                    .get(&custom.slug)
                    .is_some_and(|existing| existing.is_discovered);

                let inherited_options = custom.options.clone().or_else(|| {
                    by_slug
                        .get(&custom.slug)
                        .and_then(|existing| existing.options.clone())
                });

                if !by_slug.contains_key(&custom.slug) {
                    natural_order.push(custom.slug.clone());
                }

                by_slug.insert(
                    custom.slug.clone(),
                    ResolvedModelRow {
                        slug: custom.slug.clone(),
                        name: custom.name.clone().unwrap_or_else(|| custom.slug.clone()),
                        is_discovered: existed_as_discovered,
                        is_favorite: favorites.contains(custom.slug.as_str()),
                        is_hidden: hidden.contains(custom.slug.as_str()),
                        options: inherited_options,
                    },
                );
            }
        }

        let mut ordered = Vec::with_capacity(by_slug.len());
        let mut emitted = HashSet::new();

        if let Some(s) = settings {
            for slug in &s.model_order {
                if let Some(row) = by_slug.remove(slug) {
                    emitted.insert(slug.clone());
                    ordered.push(row);
                }
            }
        }

        for slug in natural_order {
            if !emitted.contains(&slug)
                && let Some(row) = by_slug.remove(&slug)
            {
                ordered.push(row);
            }
        }

        ordered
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

    fn render_toolbar(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let providers = store.providers();
        let total = providers.len();
        let enabled_count = providers.iter().filter(|p| p.enabled).count();

        let checked_label = match store.providers_last_checked_ms() {
            Some(ts) => {
                let rel = format_relative_time(ts, now_ms());

                tr!(cx, "providers_page.checked_ago", time = rel)
            }
            None => tr!(cx, "providers_page.checked_never"),
        };

        let refresh_inner = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(if self.probing_all {
                Spinner::new().size(px(13.0)).into_any_element()
            } else {
                Icon::new(IconName::RefreshCw)
                    .size(px(13.0))
                    .color(theme.fg_primary)
                    .into_any_element()
            })
            .child(if self.probing_all {
                tr!(cx, "providers_page.checking")
            } else {
                tr!(cx, "providers_page.refresh_status")
            });

        let hover_bg = theme.bg_control_hover;

        let refresh_btn = div()
            .id("providers-refresh-all")
            .flex()
            .items_center()
            .h(px(28.0))
            .px(px(10.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_primary)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.refresh_all_statuses(cx);
            }))
            .child(refresh_inner);

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(18.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        Badge::new(tr!(
                            cx,
                            "providers_page.enabled_summary",
                            enabled = enabled_count,
                            total = total
                        ))
                        .tone(UiTone::Neutral),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(checked_label),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(refresh_btn)
                    .child(
                        Button::new("providers-add-btn", tr!(cx, "providers_page.add_provider"))
                            .size(UiSize::Sm)
                            .primary()
                            .icon(IconName::Plus)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.open_add_provider_wizard(cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_master_rail(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let providers = store.providers().to_vec();
        let default_id = store.default_provider_id().clone();

        let global_env_active_count = store
            .global_env()
            .iter()
            .filter(|entry| entry.enabled && !entry.name.trim().is_empty())
            .count();

        let hover_bg = theme.bg_control_hover;

        let mut list = div().flex().flex_col().gap(px(4.0)).p(px(10.0)).child(
            div()
                .px(px(8.0))
                .pb(px(4.0))
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_muted)
                .child(tr!(cx, "providers_page.rail_providers")),
        );

        for (index, provider) in providers.iter().enumerate() {
            let selected = self.selection == RailSelection::Provider(provider.id.clone());
            let is_default = provider.id == default_id;
            let status_snap = store.provider_status(&provider.id);

            let (dot_tone, status_subtitle) = if !provider.enabled {
                (UiTone::Neutral, tr!(cx, "providers_page.status_disabled"))
            } else if self.probing_all && status_snap.is_none() {
                (UiTone::Neutral, tr!(cx, "providers_page.checking"))
            } else if let Some(snap) = status_snap {
                match snap.status {
                    ProviderStatusState::Ready => {
                        let label = snap
                            .version
                            .as_ref()
                            .map(|ver| SharedString::from(format!("v{ver}")))
                            .unwrap_or_else(|| tr!(cx, "providers_page.status_ready"));

                        (UiTone::Ok, label)
                    }
                    ProviderStatusState::NotFound => {
                        (UiTone::Danger, tr!(cx, "providers_page.status_not_found"))
                    }
                    ProviderStatusState::Error => {
                        (UiTone::Danger, tr!(cx, "providers_page.status_error"))
                    }
                    ProviderStatusState::Disabled => {
                        (UiTone::Neutral, tr!(cx, "providers_page.status_disabled"))
                    }
                }
            } else {
                (UiTone::Neutral, tr!(cx, "providers_page.status_unknown"))
            };

            let logo = ProviderLogo::resolve(Some(provider.kind()), Some(provider.icon.as_str()));
            let provider_id_select = provider.id.clone();
            let provider_id_toggle = provider.id.clone();

            let mut title_row = div().flex().items_center().gap(px(5.0)).min_w_0().child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.5))
                    .font_weight(if selected {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if provider.enabled {
                        theme.fg_primary
                    } else {
                        theme.fg_muted
                    })
                    .child(provider.name.clone()),
            );

            if is_default {
                title_row = title_row.child(
                    Badge::new(tr!(cx, "providers_page.default_badge")).tone(UiTone::Accent),
                );
            }

            let mut row = div()
                .id(("provider-rail-row", index))
                .debug_selector({
                    let id = provider.id.clone();

                    move || format!("provider-rail-row:{}", id.as_str())
                })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(9.0))
                .py(px(8.0))
                .rounded(px(9.0))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.select_provider(provider_id_select.clone(), cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .flex_1()
                        .min_w_0()
                        .child(
                            ProviderIcon::new(logo)
                                .size(px(16.0))
                                .color(if provider.enabled {
                                    theme.fg_primary
                                } else {
                                    theme.fg_muted
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .flex_1()
                                .min_w_0()
                                .child(title_row)
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(StatusDot::new(dot_tone).size(6.0))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_size(px(11.0))
                                                .text_color(theme.fg_muted)
                                                .child(status_subtitle),
                                        ),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            ToggleSwitch::new(("provider-enable-toggle", index), provider.enabled)
                                .on_toggle(cx.listener(move |this, &checked, _window, cx| {
                                    this.toggle_provider_enabled(&provider_id_toggle, checked, cx);
                                })),
                        ),
                );

            if selected {
                row = row.bg(theme.bg_control);
            }

            list = list.child(row);
        }

        let global_selected = self.selection == RailSelection::GlobalEnv;

        let mut global_row =
            div()
                .id("provider-rail-global-env")
                .debug_selector(|| "provider-rail-global-env".to_string())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(9.0))
                .py(px(8.0))
                .rounded(px(9.0))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.select_global_env(cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(Icon::new(IconName::KeyRound).size(px(15.0)).color(
                            if global_selected {
                                theme.fg_primary
                            } else {
                                theme.fg_muted
                            },
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.5))
                                .font_weight(if global_selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(if global_selected {
                                    theme.fg_primary
                                } else {
                                    theme.fg_muted
                                })
                                .child(tr!(cx, "providers_page.global_env")),
                        ),
                );

        if global_env_active_count > 0 {
            global_row = global_row
                .child(Badge::new(global_env_active_count.to_string()).tone(UiTone::Neutral));
        }

        if global_selected {
            global_row = global_row.bg(theme.bg_control);
        }

        list = list
            .child(div().my(px(6.0)).child(Divider::horizontal()))
            .child(
                div()
                    .px(px(8.0))
                    .pb(px(4.0))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "providers_page.rail_shared")),
            )
            .child(global_row);

        div()
            .relative()
            .w(px(224.0))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_canvas)
            .child(
                div()
                    .id("providers-rail-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.rail_scroll)
                    .child(list),
            )
            .child(Scrollbar::vertical(self.rail_scroll.clone()))
            .into_any_element()
    }

    fn render_provider_detail(&self, cx: &Context<Self>) -> AnyElement {
        let Some(draft) = &self.provider_draft else {
            return div().into_any_element();
        };

        let theme = cx.theme();
        let store = self.store.read(cx);
        let is_default = store.default_provider_id() == &draft.base.id;
        let provider_id = draft.base.id.clone();
        let provider_name = draft.name_input.read(cx).text().trim().to_string();

        let display_title = if provider_name.is_empty() {
            draft.base.name.clone()
        } else {
            provider_name
        };

        let logo = ProviderLogo::resolve(Some(draft.base.kind()), Some(draft.base.icon.as_str()));
        let driver_label = driver_display_label(draft.base.kind());

        let mut left_actions = div().flex().items_center().gap(px(6.0));

        if !is_default && draft.base.enabled {
            let id_for_default = provider_id.clone();

            left_actions = left_actions.child(
                Button::new(
                    "provider-set-default",
                    tr!(cx, "providers_page.set_default"),
                )
                .size(UiSize::Sm)
                .secondary()
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.set_as_default_provider(id_for_default.clone(), cx);
                })),
            );
        }

        left_actions = left_actions.child(
            Button::new(
                "provider-verify-btn",
                if draft.verifying {
                    tr!(cx, "providers_page.verifying")
                } else {
                    tr!(cx, "providers_page.verify")
                },
            )
            .size(UiSize::Sm)
            .secondary()
            .icon(IconName::Play)
            .disabled(draft.verifying)
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.verify_current_draft(cx);
            })),
        );

        if draft.base.is_builtin {
            let id_reset = provider_id.clone();
            let name_reset = display_title.clone();

            left_actions = left_actions.child(
                Button::new(
                    "provider-reset-btn",
                    tr!(cx, "providers_page.reset_default"),
                )
                .size(UiSize::Sm)
                .ghost()
                .icon(IconName::RotateCcw)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.submodal = Some(ProvidersSubmodal::ConfirmReset {
                        provider_id: id_reset.clone(),
                        name: name_reset.clone(),
                    });

                    cx.notify();
                })),
            );
        } else {
            let id_del = provider_id.clone();
            let name_del = display_title.clone();

            left_actions = left_actions.child(
                IconButton::new("provider-delete-btn", IconName::Trash)
                    .size(UiSize::Sm)
                    .ghost()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.submodal = Some(ProvidersSubmodal::ConfirmDelete {
                            provider_id: id_del.clone(),
                            name: name_del.clone(),
                        });

                        cx.notify();
                    })),
            );
        }

        let mut title_row = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .min_w_0()
            .child(
                ProviderIcon::new(logo)
                    .size(px(20.0))
                    .color(theme.fg_primary),
            )
            .child(
                div()
                    .debug_selector(|| "provider-detail-title".to_string())
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(16.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(display_title.clone()),
            );

        if !display_title.eq_ignore_ascii_case(driver_label) {
            title_row = title_row.child(Badge::new(driver_label).tone(UiTone::Neutral));
        }

        title_row = title_row.child(
            Badge::new(if draft.base.is_builtin {
                tr!(cx, "providers_page.builtin_badge")
            } else {
                tr!(cx, "providers_page.custom_badge")
            })
            .tone(UiTone::Neutral),
        );

        if is_default {
            title_row = title_row
                .child(Badge::new(tr!(cx, "providers_page.default_badge")).tone(UiTone::Accent));
        }

        let header = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .w_full()
            .pb(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(title_row)
            .child(left_actions);

        let mut body = div().flex().flex_col().gap(px(18.0)).w_full().child(header);

        if let Some(verify_snap) = &draft.verify_result {
            body = body.child(render_verify_banner(verify_snap, cx));
        }

        body = body
            .child(self.render_identity_and_runtime_section(draft, cx))
            .child(self.render_prompt_cache_section(draft, cx))
            .child(self.render_models_section(draft, cx))
            .child(self.render_env_section(EnvEditorTarget::Provider, cx));

        body.into_any_element()
    }

    fn render_identity_and_runtime_section(
        &self,
        draft: &ProviderDraft,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let mut group = SettingGroup::new().row(
            SettingRow::new(tr!(cx, "providers_page.display_name"))
                .stacked()
                .control(draft.name_input.clone()),
        );

        if matches!(draft.base.options, ProviderOptions::Acp(_)) {
            let hover_bg = theme.bg_control_hover;

            let mut icon_row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .w_full();

            for (index, &(key, logo)) in ACP_ICON_OPTIONS.iter().enumerate() {
                let selected = ProviderLogo::resolve(None, Some(&draft.base.icon)) == Some(logo);

                let mut chip = div()
                    .id(("acp-icon-choice", index))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(30.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(if selected {
                        theme.accent_border
                    } else {
                        theme.border_subtle
                    })
                    .bg(if selected {
                        theme.accent_soft
                    } else {
                        theme.bg_panel
                    })
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_bg))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if let Some(draft) = &mut this.provider_draft {
                            draft.base.icon = key.to_string();

                            this.save_discrete_provider_change(cx);
                        }
                    }))
                    .child(ProviderIcon::new(Some(logo)).size(px(15.0)));

                if selected {
                    chip = chip.text_color(theme.accent);
                }

                icon_row = icon_row.child(chip);
            }

            group = group.row(
                SettingRow::new(tr!(cx, "providers_page.icon_label"))
                    .stacked()
                    .control(icon_row),
            );
        }

        let binary_label = if matches!(draft.base.options, ProviderOptions::Acp(_)) {
            tr!(cx, "providers_page.command_label")
        } else {
            tr!(cx, "providers_page.binary_path")
        };

        group = group.row(
            SettingRow::new(binary_label)
                .stacked()
                .control(draft.binary_input.clone()),
        );

        let dir_label = match &draft.base.options {
            ProviderOptions::Claude(_) => Some(tr!(cx, "providers_page.config_dir_claude")),
            ProviderOptions::Codex(_) => Some(tr!(cx, "providers_page.config_dir_codex")),
            ProviderOptions::Dsh(_) => Some(tr!(cx, "providers_page.config_dir_dsh")),
            ProviderOptions::Antigravity(_) | ProviderOptions::Acp(_) => None,
        };

        if let Some(label) = dir_label {
            let dir_input_for_browse = draft.dir_input.clone();
            let prompt_label = label.clone();

            group = group.row(
                SettingRow::new(label).stacked().control(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .w_full()
                        .child(div().flex_1().min_w_0().child(draft.dir_input.clone()))
                        .child(
                            Button::new("provider-browse-dir", tr!(cx, "common.browse"))
                                .size(UiSize::Sm)
                                .secondary()
                                .icon(IconName::FolderOpen)
                                .on_click(cx.listener(move |this, _event, window, cx| {
                                    this.browse_directory_for_input(
                                        dir_input_for_browse.clone(),
                                        prompt_label.clone(),
                                        true,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                ),
            );
        }

        let (endpoint_label, api_key_label) = custom_api_field_labels(&draft.base.options, cx);

        group = group.row(
            SettingRow::new(endpoint_label).stacked().control(
                div()
                    .debug_selector(|| "provider-api-endpoint".to_string())
                    .w_full()
                    .child(draft.api_endpoint_input.clone()),
            ),
        );

        let api_key_has_typed = !draft.api_key_input.read(cx).text().is_empty();
        let api_key_redacted = draft.api_key_redacted;
        let api_key_revealed = draft.api_key_revealed;

        let mut api_key_row = div().flex().items_center().gap(px(6.0)).w_full().child(
            div()
                .debug_selector(|| "provider-api-key".to_string())
                .flex_1()
                .min_w_0()
                .child(draft.api_key_input.clone()),
        );

        if api_key_has_typed {
            api_key_row = api_key_row.child(
                IconButton::new(
                    "provider-api-key-reveal",
                    if api_key_revealed {
                        IconName::EyeOff
                    } else {
                        IconName::Eye
                    },
                )
                .size(UiSize::Sm)
                .ghost()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    if let Some(draft) = &mut this.provider_draft {
                        draft.api_key_revealed = !draft.api_key_revealed;

                        let masked = !draft.api_key_revealed;
                        let input = draft.api_key_input.clone();

                        input.update(cx, |view, cx| {
                            view.set_masked(masked, cx);
                        });

                        cx.notify();
                    }
                })),
            );
        }

        if api_key_redacted {
            api_key_row = api_key_row.child(
                Button::new(
                    "provider-api-key-clear",
                    tr!(cx, "providers_page.clear_api_key"),
                )
                .size(UiSize::Sm)
                .secondary()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    let placeholder = tr!(cx, "providers_page.custom_api_key_placeholder");

                    if let Some(draft) = &mut this.provider_draft {
                        draft.api_key_redacted = false;
                        draft.api_key_revealed = false;
                        draft.text_dirty = true;

                        let input = draft.api_key_input.clone();

                        input.update(cx, |view, cx| {
                            view.set_value("", cx);
                            view.set_masked(true, cx);
                            view.set_placeholder(placeholder, cx);
                        });
                    }

                    this.flush_pending_saves(cx);
                })),
            );
        }

        group = group.row(
            SettingRow::new(api_key_label)
                .stacked()
                .control(api_key_row),
        );

        let args_label = if matches!(draft.base.options, ProviderOptions::Acp(_)) {
            tr!(cx, "providers_page.acp_args")
        } else {
            tr!(cx, "providers_page.extra_args")
        };

        group = group.row(
            SettingRow::new(args_label)
                .stacked()
                .control(draft.args_input.clone()),
        );

        let mode_opt = default_mode_option_for_provider(&draft.base);

        let has_native_auto = mode_opt
            .options
            .iter()
            .any(|choice| choice.value.eq_ignore_ascii_case("auto"));

        let mut perm_options: Vec<SelectOption> = Vec::new();
        let mut perm_values: Vec<Option<String>> = Vec::new();

        if !has_native_auto {
            perm_options.push(SelectOption::new("Auto"));
            perm_values.push(None);
        }

        for choice in &mode_opt.options {
            let opt = if let Some(desc) = &choice.description {
                SelectOption::with_description(choice.name.clone(), desc.clone())
            } else {
                SelectOption::new(choice.name.clone())
            };

            let is_full = is_full_access_mode(&choice.value, Some(&choice.name));

            perm_options.push(opt.warn_highlight(is_full));
            perm_values.push(Some(choice.value.clone()));
        }

        let effective_default_mode = resolve_provider_default_mode(&draft.base);

        let selected_perm_index = effective_default_mode
            .as_deref()
            .and_then(|target| {
                perm_values
                    .iter()
                    .position(|val| val.as_deref() == Some(target))
            })
            .or_else(|| perm_values.iter().position(Option::is_none))
            .unwrap_or(0);

        let selected_perm_is_full = perm_values
            .get(selected_perm_index)
            .and_then(|val| val.as_deref())
            .is_some_and(|val| is_full_access_mode(val, None));

        let perm_select_open = self.active_select == Some(ActiveSelectMenu::Permission);

        group = group.row(
            SettingRow::new(tr!(cx, "providers_page.default_permission")).control(
                Select::new(
                    "provider-default-permission",
                    perm_options,
                    selected_perm_index,
                    perm_select_open,
                )
                .align(SelectAlign::Right)
                .min_width(px(164.0))
                .warn_highlight(selected_perm_is_full)
                .priority(PROVIDERS_SELECT_PRIORITY)
                .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                    this.active_select = open.then_some(ActiveSelectMenu::Permission);

                    cx.notify();
                }))
                .on_select(cx.listener(
                    move |this, &index: &usize, _window, cx| {
                        this.active_select = None;

                        let chosen = perm_values.get(index).cloned().flatten();

                        this.mutate_model_settings(cx, |settings| {
                            settings.default_mode = chosen;
                        });
                    },
                )),
            ),
        );

        if let ProviderOptions::Antigravity(opts) = &draft.base.options {
            let auto_allow_mcp = opts.auto_allow_mcp_in_auto_mode;

            group = group.row(
                SettingRow::new(tr!(cx, "providers_page.antigravity_auto_allow_mcp")).control(
                    div()
                        .debug_selector(|| "provider-antigravity-auto-allow-mcp".to_string())
                        .child(
                            ToggleSwitch::new(
                                "provider-antigravity-auto-allow-mcp",
                                auto_allow_mcp,
                            )
                            .on_toggle(cx.listener(
                                |this, &checked, _window, cx| {
                                    if let Some(draft) = &mut this.provider_draft
                                        && let ProviderOptions::Antigravity(opts) =
                                            &mut draft.base.options
                                    {
                                        opts.auto_allow_mcp_in_auto_mode = checked;

                                        this.save_discrete_provider_change(cx);
                                    }
                                },
                            )),
                        ),
                ),
            );
        }

        let debug_log = option_debug_log(&draft.base.options);

        group = group.row(
            SettingRow::new(tr!(cx, "providers_page.debug_log")).control(
                ToggleSwitch::new("provider-debug-log", debug_log).on_toggle(cx.listener(
                    |this, &checked, _window, cx| {
                        if let Some(draft) = &mut this.provider_draft {
                            set_option_debug_log(&mut draft.base.options, checked);

                            this.save_discrete_provider_change(cx);
                        }
                    },
                )),
            ),
        );

        let preview_text = self
            .materialize_provider_draft(cx)
            .map(|cfg| build_command_preview(&cfg, self.store.read(cx).global_env()))
            .unwrap_or_default();

        let copy_preview = preview_text.clone();

        group = group.row(
            SettingRow::new(tr!(cx, "providers_page.command_preview"))
                .stacked()
                .header_action(
                    Button::new("provider-copy-preview", tr!(cx, "common.copy"))
                        .size(UiSize::Xs)
                        .ghost()
                        .icon(IconName::Copy)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_preview.clone()));

                            this.push_toast(
                                ToastTone::Success,
                                tr!(cx, "providers_page.toast_command_copied"),
                                None,
                                cx,
                            );
                        })),
                )
                .control(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .bg(theme.bg_inline_code)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.5))
                        .line_height(px(17.0))
                        .text_color(theme.fg_primary)
                        .child(preview_text),
                ),
        );

        section_block(tr!(cx, "providers_page.section_identity"), group, theme)
    }

    fn render_prompt_cache_section(&self, draft: &ProviderDraft, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let ttl_index = match draft.base.prompt_cache_ttl {
            None | Some(PromptCacheTtl::Off) => 0,
            Some(PromptCacheTtl::FiveMinutes) => 1,
            Some(PromptCacheTtl::OneHour) => 2,
            Some(PromptCacheTtl::Custom { .. }) => 3,
        };

        let mut group = SettingGroup::new().row(
            SettingRow::new(tr!(cx, "providers_page.section_cache")).control(
                SegmentedControl::new(
                    "provider-cache-ttl",
                    vec![
                        SegmentOption::text(tr!(cx, "providers_page.cache_off")),
                        SegmentOption::text(tr!(cx, "providers_page.cache_5m")),
                        SegmentOption::text(tr!(cx, "providers_page.cache_1h")),
                        SegmentOption::text(tr!(cx, "providers_page.cache_custom")),
                    ],
                    ttl_index,
                )
                .on_select(cx.listener(|this, &index, _window, cx| {
                    if let Some(draft) = &mut this.provider_draft {
                        let parsed_custom = draft
                            .cache_minutes_input
                            .read(cx)
                            .text()
                            .trim()
                            .parse::<u32>()
                            .unwrap_or(DEFAULT_CUSTOM_CACHE_TTL_MINUTES)
                            .clamp(PROMPT_CACHE_TTL_MIN_MINUTES, PROMPT_CACHE_TTL_MAX_MINUTES);

                        draft.base.prompt_cache_ttl = match index {
                            1 => Some(PromptCacheTtl::FiveMinutes),
                            2 => Some(PromptCacheTtl::OneHour),
                            3 => Some(PromptCacheTtl::Custom {
                                minutes: parsed_custom,
                            }),
                            _ => None,
                        };

                        this.save_discrete_provider_change(cx);
                    }
                })),
            ),
        );

        if ttl_index == 3 {
            group = group.row(
                SettingRow::new(tr!(cx, "providers_page.cache_minutes_label"))
                    .control(div().w(px(120.0)).child(draft.cache_minutes_input.clone())),
            );
        }

        section_block(tr!(cx, "providers_page.section_cache"), group, theme)
    }

    fn render_models_section(&self, draft: &ProviderDraft, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let all_models = self.resolved_models(cx);
        let settings = draft.base.models.as_ref();

        let default_model_slug = settings.and_then(|s| s.default_model.as_deref());
        let default_effort = settings.and_then(|s| s.default_thought_level.as_deref());

        let mut model_select_options =
            vec![SelectOption::new(tr!(cx, "providers_page.model_auto"))];

        let mut model_slugs: Vec<Option<String>> = vec![None];

        for row in &all_models {
            if !row.is_hidden {
                model_select_options.push(SelectOption::new(row.name.clone()));

                model_slugs.push(Some(row.slug.clone()));
            }
        }

        let selected_model_index = default_model_slug
            .and_then(|target| {
                model_slugs
                    .iter()
                    .position(|slug| slug.as_deref() == Some(target))
            })
            .unwrap_or(0);

        let (effort_values, effort_options) = collect_provider_effort_choices(
            &all_models,
            settings,
            tr!(cx, "providers_page.effort_auto"),
        );

        let selected_effort_index = default_effort
            .and_then(|target| {
                effort_values
                    .iter()
                    .position(|val| val.as_deref() == Some(target))
            })
            .unwrap_or(0);

        let model_select_open = self.active_select == Some(ActiveSelectMenu::Model);
        let effort_select_open = self.active_select == Some(ActiveSelectMenu::Effort);

        let defaults_row = div()
            .debug_selector(|| "provider-model-defaults-row".to_string())
            .flex()
            .items_center()
            .gap(px(14.0))
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "providers_page.default_model")),
                    )
                    .child(
                        Select::new(
                            "provider-default-model",
                            model_select_options,
                            selected_model_index,
                            model_select_open,
                        )
                        .align(SelectAlign::Left)
                        .min_width(px(200.0))
                        .priority(PROVIDERS_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.active_select = open.then_some(ActiveSelectMenu::Model);

                            cx.notify();
                        }))
                        .on_select(cx.listener(
                            move |this, &index: &usize, _window, cx| {
                                this.active_select = None;

                                let chosen = model_slugs.get(index).cloned().flatten();

                                this.mutate_model_settings(cx, |settings| {
                                    settings.default_model = chosen;
                                });
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "providers_page.default_effort")),
                    )
                    .child(
                        Select::new(
                            "provider-default-effort",
                            effort_options,
                            selected_effort_index,
                            effort_select_open,
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(164.0))
                        .priority(PROVIDERS_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.active_select = open.then_some(ActiveSelectMenu::Effort);

                            cx.notify();
                        }))
                        .on_select(cx.listener(
                            move |this, &index: &usize, _window, cx| {
                                this.active_select = None;

                                let chosen = effort_values.get(index).cloned().flatten();

                                this.mutate_model_settings(cx, |settings| {
                                    settings.default_thought_level = chosen;
                                });
                            },
                        )),
                    ),
            );

        let mut content = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .child(defaults_row);

        if all_models.len() > 6 {
            content = content.child(draft.model_search_input.clone());
        }

        let filter_query = draft
            .model_search_input
            .read(cx)
            .text()
            .trim()
            .to_ascii_lowercase();

        let filtered: Vec<&ResolvedModelRow> = all_models
            .iter()
            .filter(|row| {
                filter_query.is_empty()
                    || row.slug.to_ascii_lowercase().contains(&filter_query)
                    || row.name.to_ascii_lowercase().contains(&filter_query)
            })
            .collect();

        let favs: Vec<&ResolvedModelRow> = filtered
            .iter()
            .copied()
            .filter(|row| row.is_favorite)
            .collect();

        let others: Vec<&ResolvedModelRow> = filtered
            .iter()
            .copied()
            .filter(|row| !row.is_favorite)
            .collect();

        if all_models.is_empty() {
            content = content.child(
                div()
                    .w_full()
                    .px(px(14.0))
                    .py(px(14.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_canvas)
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "providers_page.models_empty")),
            );
        } else {
            if !favs.is_empty() {
                content = content.child(self.render_model_group(
                    Some(tr!(cx, "providers_page.models_favorites")),
                    &favs,
                    cx,
                ));
            }

            if !others.is_empty() {
                content = content.child(self.render_model_group(None, &others, cx));
            }
        }

        let mut header_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(tr!(cx, "providers_page.section_models")),
            );

        let mut right_actions = div().flex().items_center().gap(px(6.0));

        right_actions = right_actions
            .child(
                Button::new(
                    "provider-refresh-models",
                    if draft.refreshing_models {
                        tr!(cx, "providers_page.refreshing_models")
                    } else {
                        tr!(cx, "providers_page.refresh_models")
                    },
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::RefreshCw)
                .disabled(draft.refreshing_models)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.refresh_current_provider_models(cx);
                })),
            )
            .child(
                Button::new(
                    "provider-add-custom-model",
                    tr!(cx, "providers_page.add_custom_model"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Plus)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.open_model_edit_modal(None, cx);
                })),
            );

        header_bar = header_bar.child(right_actions);

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .child(header_bar)
            .child(content)
            .into_any_element()
    }

    fn render_model_group(
        &self,
        title: Option<SharedString>,
        rows: &[&ResolvedModelRow],
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let mut group_card = div()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .overflow_hidden();

        let row_hover_bg = theme.bg_canvas;
        let drop_bg = theme.accent_soft;
        let drop_border = theme.accent;

        for (index, row) in rows.iter().enumerate() {
            let slug_fav = row.slug.clone();
            let slug_hide = row.slug.clone();
            let slug_edit = row.slug.clone();
            let slug_delete = row.slug.clone();
            let slug_drag = row.slug.clone();
            let slug_can_drop = row.slug.clone();
            let slug_drag_over = row.slug.clone();
            let slug_on_drop = row.slug.clone();
            let row_is_favorite = row.is_favorite;
            let show_slug_tag = !row.name.eq_ignore_ascii_case(&row.slug);

            let mut name_and_id = div()
                .flex()
                .items_baseline()
                .gap(px(6.0))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if row.is_hidden {
                            theme.fg_muted
                        } else {
                            theme.fg_primary
                        })
                        .child(row.name.clone()),
                );

            if show_slug_tag {
                name_and_id = name_and_id.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.5))
                        .text_color(theme.fg_muted)
                        .child(row.slug.clone()),
                );
            }

            if !row.is_discovered {
                name_and_id = name_and_id.child(
                    div()
                        .flex_shrink_0()
                        .px(px(5.0))
                        .py(px(0.5))
                        .rounded(px(4.0))
                        .bg(if row.is_hidden {
                            theme.bg_control
                        } else {
                            theme.accent_soft
                        })
                        .text_size(px(9.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if row.is_hidden {
                            theme.fg_muted
                        } else {
                            theme.accent
                        })
                        .child(tr!(cx, "providers_page.custom_badge")),
                );
            }

            if let Some(spec) = self
                .provider_draft
                .as_ref()
                .and_then(|draft| draft.base.models.as_ref())
                .and_then(|settings| settings.thought_level_spec(&row.slug))
            {
                match &spec.supported {
                    ModelThoughtLevelsPolicy::Disabled => {
                        name_and_id = name_and_id.child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.0))
                                .py(px(0.5))
                                .rounded(px(4.0))
                                .bg(theme.bg_control)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "providers_page.efforts_off_badge")),
                        );
                    }
                    ModelThoughtLevelsPolicy::Custom { levels } => {
                        name_and_id = name_and_id.child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.0))
                                .py(px(0.5))
                                .rounded(px(4.0))
                                .bg(theme.bg_control)
                                .text_size(px(9.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_secondary)
                                .child(tr!(
                                    cx,
                                    "providers_page.efforts_custom_badge",
                                    count = levels.len()
                                )),
                        );
                    }
                    ModelThoughtLevelsPolicy::Inherit => {}
                }

                if spec.supported != ModelThoughtLevelsPolicy::Disabled
                    && let Some(default_lvl) = spec
                        .default_level
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                {
                    let display = match &spec.supported {
                        ModelThoughtLevelsPolicy::Custom { levels } => levels
                            .iter()
                            .find(|item| item.value == default_lvl)
                            .map(ThoughtLevelOption::display_label)
                            .unwrap_or_else(|| format_thought_level_label(default_lvl)),
                        _ => format_thought_level_label(default_lvl),
                    };

                    name_and_id = name_and_id.child(
                        div()
                            .flex_shrink_0()
                            .px(px(5.0))
                            .py(px(0.5))
                            .rounded(px(4.0))
                            .bg(theme.bg_control)
                            .text_size(px(9.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_secondary)
                            .child(tr!(
                                cx,
                                "providers_page.effort_default_badge",
                                level = display
                            )),
                    );
                }
            }

            let mut left = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .child(compact_row_icon_button(
                            SharedString::from(format!("model-star-{}", row.slug)),
                            IconName::Star,
                            row.is_favorite && !row.is_hidden,
                            theme,
                            cx.listener(move |this, _event, _window, cx| {
                                this.mutate_model_settings(cx, |settings| {
                                    if let Some(pos) = settings
                                        .favorite_models
                                        .iter()
                                        .position(|item| item == &slug_fav)
                                    {
                                        settings.favorite_models.remove(pos);
                                    } else {
                                        settings.favorite_models.push(slug_fav.clone());
                                    }
                                });
                            }),
                        )),
                )
                .child(name_and_id);

            if row.is_hidden {
                left = left.opacity(0.48);
            }

            let mut actions = div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .flex_shrink_0()
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .child(compact_row_icon_button(
                    SharedString::from(format!("model-edit-{}", row.slug)),
                    IconName::Pencil,
                    false,
                    theme,
                    cx.listener(move |this, _event, _window, cx| {
                        let target = this
                            .resolved_models(cx)
                            .into_iter()
                            .find(|item| item.slug == slug_edit);

                        if let Some(model_row) = target {
                            this.open_model_edit_modal(Some(&model_row), cx);
                        }
                    }),
                ));

            if !row.is_discovered {
                actions = actions.child(compact_row_icon_button(
                    SharedString::from(format!("model-delete-{}", row.slug)),
                    IconName::Trash,
                    false,
                    theme,
                    cx.listener(move |this, _event, _window, cx| {
                        this.mutate_model_settings(cx, |settings| {
                            settings
                                .custom_models
                                .retain(|item| item.slug != slug_delete);

                            settings.favorite_models.retain(|item| item != &slug_delete);
                            settings.hidden_models.retain(|item| item != &slug_delete);
                            settings.model_order.retain(|item| item != &slug_delete);
                            settings.model_thought_specs.remove(&slug_delete);

                            if settings.default_model.as_deref() == Some(slug_delete.as_str()) {
                                settings.default_model = None;
                            }
                        });
                    }),
                ));
            }

            actions = actions.child(compact_row_icon_button(
                SharedString::from(format!("model-hide-{}", row.slug)),
                if row.is_hidden {
                    IconName::Eye
                } else {
                    IconName::EyeOff
                },
                false,
                theme,
                cx.listener(move |this, _event, _window, cx| {
                    this.mutate_model_settings(cx, |settings| {
                        if let Some(pos) = settings
                            .hidden_models
                            .iter()
                            .position(|item| item == &slug_hide)
                        {
                            settings.hidden_models.remove(pos);
                        } else {
                            settings.hidden_models.push(slug_hide.clone());
                        }
                    });
                }),
            ));

            let drag_payload = DraggedModelItem {
                slug: slug_drag,
                name: row.name.clone(),
                is_favorite: row_is_favorite,
                group_index: index,
            };

            let row_debug_slug = row.slug.clone();

            let mut item_row = div()
                .id(SharedString::from(format!("model-row-{}", row.slug)))
                .debug_selector(move || format!("provider-model-row:{row_debug_slug}"))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .h(px(28.0))
                .px(px(8.0))
                .cursor_grab()
                .hover(move |style| style.bg(row_hover_bg))
                .on_drag(drag_payload, |dragged, offset, _window, cx| {
                    cx.new(|_| DraggedModelPreview {
                        name: dragged.name.clone(),
                        slug: dragged.slug.clone(),
                        cursor_offset: offset,
                    })
                })
                .can_drop(move |value, _window, _cx| {
                    value
                        .downcast_ref::<DraggedModelItem>()
                        .is_some_and(|item| {
                            item.slug != slug_can_drop && item.is_favorite == row_is_favorite
                        })
                })
                .drag_over::<DraggedModelItem>(move |style, dragged, _window, _cx| {
                    if dragged.slug == slug_drag_over || dragged.is_favorite != row_is_favorite {
                        return style;
                    }

                    let highlighted = style.bg(drop_bg);

                    if dragged.group_index < index {
                        highlighted.border_b_2().border_color(drop_border)
                    } else {
                        highlighted.border_t_2().border_color(drop_border)
                    }
                })
                .on_drop(
                    cx.listener(move |this, dragged: &DraggedModelItem, _window, cx| {
                        if dragged.slug != slug_on_drop && dragged.is_favorite == row_is_favorite {
                            this.reorder_model_to_target(&dragged.slug, &slug_on_drop, cx);
                        }
                    }),
                )
                .child(left)
                .child(actions);

            if index > 0 {
                item_row = item_row.border_t_1().border_color(theme.border_subtle);
            }

            group_card = group_card.child(item_row);
        }

        let Some(label) = title else {
            return group_card.into_any_element();
        };

        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .w_full()
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_muted)
                    .child(label),
            )
            .child(group_card)
            .into_any_element()
    }

    fn render_global_env_detail(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let header = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .w_full()
            .pb(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    .child(
                        Icon::new(IconName::KeyRound)
                            .size(px(18.0))
                            .color(theme.accent),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "providers_page.global_env")),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .w_full()
            .child(header)
            .child(Banner::new(
                UiTone::Neutral,
                tr!(cx, "providers_page.global_env_precedence"),
            ))
            .child(self.render_env_section(EnvEditorTarget::Global, cx))
            .into_any_element()
    }

    fn render_env_section(&self, target: EnvEditorTarget, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();

        let (rows, presets, selected_preset_index): (&[EnvRowDraft], &[&str], usize) = match target
        {
            EnvEditorTarget::Provider => {
                let Some(draft) = &self.provider_draft else {
                    return div().into_any_element();
                };

                (
                    draft.env_rows.as_slice(),
                    quick_add_env_presets(Some(draft.base.kind())),
                    draft.selected_env_preset_index,
                )
            }
            EnvEditorTarget::Global => (
                self.global_env_draft.rows.as_slice(),
                quick_add_env_presets(None),
                self.global_env_draft.selected_preset_index,
            ),
        };

        let active_global_names: HashSet<String> = if target == EnvEditorTarget::Provider {
            self.store
                .read(cx)
                .global_env()
                .iter()
                .filter(|entry| entry.enabled && !entry.name.trim().is_empty())
                .map(|entry| entry.name.trim().to_string())
                .collect()
        } else {
            HashSet::new()
        };

        let mut name_counts: HashMap<String, usize> = HashMap::new();

        for row in rows {
            let trimmed = row.name_input.read(cx).text().trim().to_string();

            if !trimmed.is_empty() {
                *name_counts.entry(trimmed).or_insert(0) += 1;
            }
        }

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(tr!(cx, "providers_page.section_env")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Button::new(
                            format!("env-paste-btn-{target:?}"),
                            tr!(cx, "providers_page.env_paste"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::FileText)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.open_paste_env_modal(target, cx);
                            },
                        )),
                    )
                    .child(
                        Button::new(
                            format!("env-add-btn-{target:?}"),
                            tr!(cx, "providers_page.env_add"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Plus)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.add_env_row(target, None, cx);
                            },
                        )),
                    ),
            );

        let presets_row: Option<AnyElement> = if presets.is_empty() {
            None
        } else {
            let clamped_preset_index = selected_preset_index.min(presets.len().saturating_sub(1));
            let selected_preset_key = presets[clamped_preset_index];
            let selected_already_added = name_counts.contains_key(selected_preset_key);
            let added_label = tr!(cx, "providers_page.env_preset_added");

            let preset_options: Vec<SelectOption> = presets
                .iter()
                .map(|&preset_key| {
                    let opt = SelectOption::new(preset_key);

                    if name_counts.contains_key(preset_key) {
                        opt.trailing_mono(added_label.clone())
                    } else {
                        opt
                    }
                })
                .collect();

            let preset_select_open =
                self.active_select == Some(ActiveSelectMenu::EnvPreset(target));

            let preset_add_debug = format!("env-preset-add-{target:?}");

            Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "providers_page.env_quick_add")),
                    )
                    .child(
                        Select::new(
                            format!("env-preset-select-{target:?}"),
                            preset_options,
                            clamped_preset_index,
                            preset_select_open,
                        )
                        .align(SelectAlign::Left)
                        .min_width(px(240.0))
                        .menu_width(px(300.0))
                        .priority(PROVIDERS_SELECT_PRIORITY)
                        .on_open_change(cx.listener(move |this, &open: &bool, _window, cx| {
                            this.active_select =
                                open.then_some(ActiveSelectMenu::EnvPreset(target));

                            cx.notify();
                        }))
                        .on_select(cx.listener(
                            move |this, &index: &usize, _window, cx| {
                                this.active_select = None;

                                this.set_selected_env_preset_index(target, index, cx);
                            },
                        )),
                    )
                    .child(
                        div()
                            .debug_selector(move || preset_add_debug.clone())
                            .child(
                                IconButton::new(
                                    SharedString::from(format!("env-preset-add-btn-{target:?}")),
                                    IconName::Plus,
                                )
                                .size(UiSize::Md)
                                .soft()
                                .rounded_full()
                                .disabled(selected_already_added)
                                .on_click(cx.listener(
                                    move |this, _event, _window, cx| {
                                        this.active_select = None;

                                        this.add_selected_env_preset(target, cx);
                                    },
                                )),
                            ),
                    )
                    .into_any_element(),
            )
        };

        let table: AnyElement = if rows.is_empty() {
            div()
                .w_full()
                .px(px(14.0))
                .py(px(14.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_canvas)
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "providers_page.env_empty"))
                .into_any_element()
        } else {
            let header_debug = format!("env-table-header-{target:?}");

            let table_header = div()
                .debug_selector(move || header_debug.clone())
                .flex()
                .items_center()
                .gap(px(6.0))
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .rounded_t(px(9.0))
                .bg(theme.bg_canvas)
                .border_b_1()
                .border_color(theme.border_subtle)
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .child(div().w(px(16.0)).flex_shrink_0())
                .child(
                    div()
                        .w(px(92.0))
                        .flex_shrink_0()
                        .child(tr!(cx, "providers_page.env_col_type")),
                )
                .child(
                    div()
                        .w(px(164.0))
                        .flex_shrink_0()
                        .child(tr!(cx, "providers_page.env_col_name")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(tr!(cx, "providers_page.env_col_value")),
                )
                .child(div().w(px(54.0)).flex_shrink_0());

            let mut list = div()
                .flex()
                .flex_col()
                .w_full()
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .child(table_header);

            let set_label = tr!(cx, "providers_page.env_mode_set");
            let unset_label = tr!(cx, "providers_page.env_mode_unset");
            let set_desc = tr!(cx, "providers_page.env_mode_set_desc");
            let unset_desc = tr!(cx, "providers_page.env_mode_unset_desc");

            for (index, row) in rows.iter().enumerate() {
                let row_id = row.id.clone();
                let name_text = row.name_input.read(cx).text().trim().to_string();
                let invalid_name = !name_text.is_empty() && !is_valid_provider_env_name(&name_text);

                let duplicate_name =
                    !name_text.is_empty() && name_counts.get(&name_text).copied().unwrap_or(0) > 1;

                let overrides_global = target == EnvEditorTarget::Provider
                    && !name_text.is_empty()
                    && active_global_names.contains(&name_text);

                let has_typed_value = !row.value_input.read(cx).text().is_empty();

                let id_enable = row_id.clone();
                let id_type_open = row_id.clone();
                let id_type_select = row_id.clone();
                let id_secret = row_id.clone();
                let id_reveal = row_id.clone();
                let id_remove = row_id.clone();

                let type_select_open = self.active_select
                    == Some(ActiveSelectMenu::EnvRowType(target, row_id.clone()));

                let type_options = vec![
                    SelectOption::with_description(set_label.clone(), set_desc.clone()),
                    SelectOption::with_description(unset_label.clone(), unset_desc.clone()),
                ];

                let mut meta_badges = div().flex().items_center().gap(px(6.0));
                let mut has_meta = false;

                if invalid_name {
                    has_meta = true;

                    meta_badges = meta_badges.child(
                        Badge::new(tr!(cx, "providers_page.env_invalid_name")).tone(UiTone::Danger),
                    );
                }

                if duplicate_name {
                    has_meta = true;

                    meta_badges = meta_badges.child(
                        Badge::new(tr!(cx, "providers_page.env_duplicate_name")).tone(UiTone::Warn),
                    );
                }

                if overrides_global {
                    has_meta = true;

                    meta_badges = meta_badges.child(
                        Badge::new(tr!(cx, "providers_page.env_overrides_global"))
                            .tone(UiTone::Accent),
                    );
                }

                let id_checkbox_debug = format!("env-checkbox-row-{index}");
                let id_type_debug = format!("env-type-row-{index}");
                let id_name_debug = format!("env-name-row-{index}");

                let mut controls_row = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .child(
                        div()
                            .debug_selector(move || id_checkbox_debug.clone())
                            .flex_shrink_0()
                            .child(
                                Checkbox::new(
                                    SharedString::from(format!("env-enabled-{row_id}")),
                                    row.enabled,
                                )
                                .on_toggle(cx.listener(
                                    move |this, &checked: &bool, _window, cx| {
                                        this.toggle_env_row_enabled(
                                            target, &id_enable, checked, cx,
                                        );
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(move || id_type_debug.clone())
                            .w(px(92.0))
                            .flex_shrink_0()
                            .child(
                                Select::new(
                                    SharedString::from(format!("env-type-{row_id}")),
                                    type_options,
                                    usize::from(row.unset),
                                    type_select_open,
                                )
                                .align(SelectAlign::Left)
                                .min_width(px(92.0))
                                .menu_width(px(236.0))
                                .priority(PROVIDERS_SELECT_PRIORITY)
                                .on_open_change(cx.listener(
                                    move |this, &open: &bool, _window, cx| {
                                        this.active_select = open.then(|| {
                                            ActiveSelectMenu::EnvRowType(
                                                target,
                                                id_type_open.clone(),
                                            )
                                        });

                                        cx.notify();
                                    },
                                ))
                                .on_select(cx.listener(
                                    move |this, &selected: &usize, _window, cx| {
                                        this.active_select = None;

                                        this.set_env_row_unset(
                                            target,
                                            &id_type_select,
                                            selected == 1,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(move || id_name_debug.clone())
                            .w(px(164.0))
                            .flex_shrink_0()
                            .child(row.name_input.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(row.value_input.clone()))
                    .child(
                        IconButton::new(
                            SharedString::from(format!("env-secret-{row_id}")),
                            IconName::Lock,
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .selected(row.sensitive)
                        .disabled(row.unset)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.toggle_env_row_sensitive(target, &id_secret, cx);
                            },
                        )),
                    );

                if row.sensitive && !row.unset && has_typed_value {
                    controls_row = controls_row.child(
                        IconButton::new(
                            SharedString::from(format!("env-reveal-{row_id}")),
                            if row.revealed {
                                IconName::EyeOff
                            } else {
                                IconName::Eye
                            },
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.toggle_env_row_reveal(target, &id_reveal, cx);
                            },
                        )),
                    );
                }

                controls_row = controls_row.child(
                    IconButton::new(
                        SharedString::from(format!("env-delete-{row_id}")),
                        IconName::Trash,
                    )
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.remove_env_row(target, &id_remove, cx);
                    })),
                );

                let mut row_container = div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .child(controls_row);

                if has_meta {
                    row_container = row_container.child(div().pl(px(22.0)).child(meta_badges));
                }

                if index > 0 {
                    row_container = row_container.border_t_1().border_color(theme.border_subtle);
                }

                list = list.child(row_container);
            }

            list.into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .child(header)
            .when_some(presets_row, |el, row| el.child(row))
            .child(table)
            .into_any_element()
    }

    fn render_submodal(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let submodal = self.submodal.as_ref()?;

        match submodal {
            ProvidersSubmodal::AddProvider(wizard) => Some(self.render_wizard_modal(wizard, cx)),
            ProvidersSubmodal::EditModel(dialog) => Some(self.render_model_edit_modal(dialog, cx)),
            ProvidersSubmodal::PasteEnv(dialog) => Some(self.render_paste_env_modal(dialog, cx)),
            ProvidersSubmodal::ConfirmReset { provider_id, name } => {
                let id_confirm = provider_id.clone();
                let entity_cancel = cx.entity().clone();
                let entity_confirm = cx.entity().clone();

                Some(
                    ConfirmDialog::new(
                        "confirm-reset-provider",
                        tr!(
                            cx,
                            "providers_page.confirm_reset_title",
                            name = name.as_str()
                        ),
                        tr!(cx, "providers_page.confirm_reset_message"),
                    )
                    .confirm_label(tr!(cx, "providers_page.reset_default"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .destructive(true)
                    .on_cancel(move |_window, cx| {
                        entity_cancel.update(cx, |this, cx| {
                            this.submodal = None;

                            cx.notify();
                        });
                    })
                    .on_confirm(move |_window, cx| {
                        let id = id_confirm.clone();

                        entity_confirm.update(cx, |this, cx| {
                            this.confirm_reset_provider(id, cx);
                        });
                    })
                    .into_any_element(),
                )
            }
            ProvidersSubmodal::ConfirmDelete { provider_id, name } => {
                let id_confirm = provider_id.clone();
                let entity_cancel = cx.entity().clone();
                let entity_confirm = cx.entity().clone();

                Some(
                    ConfirmDialog::new(
                        "confirm-delete-provider",
                        tr!(
                            cx,
                            "providers_page.confirm_delete_title",
                            name = name.as_str()
                        ),
                        tr!(cx, "providers_page.confirm_delete_message"),
                    )
                    .confirm_label(tr!(cx, "common.delete"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .destructive(true)
                    .on_cancel(move |_window, cx| {
                        entity_cancel.update(cx, |this, cx| {
                            this.submodal = None;

                            cx.notify();
                        });
                    })
                    .on_confirm(move |_window, cx| {
                        let id = id_confirm.clone();

                        entity_confirm.update(cx, |this, cx| {
                            this.confirm_delete_provider(id, cx);
                        });
                    })
                    .into_any_element(),
                )
            }
        }
    }

    fn render_wizard_modal(&self, wizard: &AddProviderWizard, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        match wizard.step {
            WizardStep::ChooseTemplate => {
                let query = wizard
                    .search_input
                    .read(cx)
                    .text()
                    .trim()
                    .to_ascii_lowercase();

                let native_items: &[(ProviderKind, &str, &str)] = &[
                    (ProviderKind::Antigravity, "Antigravity", "antigravity"),
                    (ProviderKind::Claude, "Claude Code", "claudecode"),
                    (ProviderKind::Codex, "Codex", "codex"),
                    (ProviderKind::Dsh, "DeepSeek", "deepseek"),
                ];

                let mut native_grid = div().flex().flex_wrap().gap(px(8.0)).w_full();

                for (idx, &(kind, label, icon_hint)) in native_items.iter().enumerate() {
                    if !query.is_empty() && !label.to_ascii_lowercase().contains(&query) {
                        continue;
                    }

                    let logo = ProviderLogo::resolve(Some(kind), Some(icon_hint));

                    native_grid = native_grid.child(
                        div()
                            .id(("wizard-native-card", idx))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .w(px(142.0))
                            .px(px(10.0))
                            .py(px(9.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_panel)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover_bg))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.select_wizard_template(WizardTemplate::Native(kind), cx);
                            }))
                            .child(ProviderIcon::new(logo).size(px(16.0)))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(label),
                            ),
                    );
                }

                let mut acp_grid = div().flex().flex_wrap().gap(px(8.0)).w_full();

                for (idx, preset) in ACP_PRESETS.iter().enumerate() {
                    if !query.is_empty()
                        && !preset.label.to_ascii_lowercase().contains(&query)
                        && !preset.id.to_ascii_lowercase().contains(&query)
                        && !preset.default_command.to_ascii_lowercase().contains(&query)
                    {
                        continue;
                    }

                    let logo = ProviderLogo::resolve(Some(ProviderKind::Acp), Some(preset.id));

                    acp_grid = acp_grid.child(
                        div()
                            .id(("wizard-acp-card", idx))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .w(px(142.0))
                            .px(px(10.0))
                            .py(px(9.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_panel)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover_bg))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.select_wizard_template(WizardTemplate::Acp(preset), cx);
                            }))
                            .child(ProviderIcon::new(logo).size(px(16.0)))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.fg_primary)
                                            .child(preset.label),
                                    )
                                    .when(!preset.default_command.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .font_family(theme.mono_font_family.clone())
                                                .text_size(px(10.5))
                                                .text_color(theme.fg_muted)
                                                .child(preset.default_command),
                                        )
                                    }),
                            ),
                    );
                }

                let body = div()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .w_full()
                    .child(wizard.search_input.clone())
                    .child(
                        div()
                            .relative()
                            .h(px(320.0))
                            .child(
                                div()
                                    .id("wizard-template-scroll")
                                    .size_full()
                                    .overflow_y_scroll()
                                    .track_scroll(&wizard.scroll_handle)
                                    .flex()
                                    .flex_col()
                                    .gap(px(14.0))
                                    .pr(px(6.0))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.fg_muted)
                                                    .child(tr!(
                                                        cx,
                                                        "providers_page.wizard_native_group"
                                                    )),
                                            )
                                            .child(native_grid),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.fg_muted)
                                                    .child(tr!(
                                                        cx,
                                                        "providers_page.wizard_acp_group"
                                                    )),
                                            )
                                            .child(acp_grid),
                                    ),
                            )
                            .child(Scrollbar::vertical(wizard.scroll_handle.clone())),
                    );

                let entity_close = cx.entity().clone();

                ModalDialog::new("add-provider-wizard-step1")
                    .width(px(640.0))
                    .priority(PROVIDERS_SUBMODAL_PRIORITY)
                    .title(tr!(cx, "providers_page.wizard_title"))
                    .subtitle(tr!(cx, "providers_page.wizard_step1_subtitle"))
                    .body(body)
                    .footer(
                        Button::new("wizard-cancel-btn", tr!(cx, "common.cancel"))
                            .size(UiSize::Md)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.submodal = None;

                                cx.notify();
                            })),
                    )
                    .on_close(move |_window, cx| {
                        entity_close.update(cx, |this, cx| {
                            this.submodal = None;

                            cx.notify();
                        });
                    })
                    .into_any_element()
            }
            WizardStep::Configure => {
                let template = wizard.template;

                let shows_dir = matches!(
                    template,
                    Some(WizardTemplate::Native(
                        ProviderKind::Claude | ProviderKind::Codex | ProviderKind::Dsh
                    ))
                );

                let dir_label = match template {
                    Some(WizardTemplate::Native(ProviderKind::Claude)) => {
                        tr!(cx, "providers_page.config_dir_claude")
                    }
                    Some(WizardTemplate::Native(ProviderKind::Codex)) => {
                        tr!(cx, "providers_page.config_dir_codex")
                    }
                    _ => tr!(cx, "providers_page.config_dir_dsh"),
                };

                let mut fields = div()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .w_full()
                    .child(labeled_field(
                        tr!(cx, "providers_page.display_name"),
                        wizard.name_input.clone(),
                        theme,
                    ))
                    .child(labeled_field(
                        if matches!(template, Some(WizardTemplate::Acp(_))) {
                            tr!(cx, "providers_page.command_label")
                        } else {
                            tr!(cx, "providers_page.binary_path")
                        },
                        wizard.binary_input.clone(),
                        theme,
                    ));

                if shows_dir {
                    let dir_input = wizard.dir_input.clone();
                    let prompt_label = dir_label.clone();

                    fields = fields.child(labeled_field(
                        dir_label,
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .w_full()
                            .child(div().flex_1().min_w_0().child(wizard.dir_input.clone()))
                            .child(
                                Button::new("wizard-browse-dir", tr!(cx, "common.browse"))
                                    .size(UiSize::Sm)
                                    .secondary()
                                    .icon(IconName::FolderOpen)
                                    .on_click(cx.listener(move |this, _event, window, cx| {
                                        this.browse_directory_for_input(
                                            dir_input.clone(),
                                            prompt_label.clone(),
                                            false,
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                        theme,
                    ));
                }

                let (wizard_endpoint_label, wizard_key_label) = template
                    .map(|tpl| wizard_template_api_field_labels(tpl, cx))
                    .unwrap_or_else(|| {
                        (
                            tr!(cx, "providers_page.custom_api_endpoint"),
                            tr!(cx, "providers_page.custom_api_key"),
                        )
                    });

                fields = fields
                    .child(labeled_field(
                        wizard_endpoint_label,
                        wizard.api_endpoint_input.clone(),
                        theme,
                    ))
                    .child(labeled_field(
                        wizard_key_label,
                        wizard.api_key_input.clone(),
                        theme,
                    ));

                fields = fields.child(labeled_field(
                    if matches!(template, Some(WizardTemplate::Acp(_))) {
                        tr!(cx, "providers_page.acp_args")
                    } else {
                        tr!(cx, "providers_page.extra_args")
                    },
                    wizard.args_input.clone(),
                    theme,
                ));

                if let Some(verify_snap) = &wizard.verify_result {
                    fields = fields.child(render_verify_banner(verify_snap, cx));
                }

                let can_create = !wizard.name_input.read(cx).text().trim().is_empty();
                let entity_close = cx.entity().clone();

                ModalDialog::new("add-provider-wizard-step2")
                    .width(px(560.0))
                    .priority(PROVIDERS_SUBMODAL_PRIORITY)
                    .title(tr!(cx, "providers_page.wizard_title"))
                    .body(fields)
                    .footer(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .w_full()
                            .child(
                                Button::new("wizard-back-btn", tr!(cx, "common.back"))
                                    .size(UiSize::Md)
                                    .ghost()
                                    .icon(IconName::ArrowLeft)
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        if let Some(ProvidersSubmodal::AddProvider(wiz)) =
                                            &mut this.submodal
                                        {
                                            wiz.step = WizardStep::ChooseTemplate;

                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        Button::new(
                                            "wizard-verify-btn",
                                            if wizard.verifying {
                                                tr!(cx, "providers_page.verifying")
                                            } else {
                                                tr!(cx, "providers_page.verify")
                                            },
                                        )
                                        .size(UiSize::Md)
                                        .secondary()
                                        .icon(IconName::Play)
                                        .disabled(wizard.verifying)
                                        .on_click(
                                            cx.listener(|this, _event, _window, cx| {
                                                this.verify_wizard_draft(cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new("wizard-create-btn", tr!(cx, "common.create"))
                                            .size(UiSize::Md)
                                            .primary()
                                            .disabled(!can_create)
                                            .on_click(cx.listener(|this, _event, _window, cx| {
                                                this.submit_wizard(cx);
                                            })),
                                    ),
                            ),
                    )
                    .on_close(move |_window, cx| {
                        entity_close.update(cx, |this, cx| {
                            this.submodal = None;

                            cx.notify();
                        });
                    })
                    .into_any_element()
            }
        }
    }

    fn render_model_edit_modal(&self, dialog: &ModelEditDialog, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let is_editing = dialog.editing_slug.is_some();
        let slug_valid = !dialog.slug_input.read(cx).text().trim().is_empty();

        let custom_levels_valid = dialog.thought_mode != ModelThoughtPolicyMode::Custom
            || !dialog.custom_levels.is_empty();

        let can_save = slug_valid && custom_levels_valid;
        let entity_close = cx.entity().clone();

        let title = if is_editing {
            tr!(cx, "providers_page.edit_model_title")
        } else {
            tr!(cx, "providers_page.add_custom_model")
        };

        let policy_control = SegmentedControl::new(
            "edit-model-thought-policy",
            vec![
                SegmentOption::text(tr!(cx, "providers_page.thought_policy_inherit")),
                SegmentOption::text(tr!(cx, "providers_page.thought_policy_custom")),
                SegmentOption::text(tr!(cx, "providers_page.thought_policy_disabled")),
            ],
            dialog.thought_mode.index(),
        )
        .on_select(cx.listener(|this, &idx: &usize, _window, cx| {
            if let Some(ProvidersSubmodal::EditModel(dialog)) = &mut this.submodal {
                let next_mode = ModelThoughtPolicyMode::from_index(idx);

                if dialog.thought_mode != next_mode {
                    dialog.thought_mode = next_mode;
                    dialog.default_level_select_open = false;
                    dialog.custom_add_error = None;

                    if next_mode == ModelThoughtPolicyMode::Custom
                        && dialog.custom_levels.is_empty()
                        && !dialog.discovered_efforts.is_empty()
                    {
                        dialog.custom_levels = dialog.discovered_efforts.clone();
                    }

                    cx.notify();
                }
            }
        }));

        let mut thought_section = div().flex().flex_col().gap(px(8.0)).w_full().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "providers_page.model_thought_levels_label")),
                )
                .child(policy_control),
        );

        match dialog.thought_mode {
            ModelThoughtPolicyMode::Inherit => {
                if dialog.discovered_efforts.is_empty() {
                    thought_section = thought_section.child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_canvas)
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "providers_page.thought_inherit_empty")),
                    );
                } else {
                    let mut chips = div().flex().flex_wrap().gap(px(6.0)).w_full();

                    for level in &dialog.discovered_efforts {
                        chips = chips.child(
                            div()
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(theme.border_subtle)
                                .bg(theme.bg_control)
                                .text_size(px(11.5))
                                .text_color(theme.fg_secondary)
                                .child(level.display_label()),
                        );
                    }

                    thought_section = thought_section.child(chips);
                }
            }
            ModelThoughtPolicyMode::Disabled => {
                thought_section = thought_section.child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_canvas)
                        .text_size(px(11.5))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "providers_page.thought_disabled_hint")),
                );
            }
            ModelThoughtPolicyMode::Custom => {
                let mut quick_row = div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .w_full();

                let mut std_chips = div().flex().flex_wrap().gap(px(5.0)).flex_1();

                for std_level in STANDARD_THOUGHT_LEVELS {
                    let active = dialog
                        .custom_levels
                        .iter()
                        .any(|item| item.value.eq_ignore_ascii_case(std_level.value));

                    let val_str = std_level.value.to_string();

                    std_chips = std_chips.child(
                        div()
                            .id(SharedString::from(format!(
                                "std-effort-{}",
                                std_level.value
                            )))
                            .cursor_pointer()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(if active {
                                theme.accent
                            } else {
                                theme.border_subtle
                            })
                            .bg(if active {
                                theme.accent_soft
                            } else {
                                theme.bg_control
                            })
                            .text_size(px(11.5))
                            .font_weight(if active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if active {
                                theme.accent
                            } else {
                                theme.fg_secondary
                            })
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                    &mut this.submodal
                                {
                                    if let Some(pos) = dialog
                                        .custom_levels
                                        .iter()
                                        .position(|item| item.value.eq_ignore_ascii_case(&val_str))
                                    {
                                        let removed = dialog.custom_levels.remove(pos);

                                        if dialog
                                            .default_level
                                            .as_deref()
                                            .is_some_and(|def| def == removed.value)
                                        {
                                            dialog.default_level = None;
                                        }
                                    } else {
                                        dialog.custom_levels.push(ThoughtLevelOption {
                                            value: val_str.clone(),
                                            label: None,
                                            description: None,
                                        });
                                    }

                                    dialog.custom_add_error = None;

                                    cx.notify();
                                }
                            }))
                            .child(std_level.label),
                    );
                }

                quick_row = quick_row.child(std_chips);

                if !dialog.discovered_efforts.is_empty() {
                    quick_row = quick_row.child(
                        Button::new(
                            "edit-model-fill-discovered",
                            tr!(cx, "providers_page.thought_fill_discovered"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                    &mut this.submodal
                                {
                                    dialog.custom_levels = dialog.discovered_efforts.clone();
                                    dialog.custom_add_error = None;

                                    cx.notify();
                                }
                            },
                        )),
                    );
                }

                let can_add_custom = !dialog.custom_value_input.read(cx).text().trim().is_empty();

                let add_row = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(dialog.custom_value_input.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(dialog.custom_label_input.clone()),
                    )
                    .child(
                        Button::new(
                            "edit-model-add-custom-effort",
                            tr!(cx, "providers_page.thought_custom_add"),
                        )
                        .size(UiSize::Sm)
                        .secondary()
                        .icon(IconName::Plus)
                        .disabled(!can_add_custom)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.add_model_edit_custom_level(cx);
                            },
                        )),
                    );

                thought_section = thought_section.child(quick_row).child(add_row);

                if let Some(error_msg) = &dialog.custom_add_error {
                    thought_section = thought_section.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.danger)
                            .child(error_msg.clone()),
                    );
                }

                if dialog.custom_levels.is_empty() {
                    thought_section = thought_section.child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_canvas)
                            .text_size(px(11.5))
                            .text_color(theme.danger)
                            .child(tr!(cx, "providers_page.thought_custom_empty")),
                    );
                } else {
                    let total = dialog.custom_levels.len();

                    let mut list = div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_canvas)
                        .overflow_hidden();

                    for (idx, level) in dialog.custom_levels.iter().enumerate() {
                        let mut row = div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .px(px(10.0))
                            .py(px(6.0))
                            .w_full();

                        if idx > 0 {
                            row = row.border_t_1().border_color(theme.border_subtle);
                        }

                        row = row
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(8.0))
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.fg_primary)
                                            .child(level.display_label()),
                                    )
                                    .child(
                                        div()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(px(4.0))
                                            .bg(theme.bg_control)
                                            .font_family(theme.mono_font_family.clone())
                                            .text_size(px(10.5))
                                            .text_color(theme.fg_muted)
                                            .child(level.value.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .flex_shrink_0()
                                    .child(
                                        IconButton::new(
                                            SharedString::from(format!("effort-up-{idx}")),
                                            IconName::ChevronUp,
                                        )
                                        .size(UiSize::Xs)
                                        .disabled(idx == 0)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                                    &mut this.submodal
                                                    && idx > 0
                                                    && idx < dialog.custom_levels.len()
                                                {
                                                    dialog.custom_levels.swap(idx, idx - 1);

                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    )
                                    .child(
                                        IconButton::new(
                                            SharedString::from(format!("effort-down-{idx}")),
                                            IconName::ChevronDown,
                                        )
                                        .size(UiSize::Xs)
                                        .disabled(idx + 1 >= total)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                                    &mut this.submodal
                                                    && idx + 1 < dialog.custom_levels.len()
                                                {
                                                    dialog.custom_levels.swap(idx, idx + 1);

                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    )
                                    .child(
                                        IconButton::new(
                                            SharedString::from(format!("effort-rm-{idx}")),
                                            IconName::Trash,
                                        )
                                        .size(UiSize::Xs)
                                        .on_click(
                                            cx.listener(move |this, _event, _window, cx| {
                                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                                    &mut this.submodal
                                                    && idx < dialog.custom_levels.len()
                                                {
                                                    let removed = dialog.custom_levels.remove(idx);

                                                    if dialog
                                                        .default_level
                                                        .as_deref()
                                                        .is_some_and(|def| def == removed.value)
                                                    {
                                                        dialog.default_level = None;
                                                    }

                                                    cx.notify();
                                                }
                                            }),
                                        ),
                                    ),
                            );

                        list = list.child(row);
                    }

                    thought_section = thought_section.child(list);
                }
            }
        }

        let mut body = div()
            .id("edit-model-modal-body")
            .flex()
            .flex_col()
            .gap(px(12.0))
            .w_full()
            .max_h(px(480.0))
            .overflow_y_scroll()
            .track_scroll(&dialog.scroll_handle)
            .child(labeled_field(
                tr!(cx, "providers_page.model_name_label"),
                dialog.name_input.clone(),
                theme,
            ))
            .child(labeled_field(
                tr!(cx, "providers_page.model_id_label"),
                dialog.slug_input.clone(),
                theme,
            ))
            .child(Divider::horizontal())
            .child(thought_section);

        if dialog.thought_mode != ModelThoughtPolicyMode::Disabled {
            let mut default_values: Vec<Option<String>> = vec![None];

            let mut default_options: Vec<SelectOption> = vec![SelectOption::new(tr!(
                cx,
                "providers_page.model_default_effort_inherit"
            ))];

            let candidate_levels: Vec<ThoughtLevelOption> = match dialog.thought_mode {
                ModelThoughtPolicyMode::Custom => dialog.custom_levels.clone(),
                ModelThoughtPolicyMode::Inherit => {
                    if !dialog.discovered_efforts.is_empty() {
                        dialog.discovered_efforts.clone()
                    } else {
                        STANDARD_THOUGHT_LEVELS
                            .iter()
                            .map(|item| ThoughtLevelOption {
                                value: item.value.to_string(),
                                label: Some(item.label.to_string()),
                                description: None,
                            })
                            .collect()
                    }
                }
                ModelThoughtPolicyMode::Disabled => Vec::new(),
            };

            for level in candidate_levels {
                default_values.push(Some(level.value.clone()));
                default_options.push(SelectOption::new(level.display_label()));
            }

            if let Some(saved_default) = dialog.default_level.as_deref()
                && !saved_default.trim().is_empty()
                && !default_values
                    .iter()
                    .any(|val| val.as_deref() == Some(saved_default))
            {
                default_values.push(Some(saved_default.to_string()));
                default_options.push(SelectOption::new(format_thought_level_label(saved_default)));
            }

            let selected_default_idx = dialog
                .default_level
                .as_deref()
                .and_then(|target| {
                    default_values
                        .iter()
                        .position(|val| val.as_deref() == Some(target))
                })
                .unwrap_or(0);

            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .w_full()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "providers_page.model_default_effort_label")),
                    )
                    .child(
                        Select::new(
                            "edit-model-default-effort",
                            default_options,
                            selected_default_idx,
                            dialog.default_level_select_open,
                        )
                        .align(SelectAlign::Left)
                        .min_width(px(220.0))
                        .priority(PROVIDERS_SUBMODAL_PRIORITY + 5)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            if let Some(ProvidersSubmodal::EditModel(dialog)) = &mut this.submodal {
                                dialog.default_level_select_open = open;

                                cx.notify();
                            }
                        }))
                        .on_select(cx.listener(
                            move |this, &idx: &usize, _window, cx| {
                                if let Some(ProvidersSubmodal::EditModel(dialog)) =
                                    &mut this.submodal
                                {
                                    dialog.default_level_select_open = false;

                                    dialog.default_level =
                                        default_values.get(idx).cloned().flatten();

                                    cx.notify();
                                }
                            },
                        )),
                    ),
            );
        }

        ModalDialog::new("edit-model-modal")
            .width(px(540.0))
            .priority(PROVIDERS_SUBMODAL_PRIORITY)
            .title(title)
            .body(body)
            .footer(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("edit-model-cancel", tr!(cx, "common.cancel"))
                            .size(UiSize::Md)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.submodal = None;

                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("edit-model-save", tr!(cx, "common.save"))
                            .size(UiSize::Md)
                            .primary()
                            .disabled(!can_save)
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.save_model_edit_modal(cx);
                            })),
                    ),
            )
            .on_close(move |_window, cx| {
                entity_close.update(cx, |this, cx| {
                    this.submodal = None;

                    cx.notify();
                });
            })
            .into_any_element()
    }

    fn render_paste_env_modal(&self, dialog: &PasteEnvDialog, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let parsed = parse_dotenv(dialog.textarea.read(cx).text());
        let total = parsed.len();

        let secrets = parsed
            .iter()
            .filter(|(name, _)| is_sensitive_env_name(name))
            .count();

        let entity_close = cx.entity().clone();

        let body = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .w_full()
            .child(dialog.textarea.clone())
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(
                        cx,
                        "providers_page.paste_env_detected",
                        count = total,
                        secrets = secrets
                    )),
            );

        ModalDialog::new("paste-dotenv-modal")
            .width(px(520.0))
            .priority(PROVIDERS_SUBMODAL_PRIORITY)
            .title(tr!(cx, "providers_page.paste_env_title"))
            .subtitle(tr!(cx, "providers_page.paste_env_subtitle"))
            .body(body)
            .footer(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("paste-env-cancel", tr!(cx, "common.cancel"))
                            .size(UiSize::Md)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.submodal = None;

                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(
                            "paste-env-import",
                            tr!(cx, "providers_page.paste_env_import"),
                        )
                        .size(UiSize::Md)
                        .primary()
                        .disabled(total == 0)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.import_pasted_env(cx);
                            },
                        )),
                    ),
            )
            .on_close(move |_window, cx| {
                entity_close.update(cx, |this, cx| {
                    this.submodal = None;

                    cx.notify();
                });
            })
            .into_any_element()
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
            .map(|draft| draft.env_rows.iter().map(|row| row.id.clone()).collect())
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
    pub(crate) fn set_api_endpoint_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = &self.provider_draft {
            let input = draft.api_endpoint_input.clone();

            input.update(cx, |view, cx| {
                view.clear(window, cx);

                EntityInputHandler::replace_text_in_range(view, None, value, window, cx);
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn set_api_key_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = &self.provider_draft {
            let input = draft.api_key_input.clone();

            input.update(cx, |view, cx| {
                view.clear(window, cx);

                EntityInputHandler::replace_text_in_range(view, None, value, window, cx);
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn set_binary_path_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = &self.provider_draft {
            let input = draft.binary_input.clone();

            input.update(cx, |view, cx| {
                view.clear(window, cx);

                EntityInputHandler::replace_text_in_range(view, None, value, window, cx);
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn set_display_name_input_for_test(
        &mut self,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = &self.provider_draft {
            let input = draft.name_input.clone();

            input.update(cx, |view, cx| {
                view.clear(window, cx);

                EntityInputHandler::replace_text_in_range(view, None, value, window, cx);
            });
        }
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
            .rows
            .iter()
            .find(|row| row.name_input.read(cx).text().trim() == var_name)
            .map(|row| row.value_input.clone());

        if let Some(input) = target {
            input.update(cx, |view, cx| {
                view.clear(window, cx);

                EntityInputHandler::replace_text_in_range(view, None, value, window, cx);
            });
        }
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
        let detail_body = match self.selection {
            RailSelection::Provider(_) => self.render_provider_detail(cx),
            RailSelection::GlobalEnv => self.render_global_env_detail(cx),
        };

        let detail_pane = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _event, _window, cx| {
                    if this.active_select.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .id("providers-detail-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.detail_scroll)
                    .px(px(20.0))
                    .py(px(18.0))
                    .child(detail_body),
            )
            .child(Scrollbar::vertical(self.detail_scroll.clone()));

        let mut root = div()
            .id("settings-providers-panel")
            .debug_selector(|| "settings-providers-panel".to_string())
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(self.render_master_rail(cx))
                    .child(detail_pane),
            );

        if let Some(submodal) = self.render_submodal(cx) {
            root = root.child(submodal);
        }

        root
    }
}

fn section_block(title: SharedString, body: impl IntoElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(title),
        )
        .child(body)
        .into_any_element()
}

fn labeled_field(label: SharedString, control: impl IntoElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .w_full()
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(label),
        )
        .child(control)
        .into_any_element()
}

fn render_verify_banner(snapshot: &ProviderStatusSnapshot, cx: &App) -> AnyElement {
    let (tone, title, message) = match snapshot.status {
        ProviderStatusState::Ready => {
            let mut parts = Vec::new();

            if let Some(ver) = &snapshot.version {
                parts.push(format!("v{ver}"));
            }

            if let Some(path) = &snapshot.resolved_path {
                parts.push(path.clone());
            }

            let detail = if parts.is_empty() {
                tr!(cx, "providers_page.status_ready").to_string()
            } else {
                parts.join(" · ")
            };

            (
                UiTone::Ok,
                tr!(cx, "providers_page.verify_ok_title"),
                SharedString::from(detail),
            )
        }
        ProviderStatusState::NotFound | ProviderStatusState::Error => {
            let detail = snapshot
                .error
                .clone()
                .unwrap_or_else(|| tr!(cx, "providers_page.status_not_found").to_string());

            (
                UiTone::Danger,
                tr!(cx, "providers_page.verify_fail_title"),
                SharedString::from(detail),
            )
        }
        ProviderStatusState::Disabled => (
            UiTone::Neutral,
            tr!(cx, "providers_page.status_disabled"),
            tr!(cx, "providers_page.status_disabled"),
        ),
    };

    Banner::new(tone, message).title(title).into_any_element()
}

fn default_command_hint(options: &ProviderOptions) -> &'static str {
    match options {
        ProviderOptions::Antigravity(_) => "agy",
        ProviderOptions::Claude(_) => "claude",
        ProviderOptions::Codex(_) => "codex",
        ProviderOptions::Dsh(_) => DSH_DEFAULT_COMMAND,
        ProviderOptions::Acp(opts) => opts
            .preset
            .as_deref()
            .and_then(|id| ACP_PRESETS.iter().find(|entry| entry.id == id))
            .map(|entry| entry.default_command)
            .filter(|cmd| !cmd.is_empty())
            .unwrap_or("command"),
    }
}

fn driver_display_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Antigravity => "Antigravity",
        ProviderKind::Claude => "Claude Code",
        ProviderKind::Codex => "Codex",
        ProviderKind::Dsh => "DeepSeek",
        ProviderKind::Acp => "ACP",
    }
}

fn set_option_directory(options: &mut ProviderOptions, dir: String) {
    match options {
        ProviderOptions::Claude(opts) => opts.config_dir = dir,
        ProviderOptions::Codex(opts) => opts.home_path = dir,
        ProviderOptions::Dsh(opts) => opts.home_path = dir,
        ProviderOptions::Antigravity(_) | ProviderOptions::Acp(_) => {}
    }
}

fn option_debug_log(options: &ProviderOptions) -> bool {
    match options {
        ProviderOptions::Antigravity(opts) => opts.debug_log,
        ProviderOptions::Claude(opts) => opts.debug_log,
        ProviderOptions::Codex(opts) => opts.debug_log,
        ProviderOptions::Dsh(opts) => opts.debug_log,
        ProviderOptions::Acp(opts) => opts.debug_log,
    }
}

fn set_option_debug_log(options: &mut ProviderOptions, debug_log: bool) {
    match options {
        ProviderOptions::Antigravity(opts) => opts.debug_log = debug_log,
        ProviderOptions::Claude(opts) => opts.debug_log = debug_log,
        ProviderOptions::Codex(opts) => opts.debug_log = debug_log,
        ProviderOptions::Dsh(opts) => opts.debug_log = debug_log,
        ProviderOptions::Acp(opts) => opts.debug_log = debug_log,
    }
}

fn custom_api_endpoint_target_hint(options: &ProviderOptions) -> Option<&'static str> {
    if matches!(options, ProviderOptions::Antigravity(_)) {
        Some("--cloud_code_endpoint")
    } else {
        provider_custom_api_env_names(options).0
    }
}

fn custom_api_field_labels(options: &ProviderOptions, cx: &App) -> (SharedString, SharedString) {
    let endpoint_label = match custom_api_endpoint_target_hint(options) {
        Some(target) => tr!(
            cx,
            "providers_page.custom_api_endpoint_with_target",
            target = target
        ),
        None => tr!(cx, "providers_page.custom_api_endpoint"),
    };

    let key_label = match provider_custom_api_env_names(options).1 {
        Some(target) => tr!(
            cx,
            "providers_page.custom_api_key_with_target",
            target = target
        ),
        None => tr!(cx, "providers_page.custom_api_key"),
    };

    (endpoint_label, key_label)
}

fn custom_api_endpoint_placeholder(options: &ProviderOptions) -> &'static str {
    match options {
        ProviderOptions::Codex(_) => "https://api.openai.com/v1",
        ProviderOptions::Claude(_) => "https://api.anthropic.com",
        ProviderOptions::Dsh(_) => "https://api.deepseek.com",
        ProviderOptions::Antigravity(_) => "https://daily-cloudcode-pa.googleapis.com",
        ProviderOptions::Acp(opts) if opts.preset.as_deref() == Some("gemini-cli") => {
            "https://generativelanguage.googleapis.com"
        }
        ProviderOptions::Acp(_) => "https://api.openai.com/v1",
    }
}

fn wizard_template_api_endpoint_placeholder(template: WizardTemplate) -> &'static str {
    match template {
        WizardTemplate::Native(ProviderKind::Codex) => "https://api.openai.com/v1",
        WizardTemplate::Native(ProviderKind::Claude) => "https://api.anthropic.com",
        WizardTemplate::Native(ProviderKind::Dsh) => "https://api.deepseek.com",
        WizardTemplate::Native(ProviderKind::Antigravity) => {
            "https://daily-cloudcode-pa.googleapis.com"
        }
        WizardTemplate::Acp(preset) if preset.id == "gemini-cli" => {
            "https://generativelanguage.googleapis.com"
        }
        WizardTemplate::Native(ProviderKind::Acp) | WizardTemplate::Acp(_) => {
            "https://api.openai.com/v1"
        }
    }
}

fn wizard_template_api_field_labels(
    template: WizardTemplate,
    cx: &App,
) -> (SharedString, SharedString) {
    let (ep_target, key_target) = match template {
        WizardTemplate::Native(ProviderKind::Codex) => {
            (Some("OPENAI_BASE_URL"), Some("OPENAI_API_KEY"))
        }
        WizardTemplate::Native(ProviderKind::Claude) => {
            (Some("ANTHROPIC_BASE_URL"), Some("ANTHROPIC_API_KEY"))
        }
        WizardTemplate::Native(ProviderKind::Dsh) => {
            (Some("DSH_BASE_URL"), Some("DEEPSEEK_API_KEY"))
        }
        WizardTemplate::Native(ProviderKind::Antigravity) => {
            (Some("--cloud_code_endpoint"), Some("GEMINI_API_KEY"))
        }
        WizardTemplate::Acp(preset) if preset.id == "gemini-cli" => {
            (Some("GOOGLE_GEMINI_BASE_URL"), Some("GEMINI_API_KEY"))
        }
        WizardTemplate::Native(ProviderKind::Acp) | WizardTemplate::Acp(_) => {
            (Some("OPENAI_BASE_URL"), Some("OPENAI_API_KEY"))
        }
    };

    let endpoint_label = match ep_target {
        Some(target) => tr!(
            cx,
            "providers_page.custom_api_endpoint_with_target",
            target = target
        ),
        None => tr!(cx, "providers_page.custom_api_endpoint"),
    };

    let key_label = match key_target {
        Some(target) => tr!(
            cx,
            "providers_page.custom_api_key_with_target",
            target = target
        ),
        None => tr!(cx, "providers_page.custom_api_key"),
    };

    (endpoint_label, key_label)
}

fn quick_add_env_presets(kind: Option<ProviderKind>) -> &'static [&'static str] {
    match kind {
        None => &[
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "NO_PROXY",
            "NODE_TLS_REJECT_UNAUTHORIZED",
        ],
        Some(ProviderKind::Claude) => &[
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ],
        Some(ProviderKind::Codex) => &[
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "HTTP_PROXY",
            "HTTPS_PROXY",
        ],
        Some(ProviderKind::Dsh) => &[
            "DEEPSEEK_API_KEY",
            "DSH_BASE_URL",
            "HTTP_PROXY",
            "HTTPS_PROXY",
        ],
        Some(ProviderKind::Antigravity | ProviderKind::Acp) => {
            &["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"]
        }
    }
}

fn compact_row_icon_button(
    id: SharedString,
    icon: IconName,
    active: bool,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;

    let fg = if active { theme.accent } else { theme.fg_muted };

    let dbg_id = id.clone();

    div()
        .id(id)
        .debug_selector(move || dbg_id.to_string())
        .flex()
        .items_center()
        .justify_center()
        .size(px(20.0))
        .rounded(px(5.0))
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .on_click(on_click)
        .child(Icon::new(icon).size(px(12.0)).color(fg))
        .into_any_element()
}

fn replace_slug_in_vec(list: &mut Vec<String>, old_slug: &str, new_slug: &str) {
    let mut replaced = false;

    for item in list.iter_mut() {
        if item == old_slug {
            *item = new_slug.to_string();
            replaced = true;
        }
    }

    if replaced {
        let mut seen = HashSet::new();

        list.retain(|item| seen.insert(item.clone()));
    }
}

fn extract_discovered_thought_levels(
    options: Option<&[ModelOptionDescriptor]>,
) -> Vec<ThoughtLevelOption> {
    let Some(options) = options else {
        return Vec::new();
    };

    let Some(choices) = options.iter().find_map(|desc| match desc {
        ModelOptionDescriptor::Select { id, choices, .. }
            if is_thought_level_option_id(id) && !choices.is_empty() =>
        {
            Some(choices)
        }
        _ => None,
    }) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut levels = Vec::new();

    for choice in choices {
        let trimmed = choice.value.trim();

        if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
            continue;
        }

        let label = choice.label.trim();

        levels.push(ThoughtLevelOption {
            value: trimmed.to_string(),
            label: (!label.is_empty() && label != format_thought_level_label(trimmed))
                .then(|| label.to_string()),
            description: choice.description.clone(),
        });
    }

    levels
}

fn collect_provider_effort_choices(
    all_models: &[ResolvedModelRow],
    settings: Option<&ProviderModelSettings>,
    auto_label: SharedString,
) -> (Vec<Option<String>>, Vec<SelectOption>) {
    let mut by_value: HashMap<String, String> = HashMap::new();

    for standard in STANDARD_THOUGHT_LEVELS {
        by_value.insert(standard.value.to_string(), standard.label.to_string());
    }

    for row in all_models {
        for level in extract_discovered_thought_levels(row.options.as_deref()) {
            by_value
                .entry(level.value.clone())
                .or_insert_with(|| level.display_label());
        }
    }

    if let Some(settings) = settings {
        for spec in settings.model_thought_specs.values() {
            if let ModelThoughtLevelsPolicy::Custom { levels } = &spec.supported {
                for level in levels {
                    let trimmed = level.value.trim();

                    if !trimmed.is_empty() {
                        by_value
                            .entry(trimmed.to_string())
                            .or_insert_with(|| level.display_label());
                    }
                }
            }

            if let Some(default_lvl) = spec
                .default_level
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                by_value
                    .entry(default_lvl.to_string())
                    .or_insert_with(|| format_thought_level_label(default_lvl));
            }
        }

        if let Some(saved_default) = settings
            .default_thought_level
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            by_value
                .entry(saved_default.to_string())
                .or_insert_with(|| format_thought_level_label(saved_default));
        }
    }

    let mut sorted: Vec<(String, String)> = by_value.into_iter().collect();

    sorted.sort_by(|(a, _), (b, _)| {
        thought_level_sort_rank(a)
            .cmp(&thought_level_sort_rank(b))
            .then_with(|| a.cmp(b))
    });

    let mut values: Vec<Option<String>> = Vec::with_capacity(sorted.len() + 1);
    let mut options: Vec<SelectOption> = Vec::with_capacity(sorted.len() + 1);

    values.push(None);
    options.push(SelectOption::new(auto_label));

    for (val, label) in sorted {
        values.push(Some(val));
        options.push(SelectOption::new(label));
    }

    (values, options)
}
