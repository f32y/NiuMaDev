//! DSH model, permission, and plan catalog parsing and chat config option builders.

use std::collections::HashSet;

use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use serde_json::Value;

use super::{
    DSH_BYPASS_MODE_ID, DSH_CUSTOM_MODE_ID, DSH_DEFAULT_MODE_ID, DSH_DEFAULT_PROVIDER_ID,
    DSH_PLAN_MODE_ID,
};
use crate::drivers::is_elevated_permission_mode;
use crate::normalize_common::build_effort_config_option;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshReasoningEffort {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshModelEntry {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub efforts: Vec<DshReasoningEffort>,
    pub default_effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshModelGroup {
    pub id: String,
    pub name: String,
    pub models: Vec<DshModelEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshModelSelection {
    pub provider: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshModelCatalog {
    pub default: DshModelSelection,
    pub groups: Vec<DshModelGroup>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshPresetOption {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshPermissionCatalog {
    pub options: Vec<DshPresetOption>,
    pub default_preset: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshPermissionSelect {
    pub current_value: String,
    pub options: Vec<DshPresetOption>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DshPlanProjection {
    pub active: bool,
    pub pending: bool,
}

#[derive(Clone, Debug)]
pub struct DshConfigSnapshot {
    pub catalog: Option<DshModelCatalog>,
    pub permission_catalog: Option<DshPermissionCatalog>,
    pub permissions: Option<DshPermissionSelect>,
    pub plan: DshPlanProjection,
    pub fallback_mode_id: String,
    pub current_model_slug: Option<String>,
    pub current_effort: Option<String>,
    pub allow_bypass_permissions: bool,
}

pub fn encode_dsh_model_slug(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

pub fn decode_dsh_model_slug(slug: &str, fallback_provider: &str) -> (String, String) {
    let trimmed = slug.trim();

    if let Some((provider, model)) = trimmed.split_once('/')
        && !provider.is_empty()
        && !model.is_empty()
    {
        return (provider.to_string(), model.to_string());
    }

    (fallback_provider.to_string(), trimmed.to_string())
}

pub fn parse_dsh_model_catalog(raw: &Value) -> Option<DshModelCatalog> {
    let obj = raw.as_object()?;
    let default_obj = obj.get("default").and_then(Value::as_object)?;

    let default_provider = default_obj
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(DSH_DEFAULT_PROVIDER_ID)
        .to_string();

    let default_model = default_obj
        .get("model")
        .and_then(Value::as_str)?
        .trim()
        .to_string();

    if default_model.is_empty() {
        return None;
    }

    let default_effort = default_obj
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let mut groups = Vec::new();

    if let Some(raw_groups) = obj.get("groups").and_then(Value::as_array) {
        for group_val in raw_groups {
            let Some(group_obj) = group_val.as_object() else {
                continue;
            };

            let Some(group_id) = group_obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            else {
                continue;
            };

            let group_name = group_obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .unwrap_or(group_id)
                .to_string();

            let mut models = Vec::new();

            if let Some(raw_models) = group_obj.get("models").and_then(Value::as_array) {
                for model_val in raw_models {
                    let Some(m_obj) = model_val.as_object() else {
                        continue;
                    };

                    let Some(model_id) = m_obj
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                    else {
                        continue;
                    };

                    let name = m_obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .unwrap_or(model_id)
                        .to_string();

                    let description = m_obj
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string);

                    let reasoning = m_obj.get("reasoning").and_then(Value::as_object);

                    let efforts = reasoning
                        .and_then(|r| r.get("efforts"))
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|e| {
                                    let eo = e.as_object()?;
                                    let id = eo.get("id")?.as_str()?.trim();

                                    if id.is_empty() {
                                        return None;
                                    }

                                    let label = eo
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|v| !v.is_empty())
                                        .unwrap_or(id)
                                        .to_string();

                                    let desc = eo
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|v| !v.is_empty())
                                        .map(str::to_string);

                                    Some(DshReasoningEffort {
                                        id: id.to_string(),
                                        name: label,
                                        description: desc,
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();

                    let model_default_effort = reasoning
                        .and_then(|r| r.get("defaultEffort"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string);

                    models.push(DshModelEntry {
                        id: model_id.to_string(),
                        name,
                        description,
                        efforts,
                        default_effort: model_default_effort,
                    });
                }
            }

            groups.push(DshModelGroup {
                id: group_id.to_string(),
                name: group_name,
                models,
            });
        }
    }

    Some(DshModelCatalog {
        default: DshModelSelection {
            provider: default_provider,
            model: default_model,
            reasoning_effort: default_effort,
        },
        groups,
    })
}

pub fn parse_dsh_permission_catalog(raw: &Value) -> Option<DshPermissionCatalog> {
    let obj = raw.as_object()?;
    let raw_options = obj.get("options")?.as_array()?;
    let options = parse_preset_options(raw_options);

    if options.is_empty() {
        return None;
    }

    let default_preset = obj
        .get("defaultPreset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .unwrap_or(DSH_DEFAULT_MODE_ID)
        .to_string();

    Some(DshPermissionCatalog {
        options,
        default_preset,
    })
}

pub fn parse_dsh_permission_select(raw: &Value) -> Option<DshPermissionSelect> {
    let obj = raw.as_object()?;

    let current_value = obj
        .get("currentValue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())?
        .to_string();

    let options = obj
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| parse_preset_options(arr))
        .unwrap_or_default();

    Some(DshPermissionSelect {
        current_value,
        options,
    })
}

pub fn parse_dsh_plan_projection(raw: &Value) -> Option<DshPlanProjection> {
    let obj = raw.as_object()?;

    Some(DshPlanProjection {
        active: obj.get("active").and_then(Value::as_bool).unwrap_or(false),
        pending: obj.get("pending").and_then(Value::as_bool).unwrap_or(false),
    })
}

pub fn parse_dsh_model_selection(raw: &Value) -> Option<DshModelSelection> {
    let obj = raw.as_object()?;

    let active = obj
        .get("next")
        .and_then(Value::as_object)
        .or_else(|| obj.get("lastUsed").and_then(Value::as_object))
        .unwrap_or(obj);

    let provider = active
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())?;

    let model = active
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())?;

    let reasoning_effort = active
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);

    Some(DshModelSelection {
        provider: provider.to_string(),
        model: model.to_string(),
        reasoning_effort,
    })
}

pub fn resolve_effective_dsh_mode_id(snapshot: &DshConfigSnapshot) -> String {
    if snapshot.plan.active || snapshot.plan.pending {
        return DSH_PLAN_MODE_ID.to_string();
    }

    let candidate = snapshot
        .permissions
        .as_ref()
        .map(|p| p.current_value.as_str())
        .filter(|val| !val.is_empty())
        .unwrap_or(&snapshot.fallback_mode_id);

    if !snapshot.allow_bypass_permissions && candidate == DSH_BYPASS_MODE_ID {
        return DSH_DEFAULT_MODE_ID.to_string();
    }

    candidate.to_string()
}

pub fn build_dsh_config_options(snapshot: &DshConfigSnapshot) -> Vec<ChatConfigOption> {
    let fallback_presets = default_permission_presets();

    let source_presets: &[DshPresetOption] = if let Some(ref cat) = snapshot.permission_catalog
        && !cat.options.is_empty()
    {
        &cat.options
    } else if let Some(ref perms) = snapshot.permissions
        && !perms.options.is_empty()
    {
        &perms.options
    } else {
        &fallback_presets
    };

    let mut mode_choices = Vec::new();
    let mut seen_modes = HashSet::new();

    for preset in source_presets {
        if preset.value.is_empty()
            || preset.value == DSH_PLAN_MODE_ID
            || !seen_modes.insert(preset.value.clone())
        {
            continue;
        }

        if !snapshot.allow_bypass_permissions && preset.value == DSH_BYPASS_MODE_ID {
            continue;
        }

        mode_choices.push(
            ConfigSelectOption::new(preset.value.clone(), preset.name.clone())
                .with_optional_description(preset.description.clone())
                .with_elevated_permission(is_elevated_permission_mode(
                    &preset.value,
                    Some(&preset.name),
                )),
        );
    }

    mode_choices.push(
        ConfigSelectOption::new(DSH_PLAN_MODE_ID, "Plan")
            .with_description("Research and draft an implementation plan before making changes."),
    );

    let current_mode = resolve_effective_dsh_mode_id(snapshot);

    if !mode_choices
        .iter()
        .any(|choice| choice.value == current_mode)
    {
        let label = if current_mode == DSH_CUSTOM_MODE_ID {
            "Custom".to_string()
        } else {
            current_mode.clone()
        };

        mode_choices.insert(0, ConfigSelectOption::new(current_mode.clone(), label));
    }

    let mut options = vec![ChatConfigOption::select(
        "mode",
        "Mode",
        current_mode,
        mode_choices,
    )];

    if let Some(ref catalog) = snapshot.catalog {
        let multi_group = catalog.groups.len() > 1;

        let mut model_choices = Vec::new();
        let mut matched_entry: Option<&DshModelEntry> = None;

        let default_slug = encode_dsh_model_slug(&catalog.default.provider, &catalog.default.model);

        let active_slug = snapshot
            .current_model_slug
            .as_deref()
            .unwrap_or(&default_slug);

        for group in &catalog.groups {
            for model in &group.models {
                let slug = encode_dsh_model_slug(&group.id, &model.id);

                let display_name = if multi_group {
                    format!("{} / {}", group.name, model.name)
                } else {
                    model.name.clone()
                };

                if slug == active_slug {
                    matched_entry = Some(model);
                }

                model_choices.push(
                    ConfigSelectOption::new(slug, display_name)
                        .with_optional_description(model.description.clone()),
                );
            }
        }

        if !model_choices.is_empty() {
            let current_model = if model_choices
                .iter()
                .any(|choice| choice.value == active_slug)
            {
                active_slug.to_string()
            } else {
                model_choices[0].value.clone()
            };

            options.push(ChatConfigOption::select(
                "model",
                "Model",
                current_model,
                model_choices,
            ));

            if let Some(model) = matched_entry {
                let effort_choices: Vec<ConfigSelectOption> = model
                    .efforts
                    .iter()
                    .map(|effort| {
                        ConfigSelectOption::new(effort.id.clone(), effort.name.clone())
                            .with_optional_description(effort.description.clone())
                    })
                    .collect();

                if let Some(effort_opt) = build_effort_config_option(
                    "Reasoning",
                    effort_choices,
                    snapshot.current_effort.as_deref(),
                    model.default_effort.clone(),
                ) {
                    options.push(effort_opt);
                }
            }
        }
    }

    options
}

pub(super) fn parse_preset_options(raw_options: &[Value]) -> Vec<DshPresetOption> {
    raw_options
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let value = obj.get("value")?.as_str()?.trim();

            if value.is_empty() {
                return None;
            }

            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or(value)
                .to_string();

            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);

            Some(DshPresetOption {
                value: value.to_string(),
                name,
                description,
            })
        })
        .collect()
}

pub(super) fn default_permission_presets() -> Vec<DshPresetOption> {
    vec![
        DshPresetOption {
            value: DSH_DEFAULT_MODE_ID.to_string(),
            name: "Workspace Write".to_string(),
            description: Some(
                "Read anywhere in workspace, write within workspace, ask before escalation."
                    .to_string(),
            ),
        },
        DshPresetOption {
            value: "read-only".to_string(),
            name: "Read Only".to_string(),
            description: Some(
                "Read files and inspect workspace without writing or running mutating commands."
                    .to_string(),
            ),
        },
        DshPresetOption {
            value: DSH_BYPASS_MODE_ID.to_string(),
            name: "Full Access".to_string(),
            description: Some(
                "Allow full filesystem and shell execution without approval prompts.".to_string(),
            ),
        },
    ]
}
