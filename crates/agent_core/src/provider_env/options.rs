use std::collections::{HashMap, HashSet};

use nmd_protocol::chat::{
    ChatConfigOption, ChatConfigOptionCategory, ChatConfigOptionType, ConfigSelectOption,
};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ProviderType,
};
use nmd_storage::provider::{ModelThoughtLevelsPolicy, ProviderConfig, ProviderModelSettings};

use crate::drivers::{driver_for_kind, is_elevated_permission_mode};
use crate::normalize_common::DSH_CUSTOM_PROVIDER_ID;
use crate::provider_env::provider_has_custom_endpoint;
use crate::thought_level_memory::{is_thought_level_option_id, resolve_model_switch_thought_level};

/// Extracts a single `thought_level` `ModelOptionDescriptor` from live `ChatConfigOption` slots.
pub fn extract_thought_descriptor_from_config_options(
    config_options: &[ChatConfigOption],
) -> Option<Vec<ModelOptionDescriptor>> {
    config_options
        .iter()
        .find(|opt| opt.is_thought_level())
        .and_then(|opt| {
            if opt.options.is_empty() {
                return None;
            }

            let choices = opt
                .options
                .iter()
                .map(|choice| ModelOptionChoice {
                    value: choice.value.clone(),
                    label: choice.name.clone(),
                    description: choice.description.clone(),
                    is_default: Some(opt.current_value == choice.value),
                })
                .collect();

            Some(vec![ModelOptionDescriptor::Select {
                id: opt.id.clone(),
                label: opt.name.clone(),
                description: opt.description.clone(),
                choices,
            }])
        })
}

/// Extracts `DiscoveredProviderModel` entries from live `ChatConfigOption` slots
/// (`id == "model"` and optional thought-level slot).
pub fn extract_discovered_models_from_config_options(
    config_options: &[ChatConfigOption],
) -> Vec<DiscoveredProviderModel> {
    let Some(model_opt) = config_options.iter().find(|opt| is_model_opt(opt)) else {
        return Vec::new();
    };

    let thought_opt = extract_thought_descriptor_from_config_options(config_options);

    model_opt
        .options
        .iter()
        .map(|choice| DiscoveredProviderModel {
            slug: choice.value.clone(),
            name: choice.name.clone(),
            description: choice.description.clone(),
            is_default: (model_opt.current_value == choice.value).then_some(true),
            options: thought_opt.clone(),
        })
        .collect()
}

/// Option mutations queued before a provider process starts and flushed right after startup.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingChatOptions {
    pub mode: Option<String>,
    pub config_options: Vec<(String, String)>,
}

impl PendingChatOptions {
    pub fn is_empty(&self) -> bool {
        self.mode.is_none() && self.config_options.is_empty()
    }

    pub fn set_mode(&mut self, mode_id: String) {
        self.mode = Some(mode_id);
    }

    pub fn set_config_option(&mut self, config_id: String, value: String) {
        if config_id.eq_ignore_ascii_case("mode") {
            self.set_mode(value);
            return;
        }

        if config_id.eq_ignore_ascii_case("model") {
            // Switching models invalidates any previously queued effort selection for the old model.
            self.config_options
                .retain(|(id, _)| !is_thought_level_option_id(id));
        }

        if let Some((_, existing)) = self
            .config_options
            .iter_mut()
            .find(|(id, _)| id.eq_ignore_ascii_case(&config_id))
        {
            *existing = value;
        } else {
            self.config_options.push((config_id, value));
        }
    }

    /// Inserts a startup default or saved `model` target when no explicit model switch was queued,
    /// preserving any pre-start `thought_level` selection made against that model.
    pub fn set_startup_model_if_absent(&mut self, model_id: String) -> bool {
        if self
            .config_options
            .iter()
            .any(|(id, _)| id.eq_ignore_ascii_case("model"))
        {
            return false;
        }

        self.config_options.push(("model".to_string(), model_id));

        true
    }

    /// Returns queued config options ordered so `model` applies before `thought_level` and extras.
    pub fn ordered_config_options(&self) -> Vec<(String, String)> {
        let mut ordered = Vec::with_capacity(self.config_options.len());

        for (id, value) in &self.config_options {
            if id.eq_ignore_ascii_case("model") {
                ordered.push((id.clone(), value.clone()));
            }
        }

        for (id, value) in &self.config_options {
            if !id.eq_ignore_ascii_case("model") {
                ordered.push((id.clone(), value.clone()));
            }
        }

        ordered
    }
}

pub fn mode_option_has_native_full_access(opt: &ChatConfigOption) -> bool {
    opt.options.iter().any(|choice| {
        choice.is_elevated_permission
            || is_elevated_permission_mode(&choice.value, Some(&choice.name))
    })
}

pub fn config_options_have_native_full_access(options: &[ChatConfigOption]) -> bool {
    options
        .iter()
        .find(|opt| is_mode_opt(opt))
        .is_some_and(mode_option_has_native_full_access)
}

pub fn ensure_full_access_mode_choice_with_option(
    opt: &mut ChatConfigOption,
    full_access_choice: ConfigSelectOption,
) -> bool {
    if mode_option_has_native_full_access(opt) {
        return false;
    }

    opt.options.push(full_access_choice);

    true
}

pub fn ensure_full_access_mode_choice(
    opt: &mut ChatConfigOption,
    provider_kind: ProviderType,
) -> bool {
    ensure_full_access_mode_choice_with_option(
        opt,
        driver_for_kind(provider_kind).full_access_mode_choice(),
    )
}

pub fn default_mode_option_for_provider(provider: &ProviderConfig) -> ChatConfigOption {
    driver_for_kind(provider.ty()).default_mode_option()
}

/// Normalizes legacy provider-specific mode identifiers (for example Antigravity's old `"ask"`
/// placeholder into its real `"default"` ACP mode).
pub fn normalize_provider_mode_id(provider_kind: ProviderType, raw_mode: &str) -> Option<String> {
    driver_for_kind(provider_kind).normalize_mode_id(raw_mode)
}

/// Resolves the effective default permission mode for a provider.
pub fn resolve_provider_default_mode(provider: &ProviderConfig) -> Option<String> {
    let driver = driver_for_kind(provider.ty());

    if let Some(configured) = provider
        .models
        .as_ref()
        .and_then(|s| s.default_mode.as_deref())
        .and_then(|raw| driver.normalize_mode_id(raw))
    {
        return Some(configured);
    }

    driver.implicit_default_mode().map(str::to_string)
}

/// Resolves a persisted `last_model_id` against a list of available model choices.
/// Handles Antigravity imported slugs that include a trailing effort suffix (such as
/// `"gemini-4-neon-xhigh"` matching `"gemini-4-neon"`).
pub fn resolve_saved_model_choice<'a>(
    provider_kind: ProviderType,
    saved_model: &str,
    choices: &'a [ConfigSelectOption],
) -> Option<&'a str> {
    let trimmed = saved_model.trim();

    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = choices.iter().find(|choice| choice.value == trimmed) {
        return Some(exact.value.as_str());
    }

    if provider_kind == ProviderType::Antigravity {
        for suffix in ["-xhigh", "-high", "-medium", "-low", "-max", "-minimal"] {
            if let Some(base) = trimmed.strip_suffix(suffix)
                && let Some(matched) = choices.iter().find(|choice| choice.value == base)
            {
                return Some(matched.value.as_str());
            }
        }
    }

    None
}

fn is_mode_opt(opt: &ChatConfigOption) -> bool {
    opt.id.eq_ignore_ascii_case("mode")
        || opt
            .category
            .as_deref()
            .is_some_and(|cat| cat.eq_ignore_ascii_case("mode"))
}

fn is_model_opt(opt: &ChatConfigOption) -> bool {
    opt.id.eq_ignore_ascii_case("model")
        || opt
            .category
            .as_deref()
            .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
}

/// Unified resolver for a model's thinking intensity selector across pre-start, pending overlay,
/// and live session curation. Honors per-model `ModelThoughtLevelsPolicy` (`Inherit`, `Disabled`,
/// or `Custom`) while preserving the native option ID (e.g. `"reasoning_effort"` on ACP backends).
pub fn resolve_effective_thought_option(
    model_slug: &str,
    native_option: Option<&ChatConfigOption>,
    discovered_models: &[DiscoveredProviderModel],
    provider_settings: Option<&ProviderModelSettings>,
    preferred_value: Option<&str>,
) -> Option<ChatConfigOption> {
    resolve_effective_thought_option_with_policy(
        model_slug,
        native_option,
        discovered_models,
        provider_settings,
        preferred_value,
        false,
    )
}

/// Resolves a model's effective thought-level selector, restricting `Inherit` lookups strictly
/// to discovered catalog choices when `strict_discovered_only` is true (custom endpoints).
pub fn resolve_effective_thought_option_with_policy(
    model_slug: &str,
    native_option: Option<&ChatConfigOption>,
    discovered_models: &[DiscoveredProviderModel],
    provider_settings: Option<&ProviderModelSettings>,
    preferred_value: Option<&str>,
    strict_discovered_only: bool,
) -> Option<ChatConfigOption> {
    resolve_effective_thought_option_inner(
        model_slug,
        native_option,
        discovered_models,
        provider_settings,
        preferred_value,
        strict_discovered_only,
    )
}

/// Finds the first non-empty thought-level select descriptor in an option descriptor slice.
pub fn find_thought_option_in_descriptors(
    options: &[ModelOptionDescriptor],
) -> Option<(&str, &str, Option<&str>, &[ModelOptionChoice])> {
    options.iter().find_map(|desc| match desc {
        ModelOptionDescriptor::Select {
            id,
            label,
            description,
            choices,
        } if is_thought_level_option_id(id) && !choices.is_empty() => Some((
            id.as_str(),
            label.as_str(),
            description.as_deref(),
            choices.as_slice(),
        )),
        _ => None,
    })
}

/// Finds the first non-empty thought-level select descriptor on a discovered model entry.
pub fn find_discovered_thought_option<'a>(
    discovered_models: &'a [DiscoveredProviderModel],
    model_slug: &str,
) -> Option<(&'a str, &'a str, Option<&'a str>, &'a [ModelOptionChoice])> {
    let clean_slug = model_slug.trim();

    discovered_models
        .iter()
        .find(|entry| entry.slug == clean_slug)
        .and_then(|entry| entry.options.as_deref())
        .and_then(find_thought_option_in_descriptors)
}

/// Resolves the target `(option_id, desired_value, current_value)` for a provider's saved or
/// configured default thinking intensity against live session `config_options`.
pub fn resolve_provider_thought_level(
    live_options: &[ChatConfigOption],
    provider_settings: Option<&ProviderModelSettings>,
    preferred_level: Option<&str>,
) -> Option<(String, String, String)> {
    let active_model = live_options
        .iter()
        .find(|opt| is_model_opt(opt))
        .map(|opt| opt.current_value.as_str());
    let spec =
        provider_settings.and_then(|s| active_model.and_then(|slug| s.thought_level_spec(slug)));

    if spec.is_some_and(|s| s.supported == ModelThoughtLevelsPolicy::Disabled) {
        return None;
    }

    let custom_allowed: Option<Vec<String>> = match spec.map(|s| &s.supported) {
        Some(ModelThoughtLevelsPolicy::Custom { levels }) => {
            let values: Vec<String> = levels
                .iter()
                .map(|entry| entry.value.trim().to_string())
                .filter(|val| !val.is_empty())
                .collect();
            (!values.is_empty()).then_some(values)
        }
        _ => None,
    };

    let thought_opt = live_options.iter().find(|opt| opt.is_thought_level());

    let (thought_id, current_value) = match thought_opt {
        Some(opt) => (opt.id.clone(), opt.current_value.clone()),
        None if custom_allowed.is_some() => ("thought_level".to_string(), String::new()),
        None => return None,
    };

    let allowed_values: Option<Vec<String>> = custom_allowed.or_else(|| {
        thought_opt
            .filter(|opt| !opt.options.is_empty())
            .map(|opt| opt.options.iter().map(|c| c.value.clone()).collect())
    });

    let desired = resolve_model_switch_thought_level(
        active_model,
        provider_settings,
        preferred_level,
        None,
        None,
        allowed_values.as_deref(),
    )?;

    Some((thought_id, desired, current_value))
}

fn resolve_effective_thought_option_inner(
    model_slug: &str,
    native_option: Option<&ChatConfigOption>,
    discovered_models: &[DiscoveredProviderModel],
    provider_settings: Option<&ProviderModelSettings>,
    preferred_value: Option<&str>,
    strict_discovered_only: bool,
) -> Option<ChatConfigOption> {
    let clean_slug = model_slug.trim();

    if clean_slug.is_empty() {
        return None;
    }

    let spec = provider_settings.and_then(|s| s.thought_level_spec(clean_slug));
    let has_discovered_entry = discovered_models
        .iter()
        .any(|entry| entry.slug == clean_slug);
    let discovered_thought = find_discovered_thought_option(discovered_models, clean_slug);
    let option_id = native_option
        .map(|opt| opt.id.clone())
        .or_else(|| discovered_thought.map(|(id, _, _, _)| id.to_string()))
        .unwrap_or_else(|| "thought_level".to_string());

    let option_name = native_option
        .map(|opt| opt.name.clone())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            discovered_thought
                .map(|(_, label, _, _)| label.to_string())
                .filter(|label| !label.trim().is_empty())
        })
        .unwrap_or_else(|| "Effort".to_string());

    let option_description = native_option
        .and_then(|opt| opt.description.clone())
        .or_else(|| discovered_thought.and_then(|(_, _, desc, _)| desc.map(str::to_string)));

    let (select_choices, fallback_model_default): (Vec<ConfigSelectOption>, Option<String>) =
        match spec.map(|s| &s.supported) {
            Some(ModelThoughtLevelsPolicy::Disabled) => return None,
            Some(ModelThoughtLevelsPolicy::Custom { levels }) => {
                let mut seen = HashSet::new();
                let mut built = Vec::new();

                for level in levels {
                    let trimmed = level.value.trim();

                    if trimmed.is_empty() || !seen.insert(trimmed.to_string()) {
                        continue;
                    }

                    built.push(
                        ConfigSelectOption::new(trimmed, level.display_label())
                            .with_optional_description(level.display_description()),
                    );
                }

                if built.is_empty() {
                    return None;
                }

                (built, None)
            }
            Some(ModelThoughtLevelsPolicy::Inherit) | None => {
                if strict_discovered_only && has_discovered_entry {
                    if let Some((_, _, _, choices)) = discovered_thought {
                        let mapped: Vec<ConfigSelectOption> = choices
                            .iter()
                            .map(|choice| {
                                ConfigSelectOption::new(choice.value.clone(), choice.label.clone())
                                    .with_optional_description(choice.description.clone())
                            })
                            .collect();

                        let model_default = choices
                            .iter()
                            .find(|choice| choice.is_default == Some(true))
                            .map(|choice| choice.value.clone());

                        (mapped, model_default)
                    } else {
                        return None;
                    }
                } else if let Some(native) = native_option
                    && !native.options.is_empty()
                {
                    let native_current = (!native.current_value.trim().is_empty())
                        .then(|| native.current_value.clone());
                    (native.options.clone(), native_current)
                } else if let Some((_, _, _, choices)) = discovered_thought {
                    let mapped: Vec<ConfigSelectOption> = choices
                        .iter()
                        .map(|choice| {
                            ConfigSelectOption::new(choice.value.clone(), choice.label.clone())
                                .with_optional_description(choice.description.clone())
                        })
                        .collect();

                    let model_default = choices
                        .iter()
                        .find(|choice| choice.is_default == Some(true))
                        .map(|choice| choice.value.clone());

                    (mapped, model_default)
                } else {
                    return None;
                }
            }
        };

    let native_current = native_option
        .map(|opt| opt.current_value.as_str())
        .map(str::trim)
        .filter(|val| !val.is_empty());
    let supported_values: Vec<String> = select_choices
        .iter()
        .map(|choice| choice.value.clone())
        .collect();

    let current_value = resolve_model_switch_thought_level(
        Some(clean_slug),
        provider_settings,
        preferred_value,
        native_current,
        fallback_model_default.as_deref(),
        Some(&supported_values),
    )
    .or_else(|| select_choices.first().map(|choice| choice.value.clone()))
    .unwrap_or_default();

    Some(ChatConfigOption {
        id: option_id,
        name: option_name,
        option_category: ChatConfigOptionCategory::ThoughtLevel,
        category: Some("thought_level".to_string()),
        description: option_description,
        option_type: ChatConfigOptionType::Select,
        current_value,
        options: select_choices,
        presentation: None,
    })
}

/// Curated model row combining discovered catalog metadata with provider settings overrides
/// (custom models, ordering, favorites, and hidden flags).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CuratedProviderModel {
    pub slug: String,
    pub name: String,
    pub description: Option<String>,
    pub is_discovered: bool,
    pub is_favorite: bool,
    pub is_hidden: bool,
    pub options: Option<Vec<ModelOptionDescriptor>>,
}

struct ModelCatalogEntry {
    slug: String,
    name: String,
    description: Option<String>,
    is_discovered: bool,
    is_custom_choice: Option<bool>,
    is_favorite: bool,
    is_hidden: bool,
    is_elevated_permission: bool,
    options: Option<Vec<ModelOptionDescriptor>>,
}

fn build_curated_model_entries(
    base_entries: impl IntoIterator<Item = ModelCatalogEntry>,
    settings: Option<&ProviderModelSettings>,
) -> Vec<ModelCatalogEntry> {
    let favorites: HashSet<&str> = settings
        .map(|s| s.favorite_models.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let hidden: HashSet<&str> = settings
        .map(|s| s.hidden_models.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let mut by_slug: HashMap<String, ModelCatalogEntry> = HashMap::new();
    let mut natural_order: Vec<String> = Vec::new();

    for mut entry in base_entries {
        let trimmed_slug = entry.slug.trim();

        if trimmed_slug.is_empty() {
            continue;
        }

        let slug = trimmed_slug.to_string();

        if !by_slug.contains_key(&slug) {
            natural_order.push(slug.clone());
        }

        entry.is_favorite = favorites.contains(slug.as_str());
        entry.is_hidden = hidden.contains(slug.as_str());
        entry.slug = slug.clone();

        by_slug.insert(slug, entry);
    }

    if let Some(s) = settings {
        for custom in &s.custom_models {
            let trimmed_slug = custom.slug.trim();

            if trimmed_slug.is_empty() {
                continue;
            }

            let existing = by_slug.get(trimmed_slug);
            let existed = existing.is_some();
            let is_discovered = existing.is_some_and(|e| e.is_discovered);
            let fallback_desc = existing.and_then(|e| e.description.clone());
            let options = custom
                .options
                .clone()
                .or_else(|| existing.and_then(|e| e.options.clone()));

            if !existed {
                natural_order.push(trimmed_slug.to_string());
            }

            let display_name = custom
                .name
                .as_deref()
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| trimmed_slug.to_string());

            by_slug.insert(
                trimmed_slug.to_string(),
                ModelCatalogEntry {
                    slug: trimmed_slug.to_string(),
                    name: display_name,
                    description: fallback_desc,
                    is_discovered,
                    is_custom_choice: (!existed).then_some(true),
                    is_favorite: favorites.contains(trimmed_slug),
                    is_hidden: hidden.contains(trimmed_slug),
                    is_elevated_permission: false,
                    options,
                },
            );
        }
    }

    let mut ordered = Vec::with_capacity(by_slug.len());
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(s) = settings {
        for slug in &s.model_order {
            if seen.insert(slug.clone())
                && let Some(entry) = by_slug.remove(slug)
            {
                ordered.push(entry);
            }
        }
    }

    for slug in natural_order {
        if seen.insert(slug.clone())
            && let Some(entry) = by_slug.remove(&slug)
        {
            ordered.push(entry);
        }
    }

    ordered
}

/// Resolves a provider's curated model catalog from discovered models and `ProviderModelSettings`,
/// applying slug trimming/filtering, whitespace-safe display name fallback, deduplication,
/// custom model overlays, and `model_order` precedence while retaining hidden metadata.
pub fn curate_provider_models(
    discovered_models: &[DiscoveredProviderModel],
    settings: Option<&ProviderModelSettings>,
) -> Vec<CuratedProviderModel> {
    let base_entries = discovered_models.iter().map(|item| {
        let slug = item.slug.trim();

        let name = if item.name.trim().is_empty() {
            slug.to_string()
        } else {
            item.name.clone()
        };

        ModelCatalogEntry {
            slug: slug.to_string(),
            name,
            description: item.description.clone(),
            is_discovered: true,
            is_custom_choice: None,
            is_favorite: false,
            is_hidden: false,
            is_elevated_permission: false,
            options: item.options.clone(),
        }
    });

    build_curated_model_entries(base_entries, settings)
        .into_iter()
        .map(|entry| CuratedProviderModel {
            slug: entry.slug,
            name: entry.name,
            description: entry.description,
            is_discovered: entry.is_discovered,
            is_favorite: entry.is_favorite,
            is_hidden: entry.is_hidden,
            options: entry.options,
        })
        .collect()
}

fn curate_model_choices(
    base_choices: &[ConfigSelectOption],
    current_value: &str,
    settings: Option<&ProviderModelSettings>,
) -> Vec<ConfigSelectOption> {
    let base_entries = base_choices.iter().map(|entry| ModelCatalogEntry {
        slug: entry.value.clone(),
        name: entry.name.clone(),
        description: entry.description.clone(),
        is_discovered: entry.is_custom != Some(true),
        is_custom_choice: entry.is_custom,
        is_favorite: false,
        is_hidden: false,
        is_elevated_permission: entry.is_elevated_permission,
        options: None,
    });

    let mut fav_rows = Vec::new();
    let mut regular_rows = Vec::new();

    for entry in build_curated_model_entries(base_entries, settings) {
        if entry.is_hidden && entry.slug != current_value {
            continue;
        }

        let choice = ConfigSelectOption {
            value: entry.slug,
            name: entry.name,
            description: entry.description,
            is_custom: entry.is_custom_choice,
            is_favorite: entry.is_favorite.then_some(true),
            is_elevated_permission: entry.is_elevated_permission,
        };

        if entry.is_favorite {
            fav_rows.push(choice);
        } else {
            regular_rows.push(choice);
        }
    }

    fav_rows.extend(regular_rows);

    fav_rows
}

fn discovered_models_to_select_choices(
    discovered_models: &[DiscoveredProviderModel],
) -> Vec<ConfigSelectOption> {
    discovered_models
        .iter()
        .map(|entry| {
            let name = if entry.name.trim().is_empty() {
                entry.slug.clone()
            } else {
                entry.name.clone()
            };

            ConfigSelectOption::new(entry.slug.clone(), name)
                .with_optional_description(entry.description.clone())
        })
        .collect()
}

/// Applies provider settings curation (ensuring Full access mode availability, custom models,
/// model order, favorites, hidden models, and per-model thinking intensity policy) onto a set
/// of composer `ChatConfigOption` slots.
pub fn apply_provider_model_curation(
    options: Vec<ChatConfigOption>,
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
) -> Vec<ChatConfigOption> {
    let provider_kind = provider.ty();
    let settings = provider.models.as_ref();
    let has_custom_endpoint = provider_has_custom_endpoint(provider);
    let use_discovered_catalog = has_custom_endpoint && !discovered_models.is_empty();
    let mut active_model_slug: Option<String> = None;

    let mut curated_options: Vec<ChatConfigOption> = options
        .into_iter()
        .map(|mut opt| {
            if is_mode_opt(&opt) {
                ensure_full_access_mode_choice(&mut opt, provider_kind);
            } else if is_model_opt(&opt) {
                let discovered_choices = if use_discovered_catalog {
                    discovered_models_to_select_choices(discovered_models)
                } else {
                    Vec::new()
                };

                if use_discovered_catalog
                    && provider_kind == ProviderType::Dsh
                    && let Some(stripped) = opt
                        .current_value
                        .strip_prefix(&format!("{DSH_CUSTOM_PROVIDER_ID}/"))
                    && discovered_choices
                        .iter()
                        .any(|choice| choice.value == stripped)
                {
                    opt.current_value = stripped.to_string();
                }

                let base_choices: &[ConfigSelectOption] = if use_discovered_catalog {
                    &discovered_choices
                } else {
                    &opt.options
                };

                let curated = curate_model_choices(base_choices, &opt.current_value, settings);

                if !curated.is_empty()
                    && !curated
                        .iter()
                        .any(|choice| choice.value == opt.current_value)
                {
                    opt.current_value = curated[0].value.clone();
                }

                active_model_slug = Some(opt.current_value.clone());
                opt.options = curated;
            }

            opt
        })
        .collect();

    if let Some(model_slug) = active_model_slug.as_deref()
        && !model_slug.trim().is_empty()
    {
        let existing_idx = curated_options
            .iter()
            .position(ChatConfigOption::is_thought_level);
        let native_thought = existing_idx.map(|idx| curated_options[idx].clone());
        let native_current = native_thought
            .as_ref()
            .map(|opt| opt.current_value.as_str())
            .filter(|val| !val.trim().is_empty());

        let resolved = resolve_effective_thought_option_inner(
            model_slug,
            native_thought.as_ref(),
            discovered_models,
            settings,
            native_current,
            has_custom_endpoint,
        );

        match (existing_idx, resolved) {
            (Some(idx), Some(opt)) => {
                curated_options[idx] = opt;
            }
            (Some(idx), None) => {
                curated_options.remove(idx);
            }
            (None, Some(opt)) => {
                let insert_at = curated_options
                    .iter()
                    .position(is_model_opt)
                    .map_or(curated_options.len(), |idx| idx + 1);
                curated_options.insert(insert_at, opt);
            }
            (None, None) => {}
        }
    }

    curated_options
}

/// Builds immediate pre-start `ChatConfigOption` slots (permission mode, curated models,
/// and model effort options) for a new or dormant chat before its provider CLI launches.
pub fn build_prestart_config_options(
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
    template_options: Option<&[ChatConfigOption]>,
    saved_mode: Option<&str>,
    saved_model: Option<&str>,
    saved_thought_level: Option<&str>,
) -> Vec<ChatConfigOption> {
    let provider_kind = provider.ty();
    let settings = provider.models.as_ref();

    let mut mode_opt = template_options
        .and_then(|opts| {
            opts.iter()
                .find(|opt| is_mode_opt(opt) && !opt.options.is_empty())
                .cloned()
        })
        .unwrap_or_else(|| default_mode_option_for_provider(provider));
    ensure_full_access_mode_choice(&mut mode_opt, provider_kind);

    let configured_default_mode = resolve_provider_default_mode(provider);
    let normalized_saved_mode =
        saved_mode.and_then(|raw| normalize_provider_mode_id(provider_kind, raw));
    let preferred_mode = normalized_saved_mode
        .as_deref()
        .or(configured_default_mode.as_deref());

    if let Some(target_mode) = preferred_mode
        && mode_opt
            .options
            .iter()
            .any(|choice| choice.value == target_mode)
    {
        mode_opt.current_value = target_mode.to_string();
    } else if !mode_opt
        .options
        .iter()
        .any(|choice| choice.value == mode_opt.current_value)
        && let Some(first) = mode_opt.options.first()
    {
        mode_opt.current_value = first.value.clone();
    }

    let base_model_choices: Vec<ConfigSelectOption> = if !discovered_models.is_empty() {
        discovered_models_to_select_choices(discovered_models)
    } else {
        template_options
            .and_then(|opts| opts.iter().find(|opt| is_model_opt(opt)))
            .map(|opt| opt.options.clone())
            .unwrap_or_default()
    };

    let configured_default_model = settings
        .and_then(|s| s.default_model.as_deref())
        .map(str::trim)
        .filter(|val| !val.is_empty());
    let discovered_default_model = discovered_models
        .iter()
        .find(|entry| entry.is_default == Some(true))
        .map(|entry| entry.slug.as_str());

    let matched_saved_base = saved_model.and_then(|raw| {
        resolve_saved_model_choice(provider_kind, raw, &base_model_choices).or_else(|| {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then_some(trimmed)
        })
    });

    let curation_current = matched_saved_base
        .or(configured_default_model)
        .or(discovered_default_model)
        .unwrap_or("");
    let curated_models = curate_model_choices(&base_model_choices, curation_current, settings);
    let matched_saved_curated =
        saved_model.and_then(|raw| resolve_saved_model_choice(provider_kind, raw, &curated_models));

    let resolved_model_slug = [
        matched_saved_curated,
        configured_default_model,
        discovered_default_model,
    ]
    .into_iter()
    .flatten()
    .find(|candidate| {
        curated_models
            .iter()
            .any(|choice| choice.value == *candidate)
    })
    .map(str::to_string)
    .or_else(|| curated_models.first().map(|choice| choice.value.clone()))
    .unwrap_or_else(|| configured_default_model.unwrap_or("").to_string());

    let mut options = vec![
        mode_opt,
        ChatConfigOption::select(
            "model",
            "Model",
            resolved_model_slug.clone(),
            curated_models,
        ),
    ];

    if !resolved_model_slug.is_empty() {
        let template_thought =
            template_options.and_then(|opts| opts.iter().find(|opt| opt.is_thought_level()));

        if let Some(thought_opt) = resolve_effective_thought_option_inner(
            &resolved_model_slug,
            template_thought,
            discovered_models,
            settings,
            saved_thought_level,
            provider_has_custom_endpoint(provider),
        ) {
            options.push(thought_opt);
        }
    }

    if let Some(template) = template_options {
        for extra in template {
            if !is_mode_opt(extra) && !is_model_opt(extra) && !extra.is_thought_level() {
                options.push(extra.clone());
            }
        }
    }

    options
}

/// Overlays queued pre-start user selections (`PendingChatOptions`) onto composer `ChatConfigOption`
/// slots so UI feedback is immediate while actual driver dispatch waits until provider startup.
/// When a pre-start model switch occurs without a queued effort, `lookup_sticky` supplies the last
/// manually selected effort for `(provider.id, next_model)`.
pub fn apply_pending_option_overlay(
    options: &[ChatConfigOption],
    pending: &PendingChatOptions,
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
    lookup_sticky: impl FnOnce(&str) -> Option<String>,
) -> Vec<ChatConfigOption> {
    if pending.is_empty() {
        return options.to_vec();
    }

    let mut working = options.to_vec();

    if let Some(mode_id) = &pending.mode
        && let Some(mode_opt) = working.iter_mut().find(|opt| is_mode_opt(opt))
        && mode_opt
            .options
            .iter()
            .any(|choice| choice.value == *mode_id)
    {
        mode_opt.current_value = mode_id.clone();
    }

    let mut model_changed_to: Option<String> = None;

    for (config_id, value) in pending.ordered_config_options() {
        if config_id.eq_ignore_ascii_case("model") {
            if let Some(model_opt) = working.iter_mut().find(|opt| is_model_opt(opt))
                && (model_opt.options.is_empty()
                    || model_opt.options.iter().any(|choice| choice.value == value))
            {
                if model_opt.current_value != value {
                    model_changed_to = Some(value.clone());
                }
                model_opt.current_value = value;
            }
        } else if is_thought_level_option_id(&config_id)
            || working
                .iter()
                .any(|opt| opt.id.eq_ignore_ascii_case(&config_id) && opt.is_thought_level())
        {
            if let Some(ref next_model) = model_changed_to.take() {
                refresh_thought_option_for_model(
                    &mut working,
                    next_model,
                    provider,
                    discovered_models,
                    Some(value.as_str()),
                );
            } else if let Some(thought_opt) = working.iter_mut().find(|opt| opt.is_thought_level())
                && thought_opt
                    .options
                    .iter()
                    .any(|choice| choice.value == value)
            {
                thought_opt.current_value = value;
            }
        } else if let Some(opt) = working
            .iter_mut()
            .find(|opt| opt.id.eq_ignore_ascii_case(&config_id))
        {
            opt.current_value = value;
        }
    }

    if let Some(next_model) = model_changed_to {
        let sticky = lookup_sticky(&next_model);

        refresh_thought_option_for_model(
            &mut working,
            &next_model,
            provider,
            discovered_models,
            sticky.as_deref(),
        );
    }

    working
}

fn refresh_thought_option_for_model(
    options: &mut Vec<ChatConfigOption>,
    model_slug: &str,
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
    preferred_effort: Option<&str>,
) {
    let existing_idx = options.iter().position(ChatConfigOption::is_thought_level);

    let next_thought = resolve_effective_thought_option(
        model_slug,
        None,
        discovered_models,
        provider.models.as_ref(),
        preferred_effort,
    );

    match (existing_idx, next_thought) {
        (Some(idx), Some(opt)) => {
            options[idx] = opt;
        }
        (Some(idx), None) => {
            options.remove(idx);
        }
        (None, Some(opt)) => {
            let insert_at = options
                .iter()
                .position(is_model_opt)
                .map_or(options.len(), |idx| idx + 1);
            options.insert(insert_at, opt);
        }
        (None, None) => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nmd_storage::provider::{CustomModelEntry, ModelThoughtLevelSpec, ThoughtLevelOption};

    use super::*;

    #[test]
    fn curate_provider_models_applies_trim_dedup_fallback_and_order() {
        let discovered = vec![
            DiscoveredProviderModel {
                slug: "model-a".to_string(),
                name: "   ".to_string(),
                description: Some("First".to_string()),
                is_default: Some(true),
                options: Some(vec![ModelOptionDescriptor::Select {
                    id: "reasoning_effort".to_string(),
                    label: "Effort".to_string(),
                    description: None,
                    choices: vec![ModelOptionChoice {
                        value: "high".to_string(),
                        label: "High".to_string(),
                        description: None,
                        is_default: Some(true),
                    }],
                }]),
            },
            DiscoveredProviderModel {
                slug: "model-a".to_string(),
                name: "Model A".to_string(),
                description: Some("Updated".to_string()),
                is_default: None,
                options: None,
            },
            DiscoveredProviderModel {
                slug: "model-b".to_string(),
                name: "Model B".to_string(),
                description: None,
                is_default: None,
                options: None,
            },
        ];

        let settings = ProviderModelSettings {
            custom_models: vec![
                CustomModelEntry {
                    slug: "   ".to_string(),
                    name: Some("Blank".to_string()),
                    options: None,
                },
                CustomModelEntry {
                    slug: "  model-c ".to_string(),
                    name: Some("   ".to_string()),
                    options: None,
                },
                CustomModelEntry {
                    slug: "model-b".to_string(),
                    name: Some("  Custom B ".to_string()),
                    options: None,
                },
            ],
            favorite_models: vec!["model-c".to_string()],
            hidden_models: vec!["model-a".to_string()],
            model_order: vec!["model-b".to_string(), "model-c".to_string()],
            ..ProviderModelSettings::default()
        };

        let curated = curate_provider_models(&discovered, Some(&settings));
        let slugs: Vec<&str> = curated.iter().map(|m| m.slug.as_str()).collect();
        assert_eq!(slugs, vec!["model-b", "model-c", "model-a"]);

        assert_eq!(curated[0].name, "Custom B");
        assert!(curated[0].is_discovered);
        assert_eq!(curated[1].name, "model-c");
        assert!(!curated[1].is_discovered);
        assert!(curated[1].is_favorite);
        assert!(curated[2].is_hidden);
    }

    #[test]
    fn resolve_provider_thought_level_honors_disabled_custom_and_precedence() {
        let live_options = vec![
            ChatConfigOption::select(
                "model",
                "Model",
                "gpt-5",
                vec![ConfigSelectOption::new("gpt-5", "GPT-5")],
            ),
            ChatConfigOption::select(
                "reasoning_effort",
                "Effort",
                "medium",
                vec![
                    ConfigSelectOption::new("low", "Low"),
                    ConfigSelectOption::new("medium", "Medium"),
                    ConfigSelectOption::new("high", "High"),
                ],
            ),
        ];

        let mut specs = BTreeMap::new();

        specs.insert(
            "gpt-5".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Custom {
                    levels: vec![
                        ThoughtLevelOption {
                            value: "low".to_string(),
                            label: None,
                            description: None,
                        },
                        ThoughtLevelOption {
                            value: "high".to_string(),
                            label: None,
                            description: None,
                        },
                    ],
                },
                default_level: Some("high".to_string()),
            },
        );

        let settings = ProviderModelSettings {
            default_thought_level: Some("low".to_string()),
            model_thought_specs: specs,
            ..ProviderModelSettings::default()
        };

        // Preferred value "medium" is outside custom levels, so falls back to per-model "high".
        assert_eq!(
            resolve_provider_thought_level(&live_options, Some(&settings), Some("medium")),
            Some((
                "reasoning_effort".to_string(),
                "high".to_string(),
                "medium".to_string()
            ))
        );

        let mut disabled_specs = BTreeMap::new();

        disabled_specs.insert(
            "gpt-5".to_string(),
            ModelThoughtLevelSpec {
                supported: ModelThoughtLevelsPolicy::Disabled,
                default_level: Some("high".to_string()),
            },
        );

        let disabled_settings = ProviderModelSettings {
            model_thought_specs: disabled_specs,
            ..ProviderModelSettings::default()
        };
        assert_eq!(
            resolve_provider_thought_level(&live_options, Some(&disabled_settings), Some("high")),
            None
        );
    }
}
