use std::collections::BTreeMap;

use nmd_base::format::{collapse_whitespace_truncated, truncate_chars_plain};
use nmd_base::path::normalize_local_path;
use nmd_chat_core::fold_optional_freeform_fields;
use nmd_protocol::chat::{
    ChatConfigOption, ConfigSelectOption, PermissionOption, PermissionOptionType, PlanStep,
    PlanStepPriority, PlanStepStatus, QuestionField, QuestionFieldType, QuestionOption,
    QuestionPrompt, QuestionPromptSource, ToolCallType, ToolDiff, ToolLocation, UrlPrompt,
};
use nmd_protocol::provider::{DiscoveredProviderModel, ModelOptionChoice, ModelOptionDescriptor};
use nmd_storage::mcp::{McpKeyValueEntry, McpServerConfig, McpTransportConfig};
use nmd_storage::provider::{format_thought_level_label, thought_level_description};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::agent_client::{QuestionDecision, UrlDecision};
use crate::diff_builder::build_precomputed_tool_diff;
use crate::mcp_approvals::{
    extract_mcp_target_from_tool_and_input, extract_shell_command_input, format_mcp_tool_display,
};
use crate::utils::parse_http_url;

/// Default full-access mode identifier shared across harnesses without a backend-specific slug.
pub const DEFAULT_FULL_ACCESS_MODE_ID: &str = "full-access";

/// Returns whether a raw mode value or display label represents an elevated/bypass permission mode.
pub fn is_elevated_permission_mode(value: &str, name: Option<&str>) -> bool {
    let lower = value.trim().to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        "full-access" | "full_access" | "danger-full-access" | "bypasspermissions" | "yolo"
    ) {
        return true;
    }

    name.is_some_and(|label| label.trim().eq_ignore_ascii_case("full access"))
}

/// Shared ASCII case-insensitive substring check used by provider auth-error detectors.
pub fn contains_any_ascii_ci(text: &str, needles: &[&str]) -> bool {
    if text.trim().is_empty() {
        return false;
    }

    let lower = text.to_ascii_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

/// Maps common lowercased tool names across Claude, DSH, and external session logs into
/// `ToolCallType`, returning `None` for provider-specific or unrecognized tool names.
pub fn classify_common_tool_name(lower: &str) -> Option<ToolCallType> {
    match lower {
        "read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item"
        | "notebookread" => Some(ToolCallType::Read),
        "edit"
        | "write"
        | "write_file"
        | "edit_file"
        | "multiedit"
        | "multi_edit"
        | "notebookedit"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "write_to_file"
        | "apply_patch" => Some(ToolCallType::Edit),
        "delete" | "delete_file" | "remove_file" => Some(ToolCallType::Delete),
        "glob" | "grep" | "grep_search" | "find_by_name" | "list_dir" | "search" | "find"
        | "ls" => Some(ToolCallType::Search),
        "bash" | "killbash" | "pwsh" | "shell" | "shell_command" | "exec" | "exec_command"
        | "run_command" | "execute" | "command_status" => Some(ToolCallType::Execute),
        "websearch" | "web_search" | "webfetch" | "web_fetch" | "search_web"
        | "read_url_content" | "fetch" => Some(ToolCallType::Fetch),
        "todowrite" | "todo_write" | "todoread" | "exitplanmode" | "exit_plan_mode" => {
            Some(ToolCallType::Think)
        }
        _ => None,
    }
}

/// Extracts deduplicated file paths and optional positive line numbers from a structured tool
/// input JSON object.
pub fn extract_tool_locations_from_object(
    obj: &Map<String, Value>,
    path_keys: &[&str],
    line_keys: &[&str],
    normalize_path: bool,
) -> Vec<ToolLocation> {
    let mut seen = BTreeMap::new();

    for key in path_keys {
        let Some(raw) = obj.get(*key).and_then(Value::as_str) else {
            continue;
        };

        let path = if normalize_path {
            normalize_local_path(raw)
        } else {
            raw.trim().to_string()
        };

        if path.is_empty() {
            continue;
        }

        let line = line_keys
            .iter()
            .find_map(|line_key| obj.get(*line_key).and_then(Value::as_u64))
            .filter(|&val| val > 0)
            .and_then(|val| u32::try_from(val).ok());

        seen.entry(path).or_insert(line);
    }

    seen.into_iter()
        .map(|(path, line)| ToolLocation { path, line })
        .collect()
}

/// Parses a non-negative JSON integer or finite non-negative float (rounded) into `u64`.
pub fn json_u64(value: Option<&Value>) -> Option<u64> {
    let raw = value?;

    if let Some(int) = raw.as_u64() {
        return Some(int);
    }

    raw.as_f64()
        .filter(|val| val.is_finite() && *val >= 0.0)
        .map(|val| val.round() as u64)
}

/// Extracts the substring inside `<tag>...</tag>`, if present.
pub fn extract_xml_tag<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)?;
    Some(&text[start..start + end])
}

/// Converts a static `(value, name, description)` preset slice into `ConfigSelectOption`s,
/// tagging elevated-permission modes automatically.
pub fn options_from_presets(presets: &[(&str, &str, &str)]) -> Vec<ConfigSelectOption> {
    presets
        .iter()
        .map(|(value, name, desc)| {
            ConfigSelectOption::new(*value, *name)
                .with_description(*desc)
                .with_elevated_permission(is_elevated_permission_mode(value, Some(name)))
        })
        .collect()
}

/// Provider-agnostic model entry used to derive both live `ChatConfigOption` slots and
/// settings `DiscoveredProviderModel` catalogs without duplicating mode/model/effort assembly.
pub struct NormalizedModelEntry {
    pub slug: String,
    pub display_name: String,
    pub description: Option<String>,
    pub is_default: bool,
    pub efforts: Vec<ConfigSelectOption>,
    pub default_effort: Option<String>,
}

/// Inputs for building the standard `mode` + `model` + `thought_level` chat config options.
pub struct StandardConfigSpec<'a> {
    pub current_mode: String,
    pub mode_choices: Vec<ConfigSelectOption>,
    pub models: Vec<NormalizedModelEntry>,
    pub current_model: Option<&'a str>,
    pub allow_custom_current_model: bool,
    pub effort_display_name: &'a str,
    pub current_effort: Option<&'a str>,
    pub fallback_efforts_to_default_model: bool,
}

/// Converts raw thought/reasoning effort identifiers into labeled `ConfigSelectOption`s.
pub fn effort_options_from_levels(levels: &[String]) -> Vec<ConfigSelectOption> {
    levels
        .iter()
        .map(|lvl| {
            ConfigSelectOption::new(lvl.clone(), format_thought_level_label(lvl))
                .with_optional_description(thought_level_description(lvl).map(str::to_string))
        })
        .collect()
}

/// Builds the standard `mode`, `model`, and `thought_level` chat config options shared across
/// Claude, Codex, and DSH providers.
pub fn build_standard_config_options(spec: StandardConfigSpec<'_>) -> Vec<ChatConfigOption> {
    let mut options = vec![ChatConfigOption::select(
        "mode",
        "Mode",
        spec.current_mode,
        spec.mode_choices,
    )];

    let trimmed_current_model = spec
        .current_model
        .map(str::trim)
        .filter(|val| !val.is_empty());

    if spec.models.is_empty()
        && !(spec.allow_custom_current_model && trimmed_current_model.is_some())
    {
        return options;
    }

    let matched_idx =
        trimmed_current_model.and_then(|slug| spec.models.iter().position(|m| m.slug == slug));

    let fallback_idx = spec
        .models
        .iter()
        .position(|m| m.is_default)
        .or_else(|| (!spec.models.is_empty()).then_some(0));

    let current_model_slug = if spec.allow_custom_current_model {
        trimmed_current_model
            .map(str::to_string)
            .or_else(|| fallback_idx.map(|idx| spec.models[idx].slug.clone()))
            .unwrap_or_default()
    } else {
        matched_idx
            .or(fallback_idx)
            .map(|idx| spec.models[idx].slug.clone())
            .unwrap_or_default()
    };

    let mut model_choices: Vec<ConfigSelectOption> = spec
        .models
        .iter()
        .map(|model| {
            ConfigSelectOption::new(model.slug.clone(), model.display_name.clone())
                .with_optional_description(model.description.clone())
        })
        .collect();

    if spec.allow_custom_current_model && matched_idx.is_none() && !current_model_slug.is_empty() {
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

    let active_model_idx = if spec.fallback_efforts_to_default_model {
        matched_idx.or(fallback_idx)
    } else {
        matched_idx
    };

    let effort_opt = if let Some(idx) = active_model_idx {
        let model = &spec.models[idx];

        build_effort_config_option(
            spec.effort_display_name,
            model.efforts.clone(),
            spec.current_effort,
            model.default_effort.clone(),
        )
    } else if spec.allow_custom_current_model {
        build_effort_config_option(
            spec.effort_display_name,
            Vec::new(),
            spec.current_effort,
            None,
        )
    } else {
        None
    };

    if let Some(opt) = effort_opt {
        options.push(opt);
    }

    options
}

/// Converts normalized model catalog entries into settings `DiscoveredProviderModel` items.
pub fn discovered_models_from_normalized(
    models: &[NormalizedModelEntry],
    effort_label: &str,
    include_effort_descriptions: bool,
) -> Vec<DiscoveredProviderModel> {
    models
        .iter()
        .map(|entry| {
            let options = if entry.efforts.is_empty() {
                None
            } else {
                let choices = entry
                    .efforts
                    .iter()
                    .map(|effort| ModelOptionChoice {
                        value: effort.value.clone(),
                        label: effort.name.clone(),
                        description: include_effort_descriptions
                            .then(|| effort.description.clone())
                            .flatten(),
                        is_default: Some(
                            entry.default_effort.as_deref() == Some(effort.value.as_str()),
                        ),
                    })
                    .collect();

                Some(vec![ModelOptionDescriptor::Select {
                    id: "thought_level".to_string(),
                    label: effort_label.to_string(),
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

/// Builds a `thought_level` select `ChatConfigOption` from provider-supplied choices, ensuring
/// any custom `current_effort` is represented in the list.
pub fn build_effort_config_option(
    display_name: &str,
    mut choices: Vec<ConfigSelectOption>,
    current_effort: Option<&str>,
    fallback_effort: Option<String>,
) -> Option<ChatConfigOption> {
    let custom_current = current_effort
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    if choices.is_empty() && custom_current.is_none() {
        return None;
    }

    if let Some(ref current) = custom_current
        && !choices.iter().any(|choice| choice.value == *current)
    {
        choices.push(
            ConfigSelectOption::new(current.clone(), format_thought_level_label(current))
                .with_optional_description(thought_level_description(current).map(str::to_string)),
        );
    }

    let resolved_current = custom_current
        .or(fallback_effort)
        .or_else(|| choices.first().map(|c| c.value.clone()))
        .unwrap_or_default();

    Some(ChatConfigOption::select(
        "thought_level",
        display_name,
        resolved_current,
        choices,
    ))
}

/// Normalized MCP elicitation request parsed from Claude or Codex payloads.
pub enum ParsedMcpElicitation {
    Form(QuestionPrompt),
    Url(UrlPrompt),
    Unsupported,
}

/// Parses an MCP elicitation request object (`mode = "url" | "form"`) shared across Claude and
/// Codex protocol adapters.
pub fn parse_mcp_elicitation_request(obj: &Map<String, Value>) -> ParsedMcpElicitation {
    let mode = obj.get("mode").and_then(Value::as_str).unwrap_or("form");

    let message = obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if mode == "url" {
        let Some(url) = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            return ParsedMcpElicitation::Unsupported;
        };
        let Some(display_host) = validate_http_url_host(url) else {
            return ParsedMcpElicitation::Unsupported;
        };

        let elicitation_id = obj
            .get("elicitationId")
            .or_else(|| obj.get("elicitation_id"))
            .and_then(Value::as_str)
            .filter(|val| !val.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        return ParsedMcpElicitation::Url(UrlPrompt {
            elicitation_request_id: Uuid::new_v4().to_string(),
            elicitation_id,
            tool_call_id: None,
            message,
            url: url.to_string(),
            display_host,
            subagent_id: None,
            subagent_label: None,
        });
    }

    let Some(schema) = obj
        .get("requestedSchema")
        .or_else(|| obj.get("requested_schema"))
    else {
        return ParsedMcpElicitation::Unsupported;
    };

    let fields = parse_json_schema_form_fields(schema);

    if fields.is_empty() {
        return ParsedMcpElicitation::Unsupported;
    }

    ParsedMcpElicitation::Form(QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
        delivery_mode: Default::default(),
        source_message_id: None,
        tool_call_id: None,
        message: (!message.trim().is_empty()).then_some(message),
        questions: fields,
        subagent_id: None,
        subagent_label: None,
    })
}

/// Truncates `text` to at most `max_chars` Unicode scalar values without splitting UTF-8 code points.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    truncate_chars_plain(text, max_chars)
}

/// Collapses contiguous whitespace (including newlines) into single spaces and truncates to
/// `max_chars` Unicode scalar values for single-line tool titles and labels.
pub fn truncate_single_line(text: &str, max_chars: usize) -> String {
    collapse_whitespace_truncated(text, max_chars)
}

/// Validates that `url` uses `http://` or `https://` and extracts a non-empty host suitable
/// for displaying in URL elicitation prompts.
pub fn validate_http_url_host(url: &str) -> Option<String> {
    let parsed = parse_http_url(url).ok()?;
    parsed.host_str().map(ToOwned::to_owned)
}

/// Parses an MCP/ACP/Claude/Codex JSON Schema `object` (`properties`, `required`, `enum`,
/// `enumNames`, `oneOf`, `anyOf`, `default`, length/item bounds) into normalized `QuestionField`s.
pub fn parse_json_schema_form_fields(schema: &Value) -> Vec<QuestionField> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };

    let required_keys: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut fields = Vec::new();

    for (field_id, field_schema) in props {
        let Some(obj) = field_schema.as_object() else {
            continue;
        };

        let prompt = obj
            .get("description")
            .or_else(|| obj.get("title"))
            .and_then(Value::as_str)
            .filter(|val| !val.trim().is_empty())
            .unwrap_or(field_id)
            .to_string();

        let header = obj.get("title").and_then(Value::as_str).map(str::to_string);
        let schema_type = obj.get("type").and_then(Value::as_str).unwrap_or("string");

        let (input_kind, options) = match schema_type {
            "boolean" => (QuestionFieldType::Boolean, Vec::new()),
            "integer" => (QuestionFieldType::Integer, Vec::new()),
            "number" => (QuestionFieldType::Number, Vec::new()),
            "array" => {
                let choices = obj
                    .get("items")
                    .and_then(Value::as_object)
                    .map(extract_schema_choices)
                    .unwrap_or_default();
                (QuestionFieldType::MultiSelect, choices)
            }
            _ => {
                let choices = extract_schema_choices(obj);

                if choices.is_empty() {
                    (QuestionFieldType::Text, Vec::new())
                } else {
                    (QuestionFieldType::SingleSelect, choices)
                }
            }
        };

        let default_value = obj.get("default").and_then(|val| match val {
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(b.to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });

        let min_length = obj
            .get("minLength")
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok());
        let min_items = obj
            .get("minItems")
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok());
        let max_items = obj
            .get("maxItems")
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok());

        fields.push(QuestionField {
            id: field_id.clone(),
            header,
            prompt,
            input_type: input_kind,
            options,
            required: required_keys.contains(&field_id.as_str()),
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value,
            min_length,
            min_items,
            max_items,
        });
    }

    fold_optional_freeform_fields(fields)
}

fn extract_schema_choices(obj: &Map<String, Value>) -> Vec<QuestionOption> {
    if let Some(one_of) = obj
        .get("oneOf")
        .or_else(|| obj.get("anyOf"))
        .and_then(Value::as_array)
    {
        let mut parsed = Vec::new();

        for item in one_of {
            let Some(item_obj) = item.as_object() else {
                continue;
            };
            let Some(const_val) = item_obj.get("const").and_then(Value::as_str) else {
                continue;
            };

            let label = item_obj
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(const_val)
                .to_string();

            parsed.push(QuestionOption {
                id: const_val.to_string(),
                label,
                description: item_obj
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                recommended: None,
            });
        }

        if !parsed.is_empty() {
            return parsed;
        }
    }

    let Some(values) = obj.get("enum").and_then(Value::as_array) else {
        return Vec::new();
    };

    let labels = obj.get("enumNames").and_then(Value::as_array);

    values
        .iter()
        .enumerate()
        .filter_map(|(index, val)| {
            let id = val.as_str()?;
            let label = labels
                .and_then(|arr| arr.get(index))
                .and_then(Value::as_str)
                .unwrap_or(id);

            Some(QuestionOption {
                id: id.to_string(),
                label: label.to_string(),
                description: None,
                recommended: None,
            })
        })
        .collect()
}

/// Classifies a tool name into `ToolCallType` and builds a concise human-readable title.
pub fn infer_tool_kind_and_title(name: &str, input: Option<&Value>) -> (ToolCallType, String) {
    let lower = name.trim().to_ascii_lowercase();

    let ty = classify_common_tool_name(&lower).unwrap_or_else(|| {
        if lower.contains("think") || lower.contains("reason") {
            ToolCallType::Think
        } else {
            ToolCallType::Other
        }
    });

    if let Some(target) = extract_mcp_target_from_tool_and_input(name, input) {
        let formatted =
            format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), input);

        let title = if formatted.title.is_empty() {
            name.to_string()
        } else {
            formatted.title
        };

        return (ty, collapse_whitespace_truncated(&title, 120));
    }

    let detail = input.and_then(extract_tool_title_detail);

    let title = match detail {
        Some(detail) if !detail.is_empty() => format!("{name} {detail}"),
        _ => name.to_string(),
    };

    (ty, collapse_whitespace_truncated(&title, 120))
}

/// Extracts expandable command or MCP argument text from structured tool call input JSON.
pub fn extract_tool_input_text(name: &str, input: Option<&Value>) -> Option<String> {
    if let Some(target) = extract_mcp_target_from_tool_and_input(name, input) {
        return format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), input)
            .input_text;
    }

    let lower = name.trim().to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        "bash" | "shell" | "shell_command" | "exec_command" | "run_command" | "execute" | "pwsh"
    ) {
        return extract_shell_command_input(input);
    }

    None
}

fn extract_tool_title_detail(input: &Value) -> Option<String> {
    let obj = input.as_object()?;

    for key in [
        "file_path",
        "path",
        "AbsolutePath",
        "TargetFile",
        "command",
        "CommandLine",
        "cmd",
        "pattern",
        "Query",
        "query",
        "url",
        "Url",
    ] {
        if let Some(val) = obj.get(key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(collapse_whitespace_truncated(trimmed, 80));
            }
        }
    }

    None
}

/// Extracts file paths and optional line numbers from structured tool call input JSON.
pub fn extract_tool_locations(input: Option<&Value>) -> Vec<ToolLocation> {
    let Some(obj) = input.and_then(Value::as_object) else {
        return Vec::new();
    };

    extract_tool_locations_from_object(
        obj,
        &[
            "file_path",
            "path",
            "AbsolutePath",
            "TargetFile",
            "SearchPath",
            "DirectoryPath",
        ],
        &["line", "StartLine"],
        true,
    )
}

/// Encodes an MCP form elicitation response payload, optionally attaching `_meta: null` for
/// Codex app-server compatibility.
pub fn encode_mcp_elicitation_question_response(
    decision: QuestionDecision,
    include_meta: bool,
) -> Value {
    match decision {
        QuestionDecision::Accepted { answers } => {
            let content: Map<String, Value> = answers.into_iter().collect();

            if include_meta {
                json!({
                    "action": "accept",
                    "content": Value::Object(content),
                    "_meta": Value::Null,
                })
            } else {
                json!({
                    "action": "accept",
                    "content": Value::Object(content),
                })
            }
        }
        QuestionDecision::Declined | QuestionDecision::Cancelled => {
            let action = if matches!(decision, QuestionDecision::Declined) {
                "decline"
            } else {
                "cancel"
            };

            if include_meta {
                json!({
                    "action": action,
                    "content": Value::Null,
                    "_meta": Value::Null,
                })
            } else {
                json!({ "action": action })
            }
        }
    }
}

/// Encodes an MCP URL elicitation response payload, optionally attaching `content`/`_meta` nulls
/// for Codex app-server compatibility.
pub fn encode_mcp_elicitation_url_response(decision: UrlDecision, include_meta: bool) -> Value {
    let action = match decision {
        UrlDecision::Accepted => "accept",
        UrlDecision::Declined => "decline",
        UrlDecision::Cancelled => "cancel",
    };

    if include_meta {
        json!({
            "action": action,
            "content": Value::Null,
            "_meta": Value::Null,
        })
    } else {
        json!({ "action": action })
    }
}

/// Builds the standard allow-once / optional allow-always / reject permission option list.
pub fn standard_permission_options(
    allow_once: (&str, &str),
    allow_always: Option<(&str, &str)>,
    reject: (&str, &str),
) -> Vec<PermissionOption> {
    let mut options = Vec::with_capacity(if allow_always.is_some() { 3 } else { 2 });

    options.push(PermissionOption {
        option_id: allow_once.0.to_string(),
        name: allow_once.1.to_string(),
        option_type: PermissionOptionType::AllowOnce,
        warning: None,
    });

    if let Some((id, name)) = allow_always {
        options.push(PermissionOption {
            option_id: id.to_string(),
            name: name.to_string(),
            option_type: PermissionOptionType::AllowAlways,
            warning: None,
        });
    }

    options.push(PermissionOption {
        option_id: reject.0.to_string(),
        name: reject.1.to_string(),
        option_type: PermissionOptionType::RejectOnce,
        warning: None,
    });

    options
}

/// Parses labeled option arrays (`[{ "label", "description" }]`) into `QuestionOption`s and
/// `(id, label)` lookup pairs shared by Claude, Codex, and DSH question prompts.
pub fn parse_labeled_question_options(
    raw: Option<&Value>,
    id_from_label: bool,
    trim_description: bool,
) -> (Vec<QuestionOption>, Vec<(String, String)>) {
    let mut options = Vec::new();
    let mut pairs = Vec::new();

    let Some(raw_opts) = raw.and_then(Value::as_array) else {
        return (options, pairs);
    };

    for (idx, raw_opt) in raw_opts.iter().enumerate() {
        let Some(opt_obj) = raw_opt.as_object() else {
            continue;
        };
        let Some(label) = opt_obj
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            continue;
        };

        let opt_id = if id_from_label {
            label.to_string()
        } else {
            format!("opt_{idx}")
        };

        let description = opt_obj
            .get("description")
            .and_then(Value::as_str)
            .and_then(|val| {
                if trim_description {
                    let trimmed = val.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                } else {
                    Some(val.to_string())
                }
            });

        pairs.push((opt_id.clone(), label.to_string()));

        options.push(QuestionOption {
            id: opt_id,
            label: label.to_string(),
            description,
            recommended: None,
        });
    }

    (options, pairs)
}

/// Constructs a required `QuestionField`, selecting `Text`, `SingleSelect`, or `MultiSelect`
/// from `options` and `multi_select`.
pub fn build_question_field(
    id: String,
    header: Option<String>,
    prompt: String,
    options: Vec<QuestionOption>,
    multi_select: bool,
    allow_other: bool,
) -> QuestionField {
    let input_type = if options.is_empty() {
        QuestionFieldType::Text
    } else if multi_select {
        QuestionFieldType::MultiSelect
    } else {
        QuestionFieldType::SingleSelect
    };

    QuestionField {
        id,
        header,
        prompt,
        input_type,
        options,
        required: true,
        allow_other,
        other_field_id: None,
        other_placeholder: None,
        default_value: None,
        min_length: None,
        min_items: None,
        max_items: None,
    }
}

/// Normalizes a JSON array of plan/todo entries across ACP, Codex, and DSH formats.
pub fn normalize_plan_steps(
    raw: Option<&Value>,
    content_keys: &[&str],
    parse_priority: bool,
) -> Vec<PlanStep> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;

            let content = content_keys
                .iter()
                .find_map(|key| obj.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .filter(|val| !val.is_empty())?;

            let status = match obj.get("status").and_then(Value::as_str) {
                Some("in_progress" | "inProgress") => PlanStepStatus::InProgress,
                Some("completed" | "done") => PlanStepStatus::Completed,
                _ => PlanStepStatus::Pending,
            };

            let priority = if parse_priority {
                match obj.get("priority").and_then(Value::as_str) {
                    Some("low") => Some(PlanStepPriority::Low),
                    Some("medium") => Some(PlanStepPriority::Medium),
                    Some("high") => Some(PlanStepPriority::High),
                    _ => None,
                }
            } else {
                None
            };

            Some(PlanStep {
                content: content.to_string(),
                status,
                priority,
            })
        })
        .collect()
}

/// Iterates enabled MCP server configs that have a non-empty trimmed name.
pub fn iter_enabled_mcp_servers(
    servers: &[McpServerConfig],
) -> impl Iterator<Item = (&str, &McpServerConfig)> {
    servers.iter().filter_map(|server| {
        if !server.enabled {
            return None;
        }
        let name = server.name.trim();
        (!name.is_empty()).then_some((name, server))
    })
}

/// Converts MCP key/value entries (headers or env vars) into a JSON object map.
pub fn mcp_kv_to_json_map(entries: &[McpKeyValueEntry]) -> Map<String, Value> {
    entries
        .iter()
        .map(|item| (item.name.clone(), Value::String(item.value.clone())))
        .collect()
}

/// Serializes an MCP transport config into the JSON object shape expected by Claude (`include_type =
/// true`, `header_key = "headers"`, `allow_sse = true`) or Codex (`include_type = false`,
/// `header_key = "http_headers"`, `allow_sse = false`).
pub fn mcp_transport_to_json_object(
    transport: &McpTransportConfig,
    include_type: bool,
    header_key: &str,
    allow_sse: bool,
) -> Option<Value> {
    let mut obj = Map::new();

    match transport {
        McpTransportConfig::Http { url, headers, .. } => {
            if include_type {
                obj.insert("type".to_string(), Value::String("http".to_string()));
            }

            obj.insert("url".to_string(), Value::String(url.clone()));

            if !headers.is_empty() {
                obj.insert(
                    header_key.to_string(),
                    Value::Object(mcp_kv_to_json_map(headers)),
                );
            }
        }
        McpTransportConfig::Sse { url, headers, .. } => {
            if !allow_sse {
                return None;
            }
            if include_type {
                obj.insert("type".to_string(), Value::String("sse".to_string()));
            }

            obj.insert("url".to_string(), Value::String(url.clone()));

            if !headers.is_empty() {
                obj.insert(
                    header_key.to_string(),
                    Value::Object(mcp_kv_to_json_map(headers)),
                );
            }
        }
        McpTransportConfig::Stdio {
            command, args, env, ..
        } => {
            if include_type {
                obj.insert("type".to_string(), Value::String("stdio".to_string()));
            }

            obj.insert("command".to_string(), Value::String(command.clone()));

            if !args.is_empty() {
                obj.insert(
                    "args".to_string(),
                    Value::Array(args.iter().cloned().map(Value::String).collect()),
                );
            }

            if !env.is_empty() {
                obj.insert("env".to_string(), Value::Object(mcp_kv_to_json_map(env)));
            }
        }
    }

    Some(Value::Object(obj))
}

/// Normalizes a structured JSON diff entry (`{ path, oldText?, newText? }`) into a precomputed
/// `ToolDiff`.
pub fn normalize_text_diff_entry(
    obj: &Map<String, Value>,
    normalize_path: bool,
    require_new_text: bool,
    truncated_prefix: Option<&str>,
) -> Option<ToolDiff> {
    let raw_path = obj
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())?;

    let path = if normalize_path {
        normalize_local_path(raw_path)
    } else {
        raw_path.to_string()
    };

    let raw_old = obj.get("oldText").and_then(Value::as_str);

    let raw_new = match obj.get("newText").and_then(Value::as_str) {
        Some(text) => text,
        None if require_new_text => return None,
        None => "",
    };

    let upstream_truncated = truncated_prefix.is_some_and(|prefix| {
        raw_old.is_some_and(|val| val.starts_with(prefix)) || raw_new.starts_with(prefix)
    });

    Some(build_precomputed_tool_diff(
        path,
        raw_old,
        raw_new,
        None,
        upstream_truncated,
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn truncate_chars_preserves_multibyte_boundaries() {
        assert_eq!(truncate_chars("你好世界", 2), "你好");
        assert_eq!(truncate_chars("abc", 5), "abc");
    }

    #[test]
    fn validate_http_url_host_accepts_http_and_rejects_other_schemes() {
        assert_eq!(
            validate_http_url_host("https://user@example.com:8443/oauth"),
            Some("example.com".to_string())
        );
        assert_eq!(
            validate_http_url_host("http://[::1]:3000/callback"),
            Some("[::1]".to_string())
        );
        assert_eq!(validate_http_url_host("javascript:alert(1)"), None);
        assert_eq!(validate_http_url_host("https:///missing-host"), None);
    }

    #[test]
    fn parse_json_schema_form_fields_supports_enums_one_of_booleans_and_bounds() {
        let schema = json!({
            "type": "object",
            "required": ["env", "confirm"],
            "properties": {
                "env": {
                    "type": "string",
                    "title": "Environment",
                    "oneOf": [
                        { "const": "prod", "title": "Production", "description": "Live cluster" },
                        { "const": "staging", "title": "Staging" }
                    ],
                    "default": "staging"
                },
                "confirm": {
                    "type": "boolean",
                    "description": "Proceed with deploy?"
                },
                "tags": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "enum": ["fast", "canary"],
                        "enumNames": ["Fast Track", "Canary"]
                    },
                    "minItems": 1,
                    "maxItems": 2
                }
            }
        });
        let fields = parse_json_schema_form_fields(&schema);
        assert_eq!(fields.len(), 3);

        let env_field = fields.iter().find(|f| f.id == "env").expect("env field");
        assert_eq!(env_field.input_type, QuestionFieldType::SingleSelect);
        assert!(env_field.required);
        assert_eq!(env_field.default_value.as_deref(), Some("staging"));
        assert_eq!(env_field.options.len(), 2);
        assert_eq!(env_field.options[0].label, "Production");

        let confirm = fields.iter().find(|f| f.id == "confirm").expect("confirm");
        assert_eq!(confirm.input_type, QuestionFieldType::Boolean);
        assert!(confirm.required);
        let tags = fields.iter().find(|f| f.id == "tags").expect("tags");
        assert_eq!(tags.input_type, QuestionFieldType::MultiSelect);
        assert_eq!(tags.min_items, Some(1));
        assert_eq!(tags.max_items, Some(2));
        assert_eq!(tags.options[0].label, "Fast Track");
    }

    #[test]
    fn standard_config_options_and_discovery_handle_defaults_custom_models_and_efforts() {
        let models = vec![
            NormalizedModelEntry {
                slug: "alpha".to_string(),
                display_name: "Alpha".to_string(),
                description: Some("First model".to_string()),
                is_default: false,
                efforts: effort_options_from_levels(&["low".to_string(), "high".to_string()]),
                default_effort: Some("high".to_string()),
            },
            NormalizedModelEntry {
                slug: "beta".to_string(),
                display_name: "Beta".to_string(),
                description: None,
                is_default: true,
                efforts: effort_options_from_levels(&["medium".to_string()]),
                default_effort: Some("medium".to_string()),
            },
        ];

        let discovered = discovered_models_from_normalized(&models, "Effort", false);
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].is_default, None);
        assert_eq!(discovered[1].is_default, Some(true));
        let first_opts = discovered[0].options.as_ref().expect("alpha efforts");
        assert_eq!(first_opts.len(), 1);

        let opts = build_standard_config_options(StandardConfigSpec {
            current_mode: "auto".to_string(),
            mode_choices: vec![ConfigSelectOption::new("auto", "Auto")],
            models,
            current_model: Some("custom-model"),
            allow_custom_current_model: true,
            effort_display_name: "Reasoning",
            current_effort: Some("max"),
            fallback_efforts_to_default_model: true,
        });

        let model_opt = opts
            .iter()
            .find(|opt| opt.id == "model")
            .expect("model opt");
        assert_eq!(model_opt.current_value, "custom-model");
        assert!(
            model_opt
                .options
                .iter()
                .any(|c| c.value == "custom-model" && c.is_custom == Some(true))
        );

        let effort_opt = opts
            .iter()
            .find(|opt| opt.id == "thought_level")
            .expect("effort opt");
        assert_eq!(effort_opt.current_value, "max");
        assert!(effort_opt.options.iter().any(|c| c.value == "medium"));
        assert!(effort_opt.options.iter().any(|c| c.value == "max"));
    }

    #[test]
    fn elevated_permission_mode_detection_handles_ids_and_labels() {
        assert!(is_elevated_permission_mode("full-access", None));
        assert!(is_elevated_permission_mode("danger-full-access", None));
        assert!(is_elevated_permission_mode("bypassPermissions", None));
        assert!(is_elevated_permission_mode("yolo", None));
        assert!(is_elevated_permission_mode("custom", Some("Full access")));
        assert!(is_elevated_permission_mode(
            "danger-full-access",
            Some("Full Access")
        ));

        for (value, label) in [
            ("auto", Some("Auto")),
            ("default", Some("Ask")),
            ("ask", Some("Ask")),
            ("acceptEdits", Some("Accept edits")),
            ("plan", Some("Plan")),
            ("dontAsk", Some("Don't ask")),
            ("workspace-write", Some("Workspace Write")),
            ("read-only", Some("Read Only")),
        ] {
            assert!(!is_elevated_permission_mode(value, label));
        }
    }
}
