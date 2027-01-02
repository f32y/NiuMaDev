//! Shared Provider -> Model & Reasoning Effort dropdown helpers for Bot configuration dialogs.
//!
//! Reuses `build_effective_composer_config_options` and `refresh_provider_models_silently` so
//! Bot dialogs exhibit the exact same model curation, favorite ordering, loading states, and
//! per-model reasoning-effort visibility/options as the chat composer's bottom selectors.

use std::rc::Rc;

use gpui::{
    AnyElement, App, CursorStyle, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Pixels, SharedString, StatefulInteractiveElement, Styled, Window, px,
};
use nmd_base::id::{DeviceId, ProviderId};
use nmd_chat::provider_ops::build_prestart_config_options_with_ops;
use nmd_i18n::tr;
use nmd_protocol::chat::ChatConfigOption;
use nmd_storage::provider::{HarnessOptions, ProviderConfig};
use nmd_ui::{
    ActiveTheme, Icon, IconName, OVERLAY_PRIORITY_DIALOG_SELECT, Select, SelectAlign, SelectOption,
    Spinner, StyledExt, h_between_gap, h_stack, tooltip_text,
};

use crate::app_state::AppState;
use crate::views::view_helpers::refresh_provider_models_silently;
use crate::views::workspace_view::chat_session_host::build_effective_composer_config_options;

/// Resolved composer-aligned model & thought-level options for a given Provider and override pair.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedBotModelOptions {
    pub model_option: Option<ChatConfigOption>,
    pub default_model_label: Option<String>,
    pub thought_option: Option<ChatConfigOption>,
    pub default_thought_label: Option<String>,
    pub models_refreshing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelOptionsCacheKey {
    host_id: Option<DeviceId>,
    providers_revision: u64,
    refreshing: bool,
    provider_id: Option<ProviderId>,
    selected_model: Option<String>,
    selected_thought: Option<String>,
}

/// Revision-keyed cache avoiding redundant `build_effective_composer_config_options` recomputation
/// during unrelated local UI redraws (e.g. toggling switches or typing in other dialog fields).
#[derive(Clone, Debug, Default)]
pub(crate) struct BotModelOptionsCache {
    key: Option<ModelOptionsCacheKey>,
    value: Option<ResolvedBotModelOptions>,
}

impl BotModelOptionsCache {
    pub(crate) fn get_or_resolve_for_target(
        &mut self,
        store: &AppState,
        host_id: Option<&DeviceId>,
        provider_id: Option<&ProviderId>,
        selected_model: Option<&str>,
        selected_thought: Option<&str>,
        cx: &App,
    ) -> &ResolvedBotModelOptions {
        let (providers_revision, refreshing) = if host_id.is_some() {
            (store.remote_peers_store().read(cx).revision(), false)
        } else {
            (
                store.providers_revision(),
                provider_id.is_some_and(|id| store.is_provider_models_refreshing(id, cx)),
            )
        };

        let hit = self.key.as_ref().is_some_and(|k| {
            k.host_id.as_ref() == host_id
                && k.providers_revision == providers_revision
                && k.refreshing == refreshing
                && k.provider_id.as_ref() == provider_id
                && k.selected_model.as_deref() == selected_model
                && k.selected_thought.as_deref() == selected_thought
        });

        if !hit {
            self.key = Some(ModelOptionsCacheKey {
                host_id: host_id.cloned(),
                providers_revision,
                refreshing,
                provider_id: provider_id.cloned(),
                selected_model: selected_model.map(str::to_string),
                selected_thought: selected_thought.map(str::to_string),
            });

            self.value = Some(resolve_bot_model_options_for_target(
                store,
                host_id,
                provider_id,
                selected_model,
                selected_thought,
                cx,
            ));
        }

        self.value.as_ref().expect("populated above")
    }
}

fn selected_choice_label(option: &ChatConfigOption) -> Option<String> {
    let current = option.current_value.trim();

    if current.is_empty() {
        return None;
    }

    option
        .options
        .iter()
        .find(|choice| choice.value == current)
        .map(|choice| choice.name.clone())
        .or_else(|| Some(current.to_string()))
}

pub(crate) fn resolve_bot_model_options_for_target(
    store: &AppState,
    host_id: Option<&DeviceId>,
    provider_id: Option<&ProviderId>,
    selected_model: Option<&str>,
    selected_thought: Option<&str>,
    cx: &App,
) -> ResolvedBotModelOptions {
    let Some(host_id) = host_id else {
        return resolve_bot_model_options(store, provider_id, selected_model, selected_thought, cx);
    };

    let empty = ResolvedBotModelOptions {
        model_option: None,
        default_model_label: None,
        thought_option: None,
        default_thought_label: None,
        models_refreshing: false,
    };

    let Some(pid) = provider_id else {
        return empty;
    };

    let remote_provider = store
        .remote_peers_store()
        .read(cx)
        .peer(host_id)
        .and_then(|peer| peer.providers.iter().find(|p| &p.id == pid))
        .cloned();

    let Some(remote_provider) = remote_provider else {
        return empty;
    };

    let Some(harness) = store
        .runtime()
        .harnesses()
        .get(remote_provider.provider_type)
    else {
        return empty;
    };

    let synthetic = ProviderConfig {
        id: remote_provider.id.clone(),
        name: remote_provider.name.clone(),
        icon: remote_provider.icon.clone().unwrap_or_default(),
        accent_color: remote_provider.accent_color.clone(),
        enabled: remote_provider.enabled,
        is_builtin: false,
        options: HarnessOptions::default_for(remote_provider.provider_type),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    };

    let config_ops = harness.config_ops();

    let default_options = build_prestart_config_options_with_ops(
        &synthetic,
        &remote_provider.models,
        None,
        None,
        None,
        None,
        config_ops,
    );

    let default_model_label = default_options
        .iter()
        .find(|opt| opt.is_model())
        .and_then(selected_choice_label);

    let effective_options = if selected_model.is_none() && selected_thought.is_none() {
        default_options
    } else {
        build_prestart_config_options_with_ops(
            &synthetic,
            &remote_provider.models,
            None,
            None,
            selected_model,
            selected_thought,
            config_ops,
        )
    };

    let model_option = effective_options.iter().find(|opt| opt.is_model()).cloned();
    let thought_option = effective_options
        .iter()
        .find(|opt| opt.is_thought_level() && !opt.options.is_empty())
        .cloned();

    let default_thought_label = if selected_thought.is_some() {
        let model_default_opts = build_prestart_config_options_with_ops(
            &synthetic,
            &remote_provider.models,
            None,
            None,
            selected_model,
            None,
            config_ops,
        );

        model_default_opts
            .iter()
            .find(|opt| opt.is_thought_level() && !opt.options.is_empty())
            .and_then(selected_choice_label)
    } else {
        thought_option.as_ref().and_then(selected_choice_label)
    };

    ResolvedBotModelOptions {
        model_option,
        default_model_label,
        thought_option,
        default_thought_label,
        models_refreshing: false,
    }
}

/// Computes curated model and reasoning-effort options for `(provider_id, selected_model, selected_thought)`
/// using the exact same pre-start pipeline as `ComposerView`.
pub(crate) fn resolve_bot_model_options(
    store: &AppState,
    provider_id: Option<&ProviderId>,
    selected_model: Option<&str>,
    selected_thought: Option<&str>,
    cx: &App,
) -> ResolvedBotModelOptions {
    let Some(provider) = provider_id.and_then(|id| store.provider_by_id(id)) else {
        return ResolvedBotModelOptions {
            model_option: None,
            default_model_label: None,
            thought_option: None,
            default_thought_label: None,
            models_refreshing: false,
        };
    };

    let models_refreshing = store.is_provider_models_refreshing(&provider.id, cx);

    let default_options = build_effective_composer_config_options(
        store,
        provider,
        &[],
        false,
        None,
        None,
        None,
        None,
    );

    let default_model_label = default_options
        .iter()
        .find(|opt| opt.is_model())
        .and_then(selected_choice_label);

    let effective_options = if selected_model.is_none() && selected_thought.is_none() {
        default_options
    } else {
        build_effective_composer_config_options(
            store,
            provider,
            &[],
            false,
            None,
            selected_model,
            selected_thought,
            None,
        )
    };

    let model_option = effective_options.iter().find(|opt| opt.is_model()).cloned();
    let thought_option = effective_options
        .iter()
        .find(|opt| opt.is_thought_level() && !opt.options.is_empty())
        .cloned();

    // Compute the default thought label for the *currently selected* model (not the provider's
    // default model) so `"Default (High)"` accurately reflects what leaving thought unset picks.
    let default_thought_label = if selected_thought.is_some() {
        let model_default_opts = build_effective_composer_config_options(
            store,
            provider,
            &[],
            false,
            None,
            selected_model,
            None,
            None,
        );

        model_default_opts
            .iter()
            .find(|opt| opt.is_thought_level() && !opt.options.is_empty())
            .and_then(selected_choice_label)
    } else {
        thought_option.as_ref().and_then(selected_choice_label)
    };

    ResolvedBotModelOptions {
        model_option,
        default_model_label,
        thought_option,
        default_thought_label,
        models_refreshing,
    }
}

/// Triggers silent model discovery when a provider has no cached models yet, matching `ComposerView`.
pub(crate) fn ensure_bot_provider_models_loaded(
    store: &Entity<AppState>,
    provider_id: &ProviderId,
    cx: &mut App,
) {
    let should_refresh = {
        let s = store.read(cx);
        s.provider_by_id(provider_id).is_some()
            && s.provider_models(provider_id).is_empty()
            && !s.is_provider_models_refreshing(provider_id, cx)
    };

    if should_refresh {
        refresh_provider_models_silently(store, provider_id.clone(), cx);
    }
}

/// Schedules silent model discovery via `App::defer` so `AppState::update` runs only after any
/// active child dialog entity leases have unwound (preserving the downward update DAG).
pub(crate) fn defer_ensure_bot_provider_models_loaded(
    store: &Entity<AppState>,
    provider_id: ProviderId,
    cx: &mut App,
) {
    let should_refresh = {
        let s = store.read(cx);
        s.provider_by_id(&provider_id).is_some()
            && s.provider_models(&provider_id).is_empty()
            && !s.is_provider_models_refreshing(&provider_id, cx)
    };

    if !should_refresh {
        return;
    }

    let store_weak = store.downgrade();

    cx.defer(move |cx| {
        if let Some(store) = store_weak.upgrade() {
            ensure_bot_provider_models_loaded(&store, &provider_id, cx);
        }
    });
}

/// Reconciles an existing `thought_level_override` after changing the selected model, clearing it
/// if the new model does not support reasoning effort or does not include that choice.
pub(crate) fn reconcile_thought_override_for_target(
    store: &AppState,
    host_id: Option<&DeviceId>,
    provider_id: Option<&ProviderId>,
    model_override: Option<&str>,
    current_thought: Option<&str>,
    cx: &App,
) -> Option<String> {
    let current = current_thought?.trim();

    if current.is_empty() {
        return None;
    }

    let resolved = resolve_bot_model_options_for_target(
        store,
        host_id,
        provider_id,
        model_override,
        Some(current),
        cx,
    );

    resolved
        .thought_option
        .filter(|opt| opt.options.iter().any(|choice| choice.value == current))
        .map(|_| current.to_string())
}

fn build_override_select_items(
    option: &ChatConfigOption,
    default_label: SharedString,
    selected: Option<&str>,
) -> (Vec<Option<String>>, Vec<SelectOption>, usize) {
    let mut values: Vec<Option<String>> = Vec::with_capacity(option.options.len() + 2);
    let mut items: Vec<SelectOption> = Vec::with_capacity(option.options.len() + 2);

    values.push(None);
    items.push(SelectOption::new(default_label));

    for choice in &option.options {
        values.push(Some(choice.value.clone()));

        let desc = choice
            .description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty());

        let item = match desc {
            Some(desc) => SelectOption::with_description(choice.name.clone(), desc.to_string()),
            None => SelectOption::new(choice.name.clone()),
        };

        items.push(item);
    }

    let selected_trimmed = selected.map(str::trim).filter(|s| !s.is_empty());

    let selected_idx = match selected_trimmed {
        None => 0,
        Some(val) => match values.iter().position(|v| v.as_deref() == Some(val)) {
            Some(idx) => idx,
            None => {
                // Preserve legacy saved overrides that are no longer in the discovered catalog.
                let idx = values.len();
                values.push(Some(val.to_string()));
                items.push(SelectOption::new(val.to_string()));
                idx
            }
        },
    };

    (values, items, selected_idx)
}

fn render_disabled_model_placeholder(
    id: SharedString,
    label: SharedString,
    hint: SharedString,
    refreshing: bool,
    compact: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let height = if compact { px(28.0) } else { px(32.0) };

    let mut box_el = h_between_gap(6.0)
        .id(id)
        .w_full()
        .h(height)
        .px(px(10.0))
        .surface(7.0, theme.border_subtle, theme.bg_control)
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.fg_muted)
        .opacity(if refreshing { 0.8 } else { 0.6 })
        .cursor(if refreshing {
            CursorStyle::Arrow
        } else {
            CursorStyle::OperationNotAllowed
        })
        .tooltip(tooltip_text(hint));

    let mut left = h_stack(6.0).flex_min_w_0();

    if refreshing {
        left = left.child(Spinner::new().size(px(12.0)));
    }

    left = left.child(gpui::div().min_w_0().truncate().child(label));
    box_el = box_el.child(left);

    if !refreshing {
        box_el = box_el.child(
            Icon::new(IconName::ChevronDown)
                .size(px(12.0))
                .color(theme.fg_muted),
        );
    }

    box_el.into_any_element()
}

/// Renders a composer-aligned Model dropdown selector (or loading/unavailable placeholder when the
/// provider has not exposed a model catalog yet).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_bot_model_select(
    id: impl Into<SharedString>,
    resolved: &ResolvedBotModelOptions,
    selected_model: Option<&str>,
    compact: bool,
    min_width: Option<Pixels>,
    cx: &App,
    on_select: impl Fn(Option<String>, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let id = id.into();

    let Some(model_opt) = resolved
        .model_option
        .as_ref()
        .filter(|opt| !opt.options.is_empty())
    else {
        let label = if resolved.models_refreshing {
            tr!(cx, "composer.model_refreshing")
        } else if let Some(saved) = selected_model.map(str::trim).filter(|s| !s.is_empty()) {
            SharedString::from(saved.to_string())
        } else {
            tr!(cx, "bot.model_default_auto")
        };

        let hint = if resolved.models_refreshing {
            tr!(cx, "composer.model_refreshing_hint")
        } else {
            tr!(cx, "composer.model_loading_hint")
        };

        return render_disabled_model_placeholder(
            id,
            label,
            hint,
            resolved.models_refreshing,
            compact,
            cx,
        );
    };

    let default_label = match resolved.default_model_label.as_deref() {
        Some(model_name) => tr!(cx, "bot.model_default_option", model = model_name),
        None => tr!(cx, "bot.model_default_auto"),
    };

    let (values, options, selected_idx) =
        build_override_select_items(model_opt, default_label, selected_model);
    let values = Rc::new(values);

    let mut select = Select::auto(id, options, selected_idx)
        .align(SelectAlign::Left)
        .compact(compact)
        .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
        .on_select(move |&idx, window, cx| {
            if let Some(next) = values.get(idx) {
                on_select(next.clone(), window, cx);
            }
        });

    if let Some(width) = min_width {
        select = select.min_width(width);
    }

    select.into_any_element()
}

/// Renders a composer-aligned Reasoning Effort dropdown selector when the effective model supports
/// thought levels; returns `None` when the model exposes no thought-level choices.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_bot_thought_select(
    id: impl Into<SharedString>,
    resolved: &ResolvedBotModelOptions,
    selected_thought: Option<&str>,
    compact: bool,
    min_width: Option<Pixels>,
    cx: &App,
    on_select: impl Fn(Option<String>, &mut Window, &mut App) + 'static,
) -> Option<AnyElement> {
    let thought_opt = resolved
        .thought_option
        .as_ref()
        .filter(|opt| !opt.options.is_empty())?;

    let default_label = match resolved.default_thought_label.as_deref() {
        Some(level) => tr!(cx, "bot.thought_default_option", level = level),
        None => tr!(cx, "bot.thought_default_auto"),
    };

    let (values, options, selected_idx) =
        build_override_select_items(thought_opt, default_label, selected_thought);
    let values = Rc::new(values);

    let mut select = Select::auto(id.into(), options, selected_idx)
        .align(SelectAlign::Left)
        .compact(compact)
        .priority(OVERLAY_PRIORITY_DIALOG_SELECT)
        .on_select(move |&idx, window, cx| {
            if let Some(next) = values.get(idx) {
                on_select(next.clone(), window, cx);
            }
        });

    if let Some(width) = min_width {
        select = select.min_width(width);
    }

    Some(select.into_any_element())
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};

    use super::build_override_select_items;

    #[test]
    fn override_select_prepends_default_and_preserves_legacy_values() {
        let opt = ChatConfigOption::select(
            "model",
            "Model",
            "gpt-5",
            vec![
                ConfigSelectOption::new("gpt-5", "GPT-5").with_description("Flagship"),
                ConfigSelectOption::new("gpt-5-mini", "GPT-5 Mini"),
            ],
        );

        let (values, items, idx) =
            build_override_select_items(&opt, "Default (GPT-5)".into(), None);
        assert_eq!(idx, 0);
        assert_eq!(
            values,
            vec![None, Some("gpt-5".into()), Some("gpt-5-mini".into())]
        );
        assert_eq!(items.len(), 3);

        let (_, _, matched_idx) =
            build_override_select_items(&opt, "Default (GPT-5)".into(), Some("gpt-5-mini"));
        assert_eq!(matched_idx, 2);

        let (legacy_vals, legacy_items, legacy_idx) =
            build_override_select_items(&opt, "Default (GPT-5)".into(), Some("custom-old"));
        assert_eq!(legacy_idx, 3);
        assert_eq!(legacy_vals.last(), Some(&Some("custom-old".to_string())));
        assert_eq!(legacy_items.len(), 4);
    }
}
