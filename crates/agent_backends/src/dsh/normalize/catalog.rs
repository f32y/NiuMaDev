//! DSH model, permission, and plan catalog parsing and chat config option builders.

use std::collections::HashSet;

use nmd_agent_core::drivers::is_elevated_permission_mode;
use nmd_agent_core::normalize_common::{
    NormalizedModelEntry, StandardConfigSpec, build_standard_config_options,
    discovered_models_from_normalized,
};
use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::DiscoveredProviderModel;
use serde_json::Value;

use super::{
    DSH_BYPASS_MODE_ID, DSH_CUSTOM_MODE_ID, DSH_DEFAULT_MODE_ID, DSH_DEFAULT_PROVIDER_ID,
    DSH_PLAN_MODE_ID,
};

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
    if snapshot.plan.active != snapshot.plan.pending {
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

pub(crate) fn dsh_catalog_to_normalized(
    catalog: &DshModelCatalog,
    for_discovery: bool,
) -> Vec<NormalizedModelEntry> {
    let mut models = Vec::new();
    let multi_group = catalog.groups.len() > 1;

    for group in &catalog.groups {
        for model in &group.models {
            let (slug, display_name, is_default) = if for_discovery {
                let slug = if multi_group && !group.id.is_empty() {
                    format!("{}/{}", group.id, model.id)
                } else {
                    model.id.clone()
                };

                let is_default =
                    catalog.default.provider == group.id && catalog.default.model == model.id;
                (slug, model.name.clone(), is_default)
            } else {
                let slug = encode_dsh_model_slug(&group.id, &model.id);

                let display_name = if multi_group {
                    format!("{} / {}", group.name, model.name)
                } else {
                    model.name.clone()
                };

                (slug, display_name, false)
            };

            let efforts = model
                .efforts
                .iter()
                .map(|effort| {
                    ConfigSelectOption::new(effort.id.clone(), effort.name.clone())
                        .with_optional_description(effort.description.clone())
                })
                .collect();

            models.push(NormalizedModelEntry {
                slug,
                display_name,
                description: model.description.clone(),
                is_default,
                efforts,
                default_effort: model.default_effort.clone(),
            });
        }
    }

    models
}

/// Converts a DeepSeek Harness model catalog into normalized `DiscoveredProviderModel` entries.
pub fn dsh_catalog_to_discovered(catalog: &DshModelCatalog) -> Vec<DiscoveredProviderModel> {
    let normalized = dsh_catalog_to_normalized(catalog, true);
    discovered_models_from_normalized(&normalized, "Reasoning effort", true)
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

        let (label, description) = resolve_dsh_preset_presentation(
            &preset.value,
            Some(&preset.name),
            preset.description.as_deref(),
        );

        mode_choices.push(
            ConfigSelectOption::new(preset.value.clone(), label.clone())
                .with_optional_description(description)
                .with_elevated_permission(is_elevated_permission_mode(&preset.value, Some(&label))),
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
        let (label, description) = resolve_dsh_preset_presentation(&current_mode, None, None);

        mode_choices.insert(
            0,
            ConfigSelectOption::new(current_mode.clone(), label.clone())
                .with_optional_description(description)
                .with_elevated_permission(is_elevated_permission_mode(&current_mode, Some(&label))),
        );
    }

    let default_slug = snapshot
        .catalog
        .as_ref()
        .map(|cat| encode_dsh_model_slug(&cat.default.provider, &cat.default.model));

    let current_model = snapshot.catalog.as_ref().and_then(|_| {
        snapshot
            .current_model_slug
            .as_deref()
            .or(default_slug.as_deref())
    });

    let models = snapshot
        .catalog
        .as_ref()
        .map(|cat| dsh_catalog_to_normalized(cat, false))
        .unwrap_or_default();

    build_standard_config_options(StandardConfigSpec {
        current_mode,
        mode_choices,
        models,
        current_model,
        allow_custom_current_model: false,
        effort_display_name: "Reasoning",
        current_effort: snapshot.current_effort.as_deref(),
        fallback_efforts_to_default_model: false,
    })
}

fn known_dsh_permission_preset(value: &str) -> Option<(&'static str, &'static str)> {
    match value {
        "read-only" => Some((
            "Read Only",
            "Read files and inspect workspace without writing or running mutating commands.",
        )),
        DSH_DEFAULT_MODE_ID => Some((
            "Workspace Write",
            "Read anywhere in workspace, write within workspace, ask before escalation.",
        )),
        DSH_BYPASS_MODE_ID => Some((
            "Full Access",
            "Allow full filesystem and shell execution without approval prompts.",
        )),
        "auto" => Some((
            "Auto Review",
            "Run without a sandbox; review each tool call with the model before execution.",
        )),
        DSH_CUSTOM_MODE_ID => Some((
            "Custom",
            "Current sandbox and approval settings do not match a preset.",
        )),
        _ => None,
    }
}

fn format_kebab_preset_name(raw: &str) -> String {
    let is_kebab = !raw.is_empty()
        && raw.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        });

    if !is_kebab {
        return raw.to_string();
    }

    raw.split('-')
        .map(|segment| {
            let mut chars = segment.chars();

            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn resolve_dsh_preset_presentation(
    value: &str,
    raw_name: Option<&str>,
    raw_description: Option<&str>,
) -> (String, Option<String>) {
    let trimmed_name = raw_name.map(str::trim).filter(|v| !v.is_empty());
    let trimmed_desc = raw_description.map(str::trim).filter(|v| !v.is_empty());

    if let Some((default_label, default_desc)) = known_dsh_permission_preset(value) {
        let label = match trimmed_name {
            None => default_label.to_string(),
            Some(name) if name == value => default_label.to_string(),
            Some(name) => format_kebab_preset_name(name),
        };

        let description = trimmed_desc
            .map(str::to_string)
            .or_else(|| Some(default_desc.to_string()));

        return (label, description);
    }

    let label = format_kebab_preset_name(trimmed_name.unwrap_or(value));
    (label, trimmed_desc.map(str::to_string))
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

            let raw_name = obj.get("name").and_then(Value::as_str);
            let raw_desc = obj.get("description").and_then(Value::as_str);

            let (name, description) = resolve_dsh_preset_presentation(value, raw_name, raw_desc);

            Some(DshPresetOption {
                value: value.to_string(),
                name,
                description,
            })
        })
        .collect()
}

pub(super) fn default_permission_presets() -> Vec<DshPresetOption> {
    [DSH_DEFAULT_MODE_ID, "read-only", DSH_BYPASS_MODE_ID]
        .into_iter()
        .map(|value| {
            let (name, description) = resolve_dsh_preset_presentation(value, None, None);
            DshPresetOption {
                value: value.to_string(),
                name,
                description,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn raw_dsh_permission_catalog_maps_friendly_labels_descriptions_and_risk_flags() {
        let catalog = parse_dsh_permission_catalog(&json!({
            "defaultPreset": "workspace-write",
            "options": [
                { "value": "read-only", "name": "read-only" },
                { "value": "workspace-write", "name": "workspace-write" },
                { "value": "danger-full-access", "name": "danger-full-access" },
                { "value": "auto", "name": "auto" },
                { "value": "team-review", "name": "team-review" },
                {
                    "value": "custom-org",
                    "name": "Org Policy",
                    "description": "Custom org description."
                }
            ]
        }))
        .expect("parsed permission catalog");

        let snapshot = DshConfigSnapshot {
            catalog: None,
            permission_catalog: Some(catalog),
            permissions: None,
            plan: DshPlanProjection::default(),
            fallback_mode_id: DSH_DEFAULT_MODE_ID.to_string(),
            current_model_slug: None,
            current_effort: None,
            allow_bypass_permissions: true,
        };

        let options = build_dsh_config_options(&snapshot);
        let mode_opt = options
            .iter()
            .find(|opt| opt.id == "mode")
            .expect("mode opt");
        assert_eq!(mode_opt.current_value, "workspace-write");

        let find = |value: &str| {
            mode_opt
                .options
                .iter()
                .find(|c| c.value == value)
                .unwrap_or_else(|| panic!("missing choice {value}"))
        };
        assert_eq!(find("read-only").name, "Read Only");
        assert!(find("read-only").description.is_some());
        assert!(!find("read-only").is_elevated_permission);

        assert_eq!(find("workspace-write").name, "Workspace Write");
        assert!(find("workspace-write").description.is_some());
        assert!(!find("workspace-write").is_elevated_permission);

        assert_eq!(find("danger-full-access").name, "Full Access");
        assert!(find("danger-full-access").description.is_some());
        assert!(find("danger-full-access").is_elevated_permission);

        assert_eq!(find("auto").name, "Auto Review");
        assert!(find("auto").description.is_some());
        assert!(!find("auto").is_elevated_permission);

        assert_eq!(find("team-review").name, "Team Review");
        assert_eq!(find("team-review").description, None);
        assert!(!find("team-review").is_elevated_permission);

        assert_eq!(find("custom-org").name, "Org Policy");
        assert_eq!(
            find("custom-org").description.as_deref(),
            Some("Custom org description.")
        );

        assert_eq!(find("plan").name, "Plan");
        assert!(find("plan").description.is_some());
    }

    #[test]
    fn resolve_effective_mode_handles_plan_entering_and_exiting_states() {
        let make = |active: bool, pending: bool| DshConfigSnapshot {
            catalog: None,
            permission_catalog: None,
            permissions: Some(DshPermissionSelect {
                current_value: "workspace-write".to_string(),
                options: Vec::new(),
            }),
            plan: DshPlanProjection { active, pending },
            fallback_mode_id: DSH_DEFAULT_MODE_ID.to_string(),
            current_model_slug: None,
            current_effort: None,
            allow_bypass_permissions: true,
        };

        assert_eq!(
            resolve_effective_dsh_mode_id(&make(false, false)),
            "workspace-write"
        );
        assert_eq!(resolve_effective_dsh_mode_id(&make(false, true)), "plan");
        assert_eq!(resolve_effective_dsh_mode_id(&make(true, false)), "plan");
        assert_eq!(
            resolve_effective_dsh_mode_id(&make(true, true)),
            "workspace-write"
        );
    }
}
