use std::collections::{BTreeMap, HashMap};

use nmd_protocol::chat::{
    ChatConfigOption, ChatConfigOptionType, ConfigSelectOption, ContextUsage, PermissionOption,
    PermissionOptionKind, PermissionPrompt, PlanStep, PlanStepStatus, QuestionField,
    QuestionFieldKind, QuestionOption, QuestionPrompt, QuestionPromptSource, SlashCommand,
    SlashCommandKind, ToolCallKind, ToolDiff, ToolLocation, UrlPrompt,
    fold_optional_freeform_fields,
};
use nmd_protocol::id::ToolCallId;
use nmd_protocol::mcp::{McpServerConfig, McpTransportConfig};
use nmd_protocol::provider::{format_thought_level_label, thought_level_description};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::agent_client::{
    InlineImageSource, PermissionDecision, PromptSubmission, QuestionDecision,
    TurnUsageMetricsSample, TurnUsageMetricsScope, UrlDecision, extract_inline_images_from_value,
};
use crate::diff_builder::{MAX_RAW_DIFF_INPUT_BYTES, build_precomputed_tool_diff};
use crate::mcp_approvals::{
    extract_mcp_target_from_tool_and_input, extract_shell_command_input, format_mcp_tool_display,
};
use crate::provider_ops::{apply_env_overrides_and_unsets, set_env_key};

pub const CLAUDE_FULL_ACCESS_UI_MODE: &str = "full-access";
pub const CLAUDE_DEFAULT_PERMISSION_MODE: &str = "auto";
pub const DEFAULT_CLAUDE_CONTEXT_WINDOW_TOKENS: u64 = 200_000;

const MAX_TOOL_OUTPUT_CHARS: usize = 128_000;
const MAX_RAW_INPUT_PREVIEW_CHARS: usize = 4_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeModelDescriptor {
    pub value: String,
    pub display_name: String,
    pub description: Option<String>,
    pub supported_efforts: Vec<String>,
    pub supports_adaptive_thinking: bool,
}

#[derive(Clone, Debug)]
pub struct ClaudeConfigSnapshot {
    pub permission_mode: String,
    pub models: Vec<ClaudeModelDescriptor>,
    pub current_model: Option<String>,
    pub current_effort: Option<String>,
    pub fast_mode: bool,
    pub thinking_enabled: bool,
    pub allow_bypass_permissions: bool,
}

#[derive(Clone, Debug)]
pub struct AskQuestionSpec {
    pub id: String,
    pub question_text: String,
    pub multi_select: bool,
    pub options: Vec<(String, String)>,
}

pub enum ClaudeElicitation {
    Form(QuestionPrompt),
    Url(UrlPrompt),
    Unsupported,
}

pub struct ExtractedClaudeToolOutput {
    pub output_text: Option<String>,
    pub exit_code: Option<i32>,
    pub diffs: Vec<ToolDiff>,
    pub images: Vec<InlineImageSource>,
}

pub fn map_claude_mode_to_ui(mode: &str) -> String {
    if mode == "bypassPermissions" {
        CLAUDE_FULL_ACCESS_UI_MODE.to_string()
    } else {
        mode.to_string()
    }
}

pub fn map_ui_mode_to_claude(mode_id: &str) -> Option<&'static str> {
    match mode_id {
        CLAUDE_FULL_ACCESS_UI_MODE | "bypassPermissions" => Some("bypassPermissions"),
        "auto" => Some("auto"),
        "default" => Some("default"),
        "acceptEdits" => Some("acceptEdits"),
        "plan" => Some("plan"),
        "dontAsk" => Some("dontAsk"),
        _ => None,
    }
}

pub fn is_valid_effort_level(value: &str) -> bool {
    !value.trim().is_empty()
}

pub fn is_claude_auth_error(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();

    lower.contains("authentication_failed")
        || lower.contains("billing_error")
        || lower.contains("invalid_api_key")
        || lower.contains("not logged in")
        || lower.contains("please run /login")
        || lower.contains("account_on_hold")
        || lower.contains("account is on hold")
        || lower.contains("oauth_org_not_allowed")
        || lower.contains("verification_required")
        || lower.contains("cloud_credential_error")
        || lower.contains("gateway_signin_required")
        || lower.contains("gateway_access_denied")
        || lower.contains("org_config_refused")
        || lower.contains("org_pin_api_key_conflict")
}

pub fn is_claude_subagent_tool_name(name: &str) -> bool {
    matches!(name, "Task" | "Agent" | "dispatch_agent")
}

pub fn parse_discovered_models(raw: Option<&Value>) -> Vec<ClaudeModelDescriptor> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut models = Vec::new();

    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };

        let Some(value) = obj
            .get("value")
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
            .unwrap_or(value)
            .to_string();

        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);

        let supported_efforts = obj
            .get("supportedEffortLevels")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|lvl| is_valid_effort_level(lvl))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let supports_adaptive_thinking = obj
            .get("supportsAdaptiveThinking")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        models.push(ClaudeModelDescriptor {
            value: value.to_string(),
            display_name,
            description,
            supported_efforts,
            supports_adaptive_thinking,
        });
    }

    models
}

pub fn build_claude_config_options(snapshot: &ClaudeConfigSnapshot) -> Vec<ChatConfigOption> {
    let mut mode_choices = vec![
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
            description: Some("Prompt for confirmation before sensitive tool actions.".to_string()),
            is_custom: None,
            is_favorite: None,
        },
        ConfigSelectOption {
            value: "acceptEdits".to_string(),
            name: "Accept edits".to_string(),
            description: Some("Auto-approve file edits and prompt for other actions.".to_string()),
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
    ];

    if snapshot.allow_bypass_permissions {
        mode_choices.push(ConfigSelectOption {
            value: CLAUDE_FULL_ACCESS_UI_MODE.to_string(),
            name: "Full access".to_string(),
            description: Some("Bypass all permission checks.".to_string()),
            is_custom: None,
            is_favorite: None,
        });
    }

    let mut options = vec![ChatConfigOption {
        id: "mode".to_string(),
        name: "Mode".to_string(),
        category: Some("mode".to_string()),
        description: None,
        option_type: ChatConfigOptionType::Select,
        current_value: map_claude_mode_to_ui(&snapshot.permission_mode),
        options: mode_choices,
    }];

    let trimmed_current_model = snapshot
        .current_model
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty());

    if !snapshot.models.is_empty() || trimmed_current_model.is_some() {
        let matched_model = trimmed_current_model
            .and_then(|slug| snapshot.models.iter().find(|model| model.value == slug));

        let current_model_slug = trimmed_current_model
            .map(str::to_string)
            .or_else(|| snapshot.models.first().map(|model| model.value.clone()))
            .unwrap_or_default();

        let mut model_choices: Vec<ConfigSelectOption> = snapshot
            .models
            .iter()
            .map(|model| ConfigSelectOption {
                value: model.value.clone(),
                name: model.display_name.clone(),
                description: model.description.clone(),
                is_custom: None,
                is_favorite: None,
            })
            .collect();

        if matched_model.is_none() && !current_model_slug.is_empty() {
            model_choices.push(ConfigSelectOption {
                value: current_model_slug.clone(),
                name: current_model_slug.clone(),
                description: None,
                is_custom: Some(true),
                is_favorite: None,
            });
        }

        options.push(ChatConfigOption {
            id: "model".to_string(),
            name: "Model".to_string(),
            category: Some("model".to_string()),
            description: None,
            option_type: ChatConfigOptionType::Select,
            current_value: current_model_slug,
            options: model_choices,
        });

        let active_efforts: Vec<String> = matched_model
            .map(|model| model.supported_efforts.clone())
            .unwrap_or_default();

        let custom_current_effort = snapshot
            .current_effort
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        if !active_efforts.is_empty() || custom_current_effort.is_some() {
            let mut effort_choices: Vec<ConfigSelectOption> = active_efforts
                .iter()
                .map(|lvl| ConfigSelectOption {
                    value: lvl.clone(),
                    name: format_thought_level_label(lvl),
                    description: thought_level_description(lvl).map(str::to_string),
                    is_custom: None,
                    is_favorite: None,
                })
                .collect();

            if let Some(ref current) = custom_current_effort
                && !effort_choices.iter().any(|choice| choice.value == *current)
            {
                effort_choices.push(ConfigSelectOption {
                    value: current.clone(),
                    name: format_thought_level_label(current),
                    description: thought_level_description(current).map(str::to_string),
                    is_custom: None,
                    is_favorite: None,
                });
            }

            let current_effort = custom_current_effort
                .or_else(|| {
                    if active_efforts.iter().any(|lvl| lvl == "high") {
                        Some("high".to_string())
                    } else {
                        active_efforts.first().cloned()
                    }
                })
                .unwrap_or_default();

            options.push(ChatConfigOption {
                id: "thought_level".to_string(),
                name: "Effort".to_string(),
                category: Some("thought_level".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: current_effort,
                options: effort_choices,
            });
        }

        options.push(ChatConfigOption {
            id: "fast_mode".to_string(),
            name: "Fast Mode".to_string(),
            category: None,
            description: Some("Prefer lower-latency responses when supported.".to_string()),
            option_type: ChatConfigOptionType::Boolean,
            current_value: snapshot.fast_mode.to_string(),
            options: Vec::new(),
        });

        if matched_model.is_none_or(|model| model.supports_adaptive_thinking) {
            options.push(ChatConfigOption {
                id: "thinking".to_string(),
                name: "Thinking".to_string(),
                category: None,
                description: Some("Enable extended adaptive thinking during turns.".to_string()),
                option_type: ChatConfigOptionType::Boolean,
                current_value: snapshot.thinking_enabled.to_string(),
                options: Vec::new(),
            });
        }
    }

    options
}

pub fn build_claude_mcp_config_json(servers: &[McpServerConfig]) -> Option<String> {
    let mut map = Map::new();

    for server in servers {
        if !server.enabled {
            continue;
        }

        let name = server.name.trim();

        if name.is_empty() {
            continue;
        }

        let entry = match &server.transport {
            McpTransportConfig::Http { url, headers } => {
                let mut obj = Map::new();

                obj.insert("type".to_string(), Value::String("http".to_string()));
                obj.insert("url".to_string(), Value::String(url.clone()));

                if !headers.is_empty() {
                    let mut hdrs = Map::new();

                    for item in headers {
                        hdrs.insert(item.name.clone(), Value::String(item.value.clone()));
                    }

                    obj.insert("headers".to_string(), Value::Object(hdrs));
                }

                Value::Object(obj)
            }
            McpTransportConfig::Sse { url, headers } => {
                let mut obj = Map::new();

                obj.insert("type".to_string(), Value::String("sse".to_string()));
                obj.insert("url".to_string(), Value::String(url.clone()));

                if !headers.is_empty() {
                    let mut hdrs = Map::new();

                    for item in headers {
                        hdrs.insert(item.name.clone(), Value::String(item.value.clone()));
                    }

                    obj.insert("headers".to_string(), Value::Object(hdrs));
                }

                Value::Object(obj)
            }
            McpTransportConfig::Stdio { command, args, env } => {
                let mut obj = Map::new();

                obj.insert("type".to_string(), Value::String("stdio".to_string()));
                obj.insert("command".to_string(), Value::String(command.clone()));

                if !args.is_empty() {
                    obj.insert(
                        "args".to_string(),
                        Value::Array(args.iter().cloned().map(Value::String).collect()),
                    );
                }

                if !env.is_empty() {
                    let mut env_obj = Map::new();

                    for item in env {
                        env_obj.insert(item.name.clone(), Value::String(item.value.clone()));
                    }

                    obj.insert("env".to_string(), Value::Object(env_obj));
                }

                Value::Object(obj)
            }
        };

        map.insert(name.to_string(), entry);
    }

    if map.is_empty() {
        return None;
    }

    serde_json::to_string(&json!({ "mcpServers": map })).ok()
}

pub fn build_claude_user_message(session_id: &str, submission: &PromptSubmission) -> Value {
    let mut blocks = Vec::new();

    if !submission.text.is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": submission.text,
        }));
    }

    for image in &submission.images {
        if let Some(media_type) = normalize_anthropic_image_media_type(&image.media_type)
            && !image.base64_data.is_empty()
        {
            blocks.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type,
                    "data": image.base64_data,
                }
            }));
        }
    }

    if !submission.references.is_empty() {
        let ref_lines: Vec<String> = submission
            .references
            .iter()
            .map(|r| {
                if r.absolute_path.is_empty() || r.absolute_path == r.relative_path {
                    format!("@{}", r.relative_path)
                } else {
                    format!("@{} ({})", r.relative_path, r.absolute_path)
                }
            })
            .collect();

        blocks.push(json!({
            "type": "text",
            "text": format!("Referenced files:\n{}", ref_lines.join("\n")),
        }));
    }

    let content = if blocks.is_empty() {
        Value::String(String::new())
    } else if blocks.len() == 1
        && blocks[0].get("type").and_then(Value::as_str) == Some("text")
        && let Some(text) = blocks[0].get("text").and_then(Value::as_str)
    {
        Value::String(text.to_string())
    } else {
        Value::Array(blocks)
    };

    json!({
        "type": "user",
        "session_id": session_id,
        "message": {
            "role": "user",
            "content": content,
        },
        "parent_tool_use_id": Value::Null,
    })
}

pub fn classify_claude_tool_kind(tool_name: &str) -> ToolCallKind {
    match tool_name.to_ascii_lowercase().as_str() {
        "read" | "notebookread" => ToolCallKind::Read,
        "edit" | "write" | "multiedit" | "notebookedit" => ToolCallKind::Edit,
        "bash" | "killbash" => ToolCallKind::Execute,
        "glob" | "grep" | "ls" => ToolCallKind::Search,
        "webfetch" | "websearch" => ToolCallKind::Fetch,
        "todowrite" | "todoread" | "exitplanmode" => ToolCallKind::Think,
        _ => ToolCallKind::Other,
    }
}

pub fn format_claude_tool_title(tool_name: &str, input: Option<&Value>) -> String {
    if let Some(target) = extract_mcp_target_from_tool_and_input(tool_name, input) {
        let formatted =
            format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), input);

        if !formatted.title.is_empty() {
            return formatted.title;
        }
    }

    let Some(obj) = input.and_then(Value::as_object) else {
        return tool_name.to_string();
    };

    match tool_name.to_ascii_lowercase().as_str() {
        "bash" => obj
            .get("description")
            .or_else(|| obj.get("command"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(|val| format!("Bash: {}", truncate_chars(val, 80)))
            .unwrap_or_else(|| tool_name.to_string()),
        "read" | "edit" | "write" | "multiedit" => obj
            .get("file_path")
            .or_else(|| obj.get("path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(|path| format!("{tool_name} {path}"))
            .unwrap_or_else(|| tool_name.to_string()),
        "grep" | "glob" => obj
            .get("pattern")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(|pat| format!("{tool_name} {pat}"))
            .unwrap_or_else(|| tool_name.to_string()),
        _ => tool_name.to_string(),
    }
}

pub fn extract_claude_tool_input_text(tool_name: &str, input: Option<&Value>) -> Option<String> {
    if let Some(target) = extract_mcp_target_from_tool_and_input(tool_name, input) {
        return format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), input)
            .input_text;
    }

    if tool_name.eq_ignore_ascii_case("bash") {
        return extract_shell_command_input(input);
    }

    None
}

pub fn extract_claude_tool_locations(input: Option<&Value>) -> Vec<ToolLocation> {
    let Some(obj) = input.and_then(Value::as_object) else {
        return Vec::new();
    };

    let path = obj
        .get("file_path")
        .or_else(|| obj.get("path"))
        .or_else(|| obj.get("notebook_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty());

    let Some(path) = path else {
        return Vec::new();
    };

    let line = obj
        .get("line")
        .or_else(|| obj.get("offset"))
        .and_then(Value::as_u64)
        .filter(|&val| val > 0)
        .and_then(|val| u32::try_from(val).ok());

    vec![ToolLocation {
        path: path.to_string(),
        line,
    }]
}

pub fn extract_claude_plan_steps(
    tool_name: &str,
    payload: Option<&Value>,
) -> Option<Vec<PlanStep>> {
    if tool_name != "TodoWrite" {
        return None;
    }

    let obj = payload.and_then(Value::as_object)?;

    let raw_todos = obj
        .get("newTodos")
        .or_else(|| obj.get("todos"))
        .and_then(Value::as_array)?;

    let mut steps = Vec::new();

    for entry in raw_todos {
        let Some(item) = entry.as_object() else {
            continue;
        };

        let Some(content) = item
            .get("content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            continue;
        };

        let status = match item.get("status").and_then(Value::as_str) {
            Some("in_progress") => PlanStepStatus::InProgress,
            Some("completed") => PlanStepStatus::Completed,
            _ => PlanStepStatus::Pending,
        };

        steps.push(PlanStep {
            content: content.to_string(),
            status,
            priority: None,
        });
    }

    Some(steps)
}

pub fn extract_claude_tool_output(
    tool_name: &str,
    tool_result_content: Option<&Value>,
    tool_use_result: Option<&Value>,
) -> ExtractedClaudeToolOutput {
    let diffs = extract_claude_tool_diffs(tool_name, tool_use_result);

    let mut exit_code: Option<i32> = None;
    let mut output_text: Option<String> = None;

    if let Some(structured) = tool_use_result.and_then(Value::as_object) {
        if let Some(code) = structured
            .get("exitCode")
            .or_else(|| structured.get("exit_code"))
            .and_then(Value::as_i64)
            .and_then(|val| i32::try_from(val).ok())
        {
            exit_code = Some(code);
        }

        let stdout = structured
            .get("stdout")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");

        let stderr = structured
            .get("stderr")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");

        if !stdout.is_empty() || !stderr.is_empty() {
            let mut parts = Vec::new();

            if !stdout.is_empty() {
                parts.push(stdout);
            }

            if !stderr.is_empty() {
                parts.push(stderr);
            }

            output_text = Some(truncate_chars(&parts.join("\n"), MAX_TOOL_OUTPUT_CHARS));
        }
    }

    if output_text.is_none() {
        output_text = extract_text_from_tool_result_content(tool_result_content);
    }

    let mut images = extract_inline_images_from_value(tool_result_content);

    if images.is_empty()
        && let Some(structured) = tool_use_result
    {
        if let Some(obj) = structured.as_object() {
            images.extend(extract_inline_images_from_value(obj.get("content")));

            if images.is_empty() {
                images.extend(extract_inline_images_from_value(Some(structured)));
            }
        } else {
            images.extend(extract_inline_images_from_value(Some(structured)));
        }
    }

    ExtractedClaudeToolOutput {
        output_text,
        exit_code,
        diffs,
        images,
    }
}

pub fn extract_claude_context_usage(
    assistant_usage: Option<&Value>,
    model_usage: Option<&Value>,
    active_model: Option<&str>,
    fallback_window_tokens: u64,
) -> Option<ContextUsage> {
    let mut window_tokens = fallback_window_tokens.max(1);

    if let Some(models_map) = model_usage.and_then(Value::as_object) {
        let chosen = active_model
            .and_then(|model| models_map.get(model))
            .or_else(|| models_map.values().next());

        if let Some(ctx) = chosen
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("contextWindow"))
            .and_then(Value::as_u64)
            .filter(|&val| val > 0)
        {
            window_tokens = ctx;
        }
    }

    let usage_obj = assistant_usage.and_then(Value::as_object)?;

    let input = usage_obj
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let cache_creation = usage_obj
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let cache_read = usage_obj
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let output = usage_obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let used_tokens = input
        .saturating_add(cache_creation)
        .saturating_add(cache_read)
        .saturating_add(output);

    if used_tokens == 0 {
        return None;
    }

    Some(ContextUsage {
        used_tokens,
        window_tokens,
    })
}

pub fn extract_claude_turn_usage_metrics(
    scope: TurnUsageMetricsScope,
    call_id: Option<&str>,
    usage: Option<&Value>,
    api_ttft_ms: Option<u64>,
) -> Option<TurnUsageMetricsSample> {
    let usage_obj = usage.and_then(Value::as_object);
    let raw_input = usage_obj.and_then(|obj| json_non_negative_u64(obj.get("input_tokens")));

    let cache_write =
        usage_obj.and_then(|obj| json_non_negative_u64(obj.get("cache_creation_input_tokens")));

    let cache_read =
        usage_obj.and_then(|obj| json_non_negative_u64(obj.get("cache_read_input_tokens")));

    let output_tokens = usage_obj.and_then(|obj| json_non_negative_u64(obj.get("output_tokens")));

    let has_input_breakdown = raw_input.is_some() || cache_write.is_some() || cache_read.is_some();

    let total_input_tokens = has_input_breakdown.then(|| {
        raw_input
            .unwrap_or(0)
            .saturating_add(cache_write.unwrap_or(0))
            .saturating_add(cache_read.unwrap_or(0))
    });

    if total_input_tokens.is_none() && output_tokens.is_none() && api_ttft_ms.is_none() {
        return None;
    }

    Some(TurnUsageMetricsSample {
        scope,
        call_id: call_id.filter(|id| !id.is_empty()).map(ToString::to_string),
        total_input_tokens,
        cached_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        output_tokens,
        cumulative_output_tokens: None,
        thought_tokens: None,
        api_ttft_ms,
    })
}

fn json_non_negative_u64(value: Option<&Value>) -> Option<u64> {
    let raw = value?;

    if let Some(int) = raw.as_u64() {
        return Some(int);
    }

    raw.as_f64()
        .filter(|val| val.is_finite() && *val >= 0.0)
        .map(|val| val.round() as u64)
}

pub fn build_claude_permission_prompt(
    tool_name: &str,
    input: &Value,
    request_obj: &Map<String, Value>,
    tool_use_id: &str,
) -> PermissionPrompt {
    let title = request_obj
        .get("title")
        .or_else(|| request_obj.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format_claude_tool_title(tool_name, Some(input)));

    let has_suggestions = request_obj
        .get("permission_suggestions")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());

    let mut options = vec![PermissionOption {
        option_id: "allow_once".to_string(),
        name: "Allow once".to_string(),
        kind: PermissionOptionKind::AllowOnce,
        warning: None,
    }];

    if has_suggestions {
        options.push(PermissionOption {
            option_id: "allow_always".to_string(),
            name: "Always allow".to_string(),
            kind: PermissionOptionKind::AllowAlways,
            warning: None,
        });
    }

    options.push(PermissionOption {
        option_id: "reject_once".to_string(),
        name: "Deny".to_string(),
        kind: PermissionOptionKind::RejectOnce,
        warning: None,
    });

    let raw_input_preview = if input.is_null() {
        None
    } else {
        let formatted = serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string());
        let trimmed = formatted.trim();

        (!trimmed.is_empty()).then(|| truncate_chars(trimmed, MAX_RAW_INPUT_PREVIEW_CHARS))
    };

    let mcp_target = extract_mcp_target_from_tool_and_input(tool_name, Some(input));

    PermissionPrompt {
        permission_request_id: Uuid::new_v4().to_string(),
        tool_call_id: ToolCallId::from(tool_use_id),
        title,
        tool_kind: classify_claude_tool_kind(tool_name),
        is_question: false,
        raw_input_preview,
        options,
        subagent_id: None,
        subagent_label: None,
        mcp_target,
    }
}

pub fn build_claude_permission_response_payload(
    decision: PermissionDecision,
    input: &Value,
    suggestions: Option<&Value>,
    tool_use_id: &str,
) -> Value {
    match decision {
        PermissionDecision::Selected { option_id } if option_id == "allow_always" => {
            let mut obj = Map::new();

            obj.insert("behavior".to_string(), Value::String("allow".to_string()));
            obj.insert("updatedInput".to_string(), input.clone());

            if let Some(list) = suggestions.filter(|val| val.is_array()) {
                obj.insert("updatedPermissions".to_string(), list.clone());
            }

            if !tool_use_id.is_empty() {
                obj.insert(
                    "toolUseID".to_string(),
                    Value::String(tool_use_id.to_string()),
                );
            }

            Value::Object(obj)
        }
        PermissionDecision::Selected { option_id } if option_id == "allow_once" => {
            let mut obj = Map::new();

            obj.insert("behavior".to_string(), Value::String("allow".to_string()));
            obj.insert("updatedInput".to_string(), input.clone());

            if !tool_use_id.is_empty() {
                obj.insert(
                    "toolUseID".to_string(),
                    Value::String(tool_use_id.to_string()),
                );
            }

            Value::Object(obj)
        }
        PermissionDecision::Selected { .. } => json!({
            "behavior": "deny",
            "message": "User denied tool execution.",
            "toolUseID": tool_use_id,
        }),
        PermissionDecision::Cancelled => json!({
            "behavior": "deny",
            "message": "Permission request was cancelled.",
            "toolUseID": tool_use_id,
        }),
    }
}

pub fn parse_ask_user_question_prompt(
    input: &Value,
    tool_use_id: &str,
) -> Option<(QuestionPrompt, Vec<AskQuestionSpec>)> {
    let raw_questions = input.get("questions").and_then(Value::as_array)?;

    if raw_questions.is_empty() {
        return None;
    }

    let mut specs = Vec::new();
    let mut fields = Vec::new();

    for (index, raw_entry) in raw_questions.iter().enumerate() {
        let Some(entry) = raw_entry.as_object() else {
            continue;
        };

        let Some(question_text) = entry
            .get("question")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            continue;
        };

        let header = entry
            .get("header")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let multi_select = entry
            .get("multiSelect")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut parsed_opts = Vec::new();
        let mut question_opts = Vec::new();

        if let Some(raw_opts) = entry.get("options").and_then(Value::as_array) {
            for (opt_idx, raw_opt) in raw_opts.iter().enumerate() {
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

                let opt_id = format!("opt_{opt_idx}");

                parsed_opts.push((opt_id.clone(), label.to_string()));

                question_opts.push(QuestionOption {
                    id: opt_id,
                    label: label.to_string(),
                    description: opt_obj
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    recommended: None,
                });
            }
        }

        let field_id = format!("q_{index}");

        let input_kind = if question_opts.is_empty() {
            QuestionFieldKind::Text
        } else if multi_select {
            QuestionFieldKind::MultiSelect
        } else {
            QuestionFieldKind::SingleSelect
        };

        specs.push(AskQuestionSpec {
            id: field_id.clone(),
            question_text: question_text.to_string(),
            multi_select,
            options: parsed_opts,
        });

        fields.push(QuestionField {
            id: field_id,
            header,
            prompt: question_text.to_string(),
            input_kind,
            options: question_opts,
            required: true,
            allow_other: true,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        });
    }

    if specs.is_empty() {
        return None;
    }

    let prompt = QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
        tool_call_id: (!tool_use_id.is_empty()).then(|| ToolCallId::from(tool_use_id)),
        message: None,
        questions: fields,
        subagent_id: None,
        subagent_label: None,
    };

    Some((prompt, specs))
}

pub fn build_ask_user_question_response_payload(
    decision: QuestionDecision,
    input: &Value,
    specs: &[AskQuestionSpec],
    tool_use_id: &str,
) -> Value {
    match decision {
        QuestionDecision::Accepted { answers } => {
            let mut mapped_answers = Map::new();

            for spec in specs {
                if let Some(raw_val) = answers.get(&spec.id) {
                    let text = resolve_ask_answer_text(raw_val, spec);

                    if !text.is_empty() {
                        mapped_answers.insert(spec.question_text.clone(), Value::String(text));
                    }
                }
            }

            let mut updated_input = input.as_object().cloned().unwrap_or_default();

            updated_input.insert("answers".to_string(), Value::Object(mapped_answers));

            json!({
                "behavior": "allow",
                "updatedInput": Value::Object(updated_input),
                "toolUseID": tool_use_id,
            })
        }
        QuestionDecision::Declined => json!({
            "behavior": "deny",
            "message": "User declined to answer the question.",
            "toolUseID": tool_use_id,
        }),
        QuestionDecision::Cancelled => json!({
            "behavior": "deny",
            "message": "Question was cancelled.",
            "toolUseID": tool_use_id,
        }),
    }
}

pub fn parse_claude_elicitation_request(request_obj: &Map<String, Value>) -> ClaudeElicitation {
    let mode = request_obj
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("form");

    let message = request_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if mode == "url" {
        let Some(url) = request_obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            return ClaudeElicitation::Unsupported;
        };

        let Some(display_host) = validate_http_url_host(url) else {
            return ClaudeElicitation::Unsupported;
        };

        let elicitation_id = request_obj
            .get("elicitationId")
            .or_else(|| request_obj.get("elicitation_id"))
            .and_then(Value::as_str)
            .filter(|val| !val.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        return ClaudeElicitation::Url(UrlPrompt {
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

    let Some(schema) = request_obj
        .get("requestedSchema")
        .or_else(|| request_obj.get("requested_schema"))
    else {
        return ClaudeElicitation::Unsupported;
    };

    let fields = parse_form_schema_fields(schema);

    if fields.is_empty() {
        return ClaudeElicitation::Unsupported;
    }

    ClaudeElicitation::Form(QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
        tool_call_id: None,
        message: (!message.trim().is_empty()).then_some(message),
        questions: fields,
        subagent_id: None,
        subagent_label: None,
    })
}

pub fn build_claude_question_elicitation_response(decision: QuestionDecision) -> Value {
    match decision {
        QuestionDecision::Accepted { answers } => {
            let content: Map<String, Value> = answers.into_iter().collect();

            json!({
                "action": "accept",
                "content": Value::Object(content),
            })
        }
        QuestionDecision::Declined => json!({ "action": "decline" }),
        QuestionDecision::Cancelled => json!({ "action": "cancel" }),
    }
}

pub fn build_claude_url_elicitation_response(decision: UrlDecision) -> Value {
    match decision {
        UrlDecision::Accepted => json!({ "action": "accept" }),
        UrlDecision::Declined => json!({ "action": "decline" }),
        UrlDecision::Cancelled => json!({ "action": "cancel" }),
    }
}

pub fn build_control_response_success(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": response,
        }
    })
}

pub fn build_control_response_error(request_id: &str, error: &str) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": request_id,
            "error": error,
        }
    })
}

fn resolve_ask_answer_text(raw: &Value, spec: &AskQuestionSpec) -> String {
    let map_id = |token: &str| -> String {
        spec.options
            .iter()
            .find(|(opt_id, _)| opt_id == token)
            .map(|(_, label)| label.clone())
            .unwrap_or_else(|| token.to_string())
    };

    match raw {
        Value::String(text) => map_id(text.trim()),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| map_id(item.trim()))
                .filter(|val| !val.is_empty())
                .collect();

            if spec.multi_select {
                parts.join(", ")
            } else {
                parts.into_iter().next().unwrap_or_default()
            }
        }
        other => other.to_string(),
    }
}

fn extract_claude_tool_diffs(tool_name: &str, tool_use_result: Option<&Value>) -> Vec<ToolDiff> {
    let Some(result) = tool_use_result.and_then(Value::as_object) else {
        return Vec::new();
    };

    match tool_name.to_ascii_lowercase().as_str() {
        "edit" | "multiedit" => {
            let file_path = result
                .get("filePath")
                .or_else(|| result.get("file_path"))
                .and_then(Value::as_str);

            let old_string = result.get("oldString").and_then(Value::as_str);
            let new_string = result.get("newString").and_then(Value::as_str);
            let original_file = result.get("originalFile").and_then(Value::as_str);

            let replace_all = result
                .get("replaceAll")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let (Some(path), Some(old_str), Some(new_str)) = (file_path, old_string, new_string)
            else {
                return Vec::new();
            };

            if let Some(orig) = original_file
                && orig.len() <= MAX_RAW_DIFF_INPUT_BYTES
                && !old_str.is_empty()
                && orig.contains(old_str)
            {
                let updated = if replace_all {
                    orig.replace(old_str, new_str)
                } else {
                    orig.replacen(old_str, new_str, 1)
                };

                return build_tool_diff(path, Some(orig), &updated)
                    .into_iter()
                    .collect();
            }

            build_tool_diff(path, Some(old_str), new_str)
                .into_iter()
                .collect()
        }
        "write" => {
            let file_path = result
                .get("filePath")
                .or_else(|| result.get("file_path"))
                .and_then(Value::as_str);

            let content = result.get("content").and_then(Value::as_str);
            let original_file = result.get("originalFile").and_then(Value::as_str);

            let (Some(path), Some(new_text)) = (file_path, content) else {
                return Vec::new();
            };

            build_tool_diff(path, original_file, new_text)
                .into_iter()
                .collect()
        }
        "notebookedit" => {
            let file_path = result.get("notebook_path").and_then(Value::as_str);
            let new_source = result.get("new_source").and_then(Value::as_str);
            let old_source = result.get("old_source").and_then(Value::as_str);

            let (Some(path), Some(new_text)) = (file_path, new_source) else {
                return Vec::new();
            };

            build_tool_diff(path, old_source, new_text)
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}

fn build_tool_diff(raw_path: &str, raw_old: Option<&str>, raw_new: &str) -> Option<ToolDiff> {
    let path = raw_path.trim();

    if path.is_empty() {
        return None;
    }

    Some(build_precomputed_tool_diff(
        path.to_string(),
        raw_old,
        raw_new,
        None,
        false,
    ))
}

fn extract_text_from_tool_result_content(content: Option<&Value>) -> Option<String> {
    match content {
        Some(Value::String(text)) => {
            let trimmed = text.trim();

            (!trimmed.is_empty()).then(|| truncate_chars(trimmed, MAX_TOOL_OUTPUT_CHARS))
        }
        Some(Value::Array(entries)) => {
            let mut parts = Vec::new();

            for entry in entries {
                if let Some(obj) = entry.as_object()
                    && obj.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = obj.get("text").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    parts.push(text.to_string());
                }
            }

            if parts.is_empty() {
                None
            } else {
                Some(truncate_chars(&parts.join("\n"), MAX_TOOL_OUTPUT_CHARS))
            }
        }
        _ => None,
    }
}

fn parse_form_schema_fields(schema: &Value) -> Vec<QuestionField> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };

    let required_keys: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut fields = Vec::new();

    for (field_id, raw_schema) in props {
        let Some(obj) = raw_schema.as_object() else {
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
            "boolean" => (QuestionFieldKind::Boolean, Vec::new()),
            "integer" => (QuestionFieldKind::Integer, Vec::new()),
            "number" => (QuestionFieldKind::Number, Vec::new()),
            "array" => {
                let choices = obj
                    .get("items")
                    .and_then(Value::as_object)
                    .map(extract_enum_options)
                    .unwrap_or_default();

                (QuestionFieldKind::MultiSelect, choices)
            }
            _ => {
                let choices = extract_enum_options(obj);

                if choices.is_empty() {
                    (QuestionFieldKind::Text, Vec::new())
                } else {
                    (QuestionFieldKind::SingleSelect, choices)
                }
            }
        };

        fields.push(QuestionField {
            id: field_id.clone(),
            header,
            prompt,
            input_kind,
            options,
            required: required_keys.contains(&field_id.as_str()),
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        });
    }

    fold_optional_freeform_fields(fields)
}

fn extract_enum_options(obj: &Map<String, Value>) -> Vec<QuestionOption> {
    let Some(values) = obj.get("enum").and_then(Value::as_array) else {
        return Vec::new();
    };

    values
        .iter()
        .filter_map(Value::as_str)
        .map(|val| QuestionOption {
            id: val.to_string(),
            label: val.to_string(),
            description: None,
            recommended: None,
        })
        .collect()
}

fn normalize_anthropic_image_media_type(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/png" => Some("image/png"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

fn validate_http_url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;

    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");

    let host = if host_port.starts_with('[') {
        host_port.split(']').next().map(|h| format!("{h}]"))?
    } else {
        host_port.split(':').next()?.to_string()
    };

    if host.trim().is_empty() {
        None
    } else {
        Some(host)
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    text.chars().take(max_chars).collect()
}

pub fn build_claude_cli_args(
    mode: ClaudeStartMode<'_>,
    permission_mode: &str,
    allow_bypass_permissions: bool,
    mcp_config_json: Option<&str>,
    additional_dirs: &[String],
    extra_args: &[String],
) -> Vec<String> {
    let mut args = vec![
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--include-partial-messages".to_string(),
        "--replay-user-messages".to_string(),
        "--permission-prompt-tool=stdio".to_string(),
        "--permission-mode".to_string(),
        permission_mode.to_string(),
    ];

    if allow_bypass_permissions {
        args.push("--allow-dangerously-skip-permissions".to_string());
    }

    if let Some(mcp_json) = mcp_config_json {
        args.push("--mcp-config".to_string());
        args.push(mcp_json.to_string());
    }

    for dir in additional_dirs {
        let trimmed = dir.trim();

        if !trimmed.is_empty() {
            args.push("--add-dir".to_string());
            args.push(trimmed.to_string());
        }
    }

    match mode {
        ClaudeStartMode::New { session_id } => {
            args.push("--session-id".to_string());
            args.push(session_id.to_string());
        }
        ClaudeStartMode::Resume { session_id } => {
            args.push("--resume".to_string());
            args.push(session_id.to_string());
        }
        ClaudeStartMode::Fork { source_session_id } => {
            args.push("--resume".to_string());
            args.push(source_session_id.to_string());
            args.push("--fork-session".to_string());
        }
        ClaudeStartMode::ResumeAt {
            source_session_id,
            resume_session_at,
        } => {
            args.push("--resume".to_string());
            args.push(source_session_id.to_string());
            args.push("--resume-session-at".to_string());
            args.push(resume_session_at.to_string());
            args.push("--fork-session".to_string());
        }
    }

    for extra in extra_args {
        if !extra.trim().is_empty() {
            args.push(extra.clone());
        }
    }

    args
}

pub enum ClaudeStartMode<'a> {
    New {
        session_id: &'a str,
    },
    Resume {
        session_id: &'a str,
    },
    Fork {
        source_session_id: &'a str,
    },
    ResumeAt {
        source_session_id: &'a str,
        resume_session_at: &'a str,
    },
}

pub fn parse_commands_list(raw: Option<&Value>) -> Vec<SlashCommand> {
    parse_commands_list_with_kind(raw, SlashCommandKind::Command)
}

pub fn parse_commands_list_with_kind(
    raw: Option<&Value>,
    default_kind: SlashCommandKind,
) -> Vec<SlashCommand> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| match entry {
            Value::String(raw_name) => {
                let name = raw_name.trim().trim_start_matches('/').trim();

                if name.is_empty() {
                    return None;
                }

                Some(SlashCommand {
                    name: name.to_string(),
                    description: String::new(),
                    kind: default_kind,
                    argument_hint: None,
                    path: None,
                })
            }
            Value::Object(obj) => {
                let raw_name = obj.get("name").and_then(Value::as_str)?;
                let name = raw_name.trim().trim_start_matches('/').trim();

                if name.is_empty() {
                    return None;
                }

                let description = obj
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();

                let argument_hint = obj
                    .get("argumentHint")
                    .or_else(|| obj.get("argument_hint"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .map(str::to_string);

                let kind = match obj
                    .get("kind")
                    .or_else(|| obj.get("type"))
                    .and_then(Value::as_str)
                {
                    Some("skill") => SlashCommandKind::Skill,
                    Some("command") => SlashCommandKind::Command,
                    _ => default_kind,
                };

                let path = obj
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .map(str::to_string);

                Some(SlashCommand {
                    name: name.to_string(),
                    description,
                    kind,
                    argument_hint,
                    path,
                })
            }
            _ => None,
        })
        .collect()
}

/// Merges newly announced Claude commands or skills into the cached list without dropping
/// existing descriptions or argument hints when `system/init` sends name-only entries.
pub fn merge_claude_commands(
    existing: &[SlashCommand],
    incoming: &[SlashCommand],
) -> Vec<SlashCommand> {
    let mut merged = Vec::with_capacity(existing.len() + incoming.len());
    let mut index_by_key: HashMap<String, usize> = HashMap::new();

    for cmd in existing {
        let key = cmd.name.trim().trim_start_matches('/').to_ascii_lowercase();

        if key.is_empty() || index_by_key.contains_key(&key) {
            continue;
        }

        index_by_key.insert(key, merged.len());
        merged.push(cmd.clone());
    }

    for cmd in incoming {
        let key = cmd.name.trim().trim_start_matches('/').to_ascii_lowercase();

        if key.is_empty() {
            continue;
        }

        if let Some(&idx) = index_by_key.get(&key) {
            let slot = &mut merged[idx];

            if !cmd.description.trim().is_empty() {
                slot.description = cmd.description.clone();
            }

            if cmd.argument_hint.is_some() {
                slot.argument_hint = cmd.argument_hint.clone();
            }

            if cmd.path.is_some() {
                slot.path = cmd.path.clone();
            }

            if cmd.kind == SlashCommandKind::Skill {
                slot.kind = SlashCommandKind::Skill;
            }
        } else {
            index_by_key.insert(key, merged.len());
            merged.push(cmd.clone());
        }
    }

    merged
}

/// Replaces the cached Claude command list on `commands_changed`, preserving previously known
/// metadata when a retained entry arrives without description or argument hint.
pub fn replace_claude_commands(
    existing: &[SlashCommand],
    incoming: &[SlashCommand],
) -> Vec<SlashCommand> {
    let existing_by_key: HashMap<String, &SlashCommand> = existing
        .iter()
        .filter_map(|cmd| {
            let key = cmd.name.trim().trim_start_matches('/').to_ascii_lowercase();

            (!key.is_empty()).then_some((key, cmd))
        })
        .collect();

    let mut replaced = Vec::with_capacity(incoming.len());
    let mut index_by_key: HashMap<String, usize> = HashMap::new();

    for cmd in incoming {
        let key = cmd.name.trim().trim_start_matches('/').to_ascii_lowercase();

        if key.is_empty() {
            continue;
        }

        let mut next = cmd.clone();

        if let Some(prev) = existing_by_key.get(&key) {
            if next.description.trim().is_empty() && !prev.description.trim().is_empty() {
                next.description = prev.description.clone();
            }

            if next.argument_hint.is_none() {
                next.argument_hint = prev.argument_hint.clone();
            }

            if next.path.is_none() {
                next.path = prev.path.clone();
            }

            if next.kind == SlashCommandKind::Command && prev.kind == SlashCommandKind::Skill {
                next.kind = SlashCommandKind::Skill;
            }
        }

        if let Some(&idx) = index_by_key.get(&key) {
            replaced[idx] = next;
        } else {
            index_by_key.insert(key, replaced.len());
            replaced.push(next);
        }
    }

    replaced
}

pub fn apply_env_overrides(
    base: &mut BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
    unset_env: &[String],
    config_dir: Option<&str>,
) {
    apply_env_overrides_and_unsets(base, overrides, unset_env);

    if let Some(dir) = config_dir.map(str::trim).filter(|val| !val.is_empty()) {
        set_env_key(base, "CLAUDE_CONFIG_DIR", dir);
    }
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::SlashCommandKind;
    use serde_json::json;

    use super::{
        extract_claude_tool_diffs, merge_claude_commands, parse_commands_list,
        parse_commands_list_with_kind, replace_claude_commands,
    };

    #[test]
    fn parse_and_merge_claude_commands_preserves_descriptions_hints_and_skill_kinds() {
        let init_raw = json!([
            {
                "name": "/compact",
                "description": "Compact conversation history",
                "argumentHint": "[instructions]"
            },
            {
                "name": "commit",
                "description": "Create a conventional commit",
                "argument_hint": "[scope]"
            }
        ]);

        let init_commands = parse_commands_list(Some(&init_raw));

        assert_eq!(init_commands.len(), 2);
        assert_eq!(init_commands[0].name, "compact");
        assert_eq!(
            init_commands[0].argument_hint.as_deref(),
            Some("[instructions]")
        );
        assert_eq!(init_commands[1].argument_hint.as_deref(), Some("[scope]"));

        let system_init_cmds = parse_commands_list(Some(&json!(["compact", "review"])));

        let system_init_skills = parse_commands_list_with_kind(
            Some(&json!(["commit", "deploy"])),
            SlashCommandKind::Skill,
        );

        let merged = merge_claude_commands(&init_commands, &system_init_cmds);
        let merged = merge_claude_commands(&merged, &system_init_skills);

        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0].name, "compact");
        assert_eq!(merged[0].description, "Compact conversation history");
        assert_eq!(merged[0].argument_hint.as_deref(), Some("[instructions]"));
        assert_eq!(merged[0].kind, SlashCommandKind::Command);

        assert_eq!(merged[1].name, "commit");
        assert_eq!(merged[1].description, "Create a conventional commit");
        assert_eq!(merged[1].argument_hint.as_deref(), Some("[scope]"));
        assert_eq!(merged[1].kind, SlashCommandKind::Skill);

        assert_eq!(merged[2].name, "review");
        assert_eq!(merged[2].kind, SlashCommandKind::Command);

        assert_eq!(merged[3].name, "deploy");
        assert_eq!(merged[3].kind, SlashCommandKind::Skill);

        let refreshed = replace_claude_commands(
            &merged,
            &parse_commands_list(Some(
                &json!(["commit", { "name": "cost", "description": "Show cost" }]),
            )),
        );

        assert_eq!(refreshed.len(), 2);
        assert_eq!(refreshed[0].name, "commit");
        assert_eq!(refreshed[0].description, "Create a conventional commit");
        assert_eq!(refreshed[0].kind, SlashCommandKind::Skill);
        assert_eq!(refreshed[1].name, "cost");
        assert_eq!(refreshed[1].description, "Show cost");
    }

    #[test]
    fn extract_claude_edit_diff_preserves_line_numbers_on_large_files() {
        let mut lines = Vec::with_capacity(3_000);

        for idx in 1..=3_000 {
            lines.push(format!(
                "const ITEM_{idx:04}: &str = \"large_file_padding_for_claude_edit_{idx:04}\";"
            ));
        }

        let original_file = lines.join("\n");

        assert!(original_file.len() > 150_000);

        let old_str = lines[2_900].clone();
        let new_str = "const ITEM_2901: &str = \"patched_value\";";

        let payload = json!({
            "filePath": "src/large_claude.rs",
            "originalFile": original_file,
            "oldString": old_str,
            "newString": new_str,
            "replaceAll": false
        });

        let diffs = extract_claude_tool_diffs("Edit", Some(&payload));

        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].old_text, None);
        assert!(diffs[0].new_text.is_empty());
        assert_eq!(diffs[0].truncated, None);

        let pre = diffs[0]
            .precomputed
            .as_ref()
            .expect("precomputed hunks must exist");

        assert_eq!(pre.added, 1);
        assert_eq!(pre.deleted, 1);
        assert_eq!(pre.hunks.len(), 1);
        assert_eq!(pre.hunks[0].old_start, 2_898);
        assert!(
            pre.hunks[0]
                .lines
                .iter()
                .any(|l| l == "+const ITEM_2901: &str = \"patched_value\";")
        );
    }

    #[test]
    fn build_claude_permission_prompt_extracts_mcp_target() {
        use nmd_protocol::mcp::McpPermissionTarget;
        use serde_json::Map;

        use super::build_claude_permission_prompt;

        let req = Map::new();

        let prompt = build_claude_permission_prompt(
            "mcp__fastsh__run_batch",
            &json!({ "cmds": ["echo hi"] }),
            &req,
            "tu-mcp-1",
        );

        assert_eq!(
            prompt.mcp_target,
            Some(McpPermissionTarget {
                server_name: "fastsh".to_string(),
                tool_name: Some("run_batch".to_string()),
            })
        );

        let non_mcp =
            build_claude_permission_prompt("Bash", &json!({ "command": "ls" }), &req, "tu-bash-1");

        assert_eq!(non_mcp.mcp_target, None);
    }
}
