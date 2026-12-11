use std::collections::{HashMap, HashSet};

use nmd_protocol::chat::{ChatConfigOption, ChatConfigOptionType, ChatPhase, ConfigSelectOption};
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor, ModelThoughtLevelsPolicy,
    ProviderConfig, ProviderKind, ProviderModelSettings, format_thought_level_label,
};

use crate::claude::normalize::CLAUDE_FULL_ACCESS_UI_MODE;
use crate::codex::normalize::{
    CODEX_FULL_ACCESS_UI_MODE, CODEX_MODE_PRESETS, CodexModelDescriptor,
};
use crate::dsh::normalize::{
    DSH_BYPASS_MODE_ID, DSH_DEFAULT_MODE_ID, DSH_PLAN_MODE_ID, DshModelCatalog,
};
use crate::thought_level_memory::{
    ModelThoughtLevelMemory, is_thought_level_option, is_thought_level_option_id,
};

/// Converts Codex model descriptors into normalized `DiscoveredProviderModel` entries.
pub fn codex_models_to_discovered(models: &[CodexModelDescriptor]) -> Vec<DiscoveredProviderModel> {
    models
        .iter()
        .map(|entry| {
            let options = if entry.supported_efforts.is_empty() {
                None
            } else {
                let choices = entry
                    .supported_efforts
                    .iter()
                    .map(|effort| ModelOptionChoice {
                        value: effort.clone(),
                        label: format_thought_level_label(effort),
                        description: None,
                        is_default: Some(entry.default_effort.as_deref() == Some(effort.as_str())),
                    })
                    .collect();

                Some(vec![ModelOptionDescriptor::Select {
                    id: "thought_level".to_string(),
                    label: "Reasoning effort".to_string(),
                    description: None,
                    choices,
                }])
            };

            DiscoveredProviderModel {
                slug: entry.slug.clone(),
                name: entry.display_name.clone(),
                description: entry.description.clone(),
                is_default: entry.is_default.then_some(true),
                options,
            }
        })
        .collect()
}

/// Converts a DeepSeek Harness model catalog into normalized `DiscoveredProviderModel` entries.
pub fn dsh_catalog_to_discovered(catalog: &DshModelCatalog) -> Vec<DiscoveredProviderModel> {
    let mut models = Vec::new();

    let multi_group = catalog.groups.len() > 1;

    for group in &catalog.groups {
        for entry in &group.models {
            let slug = if multi_group && !group.id.is_empty() {
                format!("{}/{}", group.id, entry.id)
            } else {
                entry.id.clone()
            };

            let is_default =
                catalog.default.provider == group.id && catalog.default.model == entry.id;

            let options = if entry.efforts.is_empty() {
                None
            } else {
                let choices = entry
                    .efforts
                    .iter()
                    .map(|effort| ModelOptionChoice {
                        value: effort.id.clone(),
                        label: effort.name.clone(),
                        description: effort.description.clone(),
                        is_default: Some(
                            entry.default_effort.as_deref() == Some(effort.id.as_str()),
                        ),
                    })
                    .collect();

                Some(vec![ModelOptionDescriptor::Select {
                    id: "thought_level".to_string(),
                    label: "Reasoning effort".to_string(),
                    description: None,
                    choices,
                }])
            };

            models.push(DiscoveredProviderModel {
                slug,
                name: entry.name.clone(),
                description: entry.description.clone(),
                is_default: is_default.then_some(true),
                options,
            });
        }
    }

    models
}

/// Extracts `DiscoveredProviderModel` entries from live `ChatConfigOption` slots
/// (`id == "model"` and optional `id == "thought_level"`).
pub fn extract_discovered_models_from_config_options(
    config_options: &[ChatConfigOption],
) -> Vec<DiscoveredProviderModel> {
    let Some(model_opt) = config_options.iter().find(|opt| opt.id == "model") else {
        return Vec::new();
    };

    let thought_opt = config_options
        .iter()
        .find(|opt| opt.id == "thought_level")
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
                id: "thought_level".to_string(),
                label: opt.name.clone(),
                description: opt.description.clone(),
                choices,
            }])
        });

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

/// Returns `true` when the chat is actively running or starting a turn, during which
/// permission mode changes are blocked.
pub fn is_chat_phase_working(phase: ChatPhase) -> bool {
    phase.is_working()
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

fn is_bypass_mode_value(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();

    lower == CLAUDE_FULL_ACCESS_UI_MODE
        || lower == CODEX_FULL_ACCESS_UI_MODE
        || lower == DSH_BYPASS_MODE_ID
        || lower == "bypasspermissions"
        || lower == "yolo"
}

fn ensure_full_access_mode_choice(opt: &mut ChatConfigOption, provider_kind: ProviderKind) {
    if opt
        .options
        .iter()
        .any(|choice| is_bypass_mode_value(&choice.value))
    {
        return;
    }

    let (value, name, description) = if provider_kind == ProviderKind::Dsh {
        (
            DSH_BYPASS_MODE_ID.to_string(),
            "Full Access".to_string(),
            "Allow full filesystem and shell execution without approval prompts.".to_string(),
        )
    } else {
        (
            CLAUDE_FULL_ACCESS_UI_MODE.to_string(),
            "Full access".to_string(),
            "Auto-approve all tool permission requests without asking.".to_string(),
        )
    };

    opt.options.push(ConfigSelectOption {
        value,
        name,
        description: Some(description),
        is_custom: None,
        is_favorite: None,
    });
}

pub fn default_mode_option_for_provider(provider: &ProviderConfig) -> ChatConfigOption {
    match provider.kind() {
        ProviderKind::Claude => {
            let choices = vec![
                ConfigSelectOption {
                    value: "auto".to_string(),
                    name: "Auto".to_string(),
                    description: Some(
                        "Classifier approves safe actions and prompts when uncertain.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "default".to_string(),
                    name: "Ask".to_string(),
                    description: Some(
                        "Prompt for confirmation before sensitive tool actions.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "acceptEdits".to_string(),
                    name: "Accept edits".to_string(),
                    description: Some(
                        "Auto-approve file edits and prompt for other actions.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "plan".to_string(),
                    name: "Plan".to_string(),
                    description: Some(
                        "Read-only planning mode without editing files or running shell commands."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "dontAsk".to_string(),
                    name: "Don't ask".to_string(),
                    description: Some(
                        "Only execute pre-approved tools and deny everything else.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: CLAUDE_FULL_ACCESS_UI_MODE.to_string(),
                    name: "Full access".to_string(),
                    description: Some("Bypass all permission checks.".to_string()),
                    is_custom: None,
                    is_favorite: None,
                },
            ];

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "auto".to_string(),
                options: choices,
            }
        }
        ProviderKind::Codex => {
            let choices: Vec<ConfigSelectOption> = CODEX_MODE_PRESETS
                .iter()
                .map(|preset| ConfigSelectOption {
                    value: preset.id.to_string(),
                    name: preset.name.to_string(),
                    description: Some(preset.description.to_string()),
                    is_custom: None,
                    is_favorite: None,
                })
                .collect();

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "auto".to_string(),
                options: choices,
            }
        }
        ProviderKind::Dsh => {
            let choices = vec![
                ConfigSelectOption {
                    value: DSH_DEFAULT_MODE_ID.to_string(),
                    name: "Workspace Write".to_string(),
                    description: Some(
                        "Read anywhere in workspace, write within workspace, ask before escalation."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "read-only".to_string(),
                    name: "Read Only".to_string(),
                    description: Some(
                        "Read files and inspect workspace without writing or running mutating commands."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: DSH_BYPASS_MODE_ID.to_string(),
                    name: "Full Access".to_string(),
                    description: Some(
                        "Allow full filesystem and shell execution without approval prompts."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: DSH_PLAN_MODE_ID.to_string(),
                    name: "Plan".to_string(),
                    description: Some(
                        "Research and draft an implementation plan before making changes."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
            ];

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: DSH_DEFAULT_MODE_ID.to_string(),
                options: choices,
            }
        }
        ProviderKind::Antigravity => {
            let choices = vec![
                ConfigSelectOption {
                    value: "auto".to_string(),
                    name: "Auto".to_string(),
                    description: Some(
                        "Approve edits and safe commands; ask before irreversible actions."
                            .to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "default".to_string(),
                    name: "Default".to_string(),
                    description: Some(
                        "Ask before edits and commands, per your permission settings.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "accept-edits".to_string(),
                    name: "Accept edits".to_string(),
                    description: Some(
                        "Approve file edits in the workspace without asking.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "plan".to_string(),
                    name: "Plan".to_string(),
                    description: Some("Plan carefully before executing a task.".to_string()),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: CLAUDE_FULL_ACCESS_UI_MODE.to_string(),
                    name: "Full access".to_string(),
                    description: Some(
                        "Auto-approve all tool permission requests without asking.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
            ];

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "auto".to_string(),
                options: choices,
            }
        }
        ProviderKind::Acp => {
            let choices = vec![
                ConfigSelectOption {
                    value: "default".to_string(),
                    name: "Default".to_string(),
                    description: Some("Standard agent permission mode.".to_string()),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: "plan".to_string(),
                    name: "Plan".to_string(),
                    description: Some("Plan changes before modifying files.".to_string()),
                    is_custom: None,
                    is_favorite: None,
                },
                ConfigSelectOption {
                    value: CLAUDE_FULL_ACCESS_UI_MODE.to_string(),
                    name: "Full access".to_string(),
                    description: Some(
                        "Auto-approve all tool permission requests without asking.".to_string(),
                    ),
                    is_custom: None,
                    is_favorite: None,
                },
            ];

            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: "default".to_string(),
                options: choices,
            }
        }
    }
}

/// Normalizes legacy provider-specific mode identifiers (for example Antigravity's old `"ask"`
/// placeholder into its real `"default"` ACP mode).
pub fn normalize_provider_mode_id(provider_kind: ProviderKind, raw_mode: &str) -> Option<String> {
    let trimmed = raw_mode.trim();

    if trimmed.is_empty() {
        return None;
    }

    if provider_kind == ProviderKind::Antigravity && trimmed.eq_ignore_ascii_case("ask") {
        return Some("default".to_string());
    }

    Some(trimmed.to_string())
}

/// Resolves the effective default permission mode for a provider.
/// Uses the configured `default_mode` when set; otherwise returns `"auto"` for
/// providers whose built-in default permission mode is `"auto"` (Claude, Codex, Antigravity),
/// and `None` for providers whose unset state defers to the harness default (DeepSeek, ACP).
pub fn resolve_provider_default_mode(provider: &ProviderConfig) -> Option<String> {
    let provider_kind = provider.kind();

    if let Some(configured) = provider
        .models
        .as_ref()
        .and_then(|s| s.default_mode.as_deref())
        .and_then(|raw| normalize_provider_mode_id(provider_kind, raw))
    {
        return Some(configured);
    }

    match provider_kind {
        ProviderKind::Claude | ProviderKind::Codex | ProviderKind::Antigravity => {
            Some("auto".to_string())
        }
        ProviderKind::Dsh | ProviderKind::Acp => None,
    }
}

/// Resolves a persisted `last_model_id` against a list of available model choices.
/// Handles Antigravity imported slugs that include a trailing effort suffix (such as
/// `"gemini-4-neon-xhigh"` matching `"gemini-4-neon"`).
pub fn resolve_saved_model_choice<'a>(
    provider_kind: ProviderKind,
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

    if provider_kind == ProviderKind::Antigravity {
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

fn is_thought_opt(opt: &ChatConfigOption) -> bool {
    is_thought_level_option(opt)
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
    let clean_slug = model_slug.trim();

    if clean_slug.is_empty() {
        return None;
    }

    let spec = provider_settings.and_then(|s| s.thought_level_spec(clean_slug));

    let discovered_thought = discovered_models
        .iter()
        .find(|entry| entry.slug == clean_slug)
        .and_then(|entry| entry.options.as_deref())
        .and_then(|opts| {
            opts.iter().find_map(|desc| match desc {
                ModelOptionDescriptor::Select {
                    id,
                    label,
                    description,
                    choices,
                } if is_thought_level_option_id(id) && !choices.is_empty() => {
                    Some((id, label, description, choices))
                }
                _ => None,
            })
        });

    let option_id = native_option
        .map(|opt| opt.id.clone())
        .or_else(|| discovered_thought.map(|(id, _, _, _)| id.clone()))
        .unwrap_or_else(|| "thought_level".to_string());

    let option_name = native_option
        .map(|opt| opt.name.clone())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            discovered_thought
                .map(|(_, label, _, _)| label.clone())
                .filter(|label| !label.trim().is_empty())
        })
        .unwrap_or_else(|| "Effort".to_string());

    let option_description = native_option
        .and_then(|opt| opt.description.clone())
        .or_else(|| discovered_thought.and_then(|(_, _, desc, _)| desc.clone()));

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

                    built.push(ConfigSelectOption {
                        value: trimmed.to_string(),
                        name: level.display_label(),
                        description: level.display_description(),
                        is_custom: None,
                        is_favorite: None,
                    });
                }

                if built.is_empty() {
                    return None;
                }

                (built, None)
            }
            Some(ModelThoughtLevelsPolicy::Inherit) | None => {
                if let Some(native) = native_option
                    && !native.options.is_empty()
                {
                    let native_current = (!native.current_value.trim().is_empty())
                        .then(|| native.current_value.clone());

                    (native.options.clone(), native_current)
                } else if let Some((_, _, _, choices)) = discovered_thought {
                    let mapped: Vec<ConfigSelectOption> = choices
                        .iter()
                        .map(|choice| ConfigSelectOption {
                            value: choice.value.clone(),
                            name: choice.label.clone(),
                            description: choice.description.clone(),
                            is_custom: None,
                            is_favorite: None,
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

    let per_model_default = spec.and_then(|s| s.default_level.as_deref());
    let provider_default = provider_settings.and_then(|s| s.default_thought_level.as_deref());

    let native_current = native_option
        .map(|opt| opt.current_value.as_str())
        .map(str::trim)
        .filter(|val| !val.is_empty());

    let current_value = [
        preferred_value,
        per_model_default,
        provider_default,
        native_current,
        fallback_model_default.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|candidate| !candidate.is_empty())
    .find(|candidate| {
        select_choices
            .iter()
            .any(|choice| choice.value == *candidate)
    })
    .map(str::to_string)
    .or_else(|| select_choices.first().map(|choice| choice.value.clone()))
    .unwrap_or_default();

    Some(ChatConfigOption {
        id: option_id,
        name: option_name,
        category: Some("thought_level".to_string()),
        description: option_description,
        option_type: ChatConfigOptionType::Select,
        current_value,
        options: select_choices,
    })
}

fn curate_model_choices(
    base_choices: &[ConfigSelectOption],
    current_value: &str,
    settings: Option<&ProviderModelSettings>,
) -> Vec<ConfigSelectOption> {
    let favorites: HashSet<&str> = settings
        .map(|s| s.favorite_models.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let hidden: HashSet<&str> = settings
        .map(|s| s.hidden_models.iter().map(String::as_str).collect())
        .unwrap_or_default();

    let mut by_slug: HashMap<String, ConfigSelectOption> = HashMap::new();
    let mut natural_order: Vec<String> = Vec::new();

    for entry in base_choices {
        if !by_slug.contains_key(&entry.value) {
            natural_order.push(entry.value.clone());
        }

        by_slug.insert(
            entry.value.clone(),
            ConfigSelectOption {
                value: entry.value.clone(),
                name: entry.name.clone(),
                description: entry.description.clone(),
                is_custom: entry.is_custom,
                is_favorite: favorites.contains(entry.value.as_str()).then_some(true),
            },
        );
    }

    if let Some(s) = settings {
        for custom in &s.custom_models {
            let trimmed_slug = custom.slug.trim();

            if trimmed_slug.is_empty() {
                continue;
            }

            let existed = by_slug.contains_key(trimmed_slug);

            if !existed {
                natural_order.push(trimmed_slug.to_string());
            }

            let fallback_desc = by_slug
                .get(trimmed_slug)
                .and_then(|existing| existing.description.clone());

            let display_name = custom
                .name
                .as_deref()
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| trimmed_slug.to_string());

            by_slug.insert(
                trimmed_slug.to_string(),
                ConfigSelectOption {
                    value: trimmed_slug.to_string(),
                    name: display_name,
                    description: fallback_desc,
                    is_custom: (!existed).then_some(true),
                    is_favorite: favorites.contains(trimmed_slug).then_some(true),
                },
            );
        }
    }

    let mut ordered_slugs: Vec<String> = Vec::with_capacity(by_slug.len());
    let mut seen: HashSet<String> = HashSet::new();

    if let Some(s) = settings {
        for slug in &s.model_order {
            if by_slug.contains_key(slug) && seen.insert(slug.clone()) {
                ordered_slugs.push(slug.clone());
            }
        }
    }

    for slug in natural_order {
        if by_slug.contains_key(&slug) && seen.insert(slug.clone()) {
            ordered_slugs.push(slug);
        }
    }

    let mut fav_rows = Vec::new();
    let mut regular_rows = Vec::new();

    for slug in ordered_slugs {
        if hidden.contains(slug.as_str()) && slug != current_value {
            continue;
        }

        if let Some(choice) = by_slug.remove(&slug) {
            if choice.is_favorite == Some(true) {
                fav_rows.push(choice);
            } else {
                regular_rows.push(choice);
            }
        }
    }

    fav_rows.extend(regular_rows);

    fav_rows
}

/// Applies provider settings curation (ensuring Full access mode availability, custom models,
/// model order, favorites, hidden models, and per-model thinking intensity policy) onto a set
/// of composer `ChatConfigOption` slots.
pub fn apply_provider_model_curation(
    options: Vec<ChatConfigOption>,
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
) -> Vec<ChatConfigOption> {
    let provider_kind = provider.kind();
    let settings = provider.models.as_ref();

    let mut active_model_slug: Option<String> = None;

    let mut curated_options: Vec<ChatConfigOption> = options
        .into_iter()
        .map(|mut opt| {
            if is_mode_opt(&opt) {
                ensure_full_access_mode_choice(&mut opt, provider_kind);
            } else if is_model_opt(&opt) {
                let curated = curate_model_choices(&opt.options, &opt.current_value, settings);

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
        let existing_idx = curated_options.iter().position(is_thought_opt);
        let native_thought = existing_idx.map(|idx| curated_options[idx].clone());

        let native_current = native_thought
            .as_ref()
            .map(|opt| opt.current_value.as_str())
            .filter(|val| !val.trim().is_empty());

        let resolved = resolve_effective_thought_option(
            model_slug,
            native_thought.as_ref(),
            discovered_models,
            settings,
            native_current,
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
    let provider_kind = provider.kind();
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
        discovered_models
            .iter()
            .map(|entry| ConfigSelectOption {
                value: entry.slug.clone(),
                name: if entry.name.trim().is_empty() {
                    entry.slug.clone()
                } else {
                    entry.name.clone()
                },
                description: entry.description.clone(),
                is_custom: None,
                is_favorite: None,
            })
            .collect()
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
        ChatConfigOption {
            id: "model".to_string(),
            name: "Model".to_string(),
            category: Some("model".to_string()),
            description: None,
            option_type: ChatConfigOptionType::Select,
            current_value: resolved_model_slug.clone(),
            options: curated_models,
        },
    ];

    if !resolved_model_slug.is_empty() {
        let template_thought =
            template_options.and_then(|opts| opts.iter().find(|opt| is_thought_opt(opt)));

        if let Some(thought_opt) = resolve_effective_thought_option(
            &resolved_model_slug,
            template_thought,
            discovered_models,
            settings,
            saved_thought_level,
        ) {
            options.push(thought_opt);
        }
    }

    if let Some(template) = template_options {
        for extra in template {
            if !is_mode_opt(extra) && !is_model_opt(extra) && !is_thought_opt(extra) {
                options.push(extra.clone());
            }
        }
    }

    options
}

/// Overlays queued pre-start user selections (`PendingChatOptions`) onto composer `ChatConfigOption`
/// slots so UI feedback is immediate while actual driver dispatch waits until provider startup.
/// When a pre-start model switch occurs without an explicit queued effort, `sticky_memory` supplies
/// the last manually selected effort for `(provider.id, next_model)`.
pub fn apply_pending_option_overlay(
    options: &[ChatConfigOption],
    pending: &PendingChatOptions,
    provider: &ProviderConfig,
    discovered_models: &[DiscoveredProviderModel],
    sticky_memory: Option<&ModelThoughtLevelMemory>,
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
        } else if is_thought_level_option_id(&config_id) {
            if let Some(ref next_model) = model_changed_to.take() {
                refresh_thought_option_for_model(
                    &mut working,
                    next_model,
                    provider,
                    discovered_models,
                    Some(value.as_str()),
                );
            } else if let Some(thought_opt) = working.iter_mut().find(|opt| is_thought_opt(opt))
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
        let sticky = sticky_memory.and_then(|mem| mem.peek(&provider.id, &next_model));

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
    let existing_idx = options.iter().position(is_thought_opt);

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
