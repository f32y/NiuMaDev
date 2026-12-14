//! Codex mode presets, sandbox policies, model discovery parsing, and config option builders.

use nmd_protocol::chat::{ChatConfigOption, ConfigSelectOption};
use nmd_protocol::provider::{format_thought_level_label, thought_level_description};
use serde_json::{Value, json};

use super::CODEX_FULL_ACCESS_UI_MODE;
use crate::normalize_common::build_effort_config_option;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodexModePreset {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub approval_policy: &'static str,
    pub approvals_reviewer: &'static str,
    pub sandbox_mode: &'static str,
    pub collaboration_mode: &'static str,
}

pub const CODEX_MODE_PRESETS: &[CodexModePreset] = &[
    CodexModePreset {
        id: "auto",
        name: "Auto",
        description: "Workspace-write sandbox with automatic approval review for safe actions.",
        approval_policy: "on-request",
        approvals_reviewer: "auto_review",
        sandbox_mode: "workspace-write",
        collaboration_mode: "default",
    },
    CodexModePreset {
        id: "ask",
        name: "Ask",
        description: "Workspace-write sandbox that asks you before escalated actions.",
        approval_policy: "on-request",
        approvals_reviewer: "user",
        sandbox_mode: "workspace-write",
        collaboration_mode: "default",
    },
    CodexModePreset {
        id: "read-only",
        name: "Read-only",
        description: "Read-only sandbox without file edits or unrestricted shell writes.",
        approval_policy: "on-request",
        approvals_reviewer: "user",
        sandbox_mode: "read-only",
        collaboration_mode: "default",
    },
    CodexModePreset {
        id: "plan",
        name: "Plan",
        description: "Collaborative planning mode to design changes before execution.",
        approval_policy: "on-request",
        approvals_reviewer: "auto_review",
        sandbox_mode: "workspace-write",
        collaboration_mode: "plan",
    },
    CodexModePreset {
        id: CODEX_FULL_ACCESS_UI_MODE,
        name: "Full access",
        description: "Bypass sandbox and approval prompts.",
        approval_policy: "never",
        approvals_reviewer: "user",
        sandbox_mode: "danger-full-access",
        collaboration_mode: "default",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexModelDescriptor {
    pub slug: String,
    pub display_name: String,
    pub description: Option<String>,
    pub supported_efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub is_default: bool,
}

#[derive(Clone, Debug)]
pub struct CodexConfigSnapshot {
    pub mode_id: String,
    pub models: Vec<CodexModelDescriptor>,
    pub current_model: Option<String>,
    pub current_effort: Option<String>,
    pub allow_bypass_permissions: bool,
}

pub fn get_codex_mode_preset(mode_id: &str) -> Option<CodexModePreset> {
    let normalized = match mode_id {
        "danger-full-access" | "yolo" | "bypassPermissions" => CODEX_FULL_ACCESS_UI_MODE,
        other => other,
    };

    CODEX_MODE_PRESETS
        .iter()
        .copied()
        .find(|preset| preset.id == normalized)
}

pub fn infer_codex_mode_id(
    approval_policy: Option<&str>,
    approvals_reviewer: Option<&str>,
    sandbox_type: Option<&str>,
    collaboration_mode: Option<&str>,
) -> &'static str {
    if collaboration_mode == Some("plan") {
        return "plan";
    }

    if sandbox_type == Some("dangerFullAccess") && approval_policy == Some("never") {
        return CODEX_FULL_ACCESS_UI_MODE;
    }

    if sandbox_type == Some("readOnly") {
        return "read-only";
    }

    if approvals_reviewer == Some("user") {
        return "ask";
    }

    "auto"
}

pub fn build_codex_sandbox_policy(sandbox_mode: &str, writable_roots: &[String]) -> Value {
    match sandbox_mode {
        "danger-full-access" => json!({ "type": "dangerFullAccess" }),
        "read-only" => json!({ "type": "readOnly", "networkAccess": false }),
        _ => json!({
            "type": "workspaceWrite",
            "writableRoots": writable_roots,
            "networkAccess": false,
            "excludeTmpdirEnvVar": false,
            "excludeSlashTmp": false,
        }),
    }
}

pub fn parse_codex_models(response: &Value) -> Vec<CodexModelDescriptor> {
    let Some(entries) = response.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut models = Vec::new();

    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };

        if obj.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }

        let Some(slug) = obj
            .get("model")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            continue;
        };

        let display_name = obj
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .unwrap_or(slug)
            .to_string();

        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);

        let supported_efforts = obj
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        item.get("reasoningEffort")
                            .and_then(Value::as_str)
                            .or_else(|| item.as_str())
                    })
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let default_effort = obj
            .get("defaultReasoningEffort")
            .and_then(Value::as_str)
            .map(str::to_string);

        let is_default = obj
            .get("isDefault")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        models.push(CodexModelDescriptor {
            slug: slug.to_string(),
            display_name,
            description,
            supported_efforts,
            default_effort,
            is_default,
        });
    }

    models
}

pub fn build_codex_config_options(snapshot: &CodexConfigSnapshot) -> Vec<ChatConfigOption> {
    let mode_choices: Vec<ConfigSelectOption> = CODEX_MODE_PRESETS
        .iter()
        .filter(|preset| {
            snapshot.allow_bypass_permissions || preset.id != CODEX_FULL_ACCESS_UI_MODE
        })
        .map(|preset| {
            ConfigSelectOption::new(preset.id, preset.name)
                .with_description(preset.description)
                .with_elevated_permission(preset.id == CODEX_FULL_ACCESS_UI_MODE)
        })
        .collect();

    let mut options = vec![ChatConfigOption::select(
        "mode",
        "Mode",
        snapshot.mode_id.clone(),
        mode_choices,
    )];

    let trimmed_current_model = snapshot
        .current_model
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty());

    if !snapshot.models.is_empty() || trimmed_current_model.is_some() {
        let matched_model =
            trimmed_current_model.and_then(|slug| snapshot.models.iter().find(|m| m.slug == slug));

        let fallback_model = snapshot
            .models
            .iter()
            .find(|m| m.is_default)
            .or_else(|| snapshot.models.first());

        let current_model_slug = trimmed_current_model
            .map(str::to_string)
            .or_else(|| fallback_model.map(|m| m.slug.clone()))
            .unwrap_or_default();

        let mut model_choices: Vec<ConfigSelectOption> = snapshot
            .models
            .iter()
            .map(|m| {
                ConfigSelectOption::new(m.slug.clone(), m.display_name.clone())
                    .with_optional_description(m.description.clone())
            })
            .collect();

        if matched_model.is_none() && !current_model_slug.is_empty() {
            model_choices.push(ConfigSelectOption {
                is_custom: Some(true),
                ..ConfigSelectOption::new(current_model_slug.clone(), current_model_slug.clone())
            });
        }

        options.push(ChatConfigOption::select(
            "model",
            "Model",
            current_model_slug,
            model_choices,
        ));

        let active_model = matched_model.or(fallback_model);

        let supported_efforts: &[String] = active_model
            .map(|m| m.supported_efforts.as_slice())
            .unwrap_or(&[]);

        let effort_choices: Vec<ConfigSelectOption> = supported_efforts
            .iter()
            .map(|effort| {
                ConfigSelectOption::new(effort.clone(), format_thought_level_label(effort))
                    .with_optional_description(
                        thought_level_description(effort).map(str::to_string),
                    )
            })
            .collect();

        if let Some(effort_opt) = build_effort_config_option(
            "Reasoning",
            effort_choices,
            snapshot.current_effort.as_deref(),
            active_model.and_then(|m| m.default_effort.clone()),
        ) {
            options.push(effort_opt);
        }
    }

    options
}
