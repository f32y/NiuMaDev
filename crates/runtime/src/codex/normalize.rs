use std::collections::{BTreeMap, HashMap, HashSet};

use nmd_protocol::chat::{
    ChatConfigOption, ChatConfigOptionType, ConfigSelectOption, ContextUsage, PermissionOption,
    PermissionOptionKind, PermissionPrompt, PlanStep, PlanStepStatus, QuestionField,
    QuestionFieldKind, QuestionOption, QuestionPrompt, QuestionPromptSource, SlashCommand,
    SubagentStatus, ToolCallKind, ToolCallStatus, ToolDiff, ToolDiffChangeKind, ToolLocation,
    UrlPrompt,
};
use nmd_protocol::id::{SubagentId, ToolCallId};
use nmd_protocol::mcp::{McpServerConfig, McpTransportConfig};
use nmd_protocol::provider::{format_thought_level_label, thought_level_description};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::active_chat::now_ms;
use crate::agent_client::{
    InlineImageSource, LoadedSubagentHistory, PermissionDecision, PromptSubmission,
    QuestionDecision, SubagentDelta, ToolCallUpdateData, TranscriptEvent, TurnUsageMetricsSample,
    TurnUsageMetricsScope, UrlDecision, extract_inline_images_from_value,
};
use crate::diff_builder::build_precomputed_unified_diff;
use crate::mcp_approvals::format_mcp_tool_display;

pub const CODEX_FULL_ACCESS_UI_MODE: &str = "full-access";
pub const CODEX_DEFAULT_MODE_ID: &str = "auto";
pub const CODEX_BYPASS_PERMISSIONS_FLAG: &str = "--dangerously-bypass-approvals-and-sandbox";

const MAX_TOOL_OUTPUT_CHARS: usize = 128_000;
const MAX_RAW_INPUT_PREVIEW_CHARS: usize = 4_000;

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

pub enum CodexNormalizedServerRequest {
    Permission {
        prompt: PermissionPrompt,
        decision_map: BTreeMap<String, Value>,
        kind: CodexApprovalKind,
    },
    UserInput {
        prompt: QuestionPrompt,
        question_ids: Vec<String>,
    },
    McpElicitationForm(QuestionPrompt),
    McpElicitationUrl(UrlPrompt),
    Unsupported,
}

#[derive(Clone, Debug)]
pub enum CodexApprovalKind {
    CommandOrFile,
    Permissions { requested_permissions: Value },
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
        .map(|preset| ConfigSelectOption {
            value: preset.id.to_string(),
            name: preset.name.to_string(),
            description: Some(preset.description.to_string()),
            is_custom: None,
            is_favorite: None,
        })
        .collect();

    let mut options = vec![ChatConfigOption {
        id: "mode".to_string(),
        name: "Mode".to_string(),
        category: Some("mode".to_string()),
        description: None,
        option_type: ChatConfigOptionType::Select,
        current_value: snapshot.mode_id.clone(),
        options: mode_choices,
    }];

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
            .map(|m| ConfigSelectOption {
                value: m.slug.clone(),
                name: m.display_name.clone(),
                description: m.description.clone(),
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

        let active_model = matched_model.or(fallback_model);

        let custom_current_effort = snapshot
            .current_effort
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let supported_efforts: &[String] = active_model
            .map(|m| m.supported_efforts.as_slice())
            .unwrap_or(&[]);

        if !supported_efforts.is_empty() || custom_current_effort.is_some() {
            let mut effort_choices: Vec<ConfigSelectOption> = supported_efforts
                .iter()
                .map(|effort| ConfigSelectOption {
                    value: effort.clone(),
                    name: format_thought_level_label(effort),
                    description: thought_level_description(effort).map(str::to_string),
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
                .or_else(|| active_model.and_then(|m| m.default_effort.clone()))
                .or_else(|| supported_efforts.first().cloned())
                .unwrap_or_default();

            options.push(ChatConfigOption {
                id: "thought_level".to_string(),
                name: "Reasoning".to_string(),
                category: Some("thought_level".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: current_effort,
                options: effort_choices,
            });
        }
    }

    options
}

pub fn normalize_codex_skills(response: &Value) -> Vec<SlashCommand> {
    let mut skills = Vec::new();
    let mut seen = HashSet::new();

    let mut push_skill_entry = |item: &Value| {
        let Some(obj) = item.as_object() else {
            return;
        };

        if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
            return;
        }

        let Some(raw_name) = obj.get("name").and_then(Value::as_str) else {
            return;
        };

        let name = raw_name.trim().trim_start_matches(['/', '$']).trim();

        if name.is_empty() {
            return;
        }

        let key = name.to_ascii_lowercase();

        if !seen.insert(key) {
            return;
        }

        let description = obj
            .get("shortDescription")
            .or_else(|| obj.get("short_description"))
            .or_else(|| {
                obj.get("interface").and_then(|iface| {
                    iface
                        .get("shortDescription")
                        .or_else(|| iface.get("short_description"))
                })
            })
            .or_else(|| obj.get("description"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        let path = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        skills.push(SlashCommand::skill(name, description, path));
    };

    if let Some(entries) = response.get("data").and_then(Value::as_array) {
        for entry in entries {
            if let Some(entry_skills) = entry.get("skills").and_then(Value::as_array) {
                for item in entry_skills {
                    push_skill_entry(item);
                }
            }
        }
    } else if let Some(direct_skills) = response.get("skills").and_then(Value::as_array) {
        for item in direct_skills {
            push_skill_entry(item);
        }
    }

    skills
}

fn is_valid_codex_skill_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '(' | '[' | '{' | '"' | '\'' | ':' | ',' | '，' | '、' | '（' | '：'
        )
}

fn lookup_codex_skill<'a>(
    raw_token: &str,
    skills_by_name: &'a HashMap<String, SlashCommand>,
) -> Option<&'a SlashCommand> {
    if raw_token.is_empty() {
        return None;
    }

    let direct_key = raw_token.to_ascii_lowercase();

    if let Some(skill) = skills_by_name.get(&direct_key) {
        return Some(skill);
    }

    let trimmed = raw_token.trim_end_matches(|ch: char| {
        matches!(
            ch,
            ',' | '.'
                | ';'
                | ':'
                | ')'
                | ']'
                | '}'
                | '?'
                | '!'
                | '"'
                | '\''
                | '，'
                | '。'
                | '、'
                | '）'
                | '：'
                | '；'
                | '！'
                | '？'
        )
    });

    if trimmed.is_empty() || trimmed.len() == raw_token.len() {
        return None;
    }

    skills_by_name.get(&trimmed.to_ascii_lowercase())
}

fn push_codex_skill_input(
    skill: &SlashCommand,
    seen: &mut HashSet<String>,
    skill_inputs: &mut Vec<Value>,
) {
    let Some(path) = skill
        .path
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty())
    else {
        return;
    };

    let dedupe_key = format!("{}::{}", skill.name.to_ascii_lowercase(), path);

    if seen.insert(dedupe_key) {
        skill_inputs.push(json!({
            "type": "skill",
            "name": skill.name,
            "path": path,
        }));
    }
}

pub fn extract_codex_skill_inputs(
    text: &str,
    skills_by_name: &HashMap<String, SlashCommand>,
) -> (String, Vec<Value>) {
    if text.is_empty() || skills_by_name.is_empty() {
        return (text.to_string(), Vec::new());
    }

    let mut normalized_text = text.to_string();
    let mut skill_inputs = Vec::new();
    let mut seen = HashSet::new();

    // Normalize a manually typed leading `/skill-name` to `$skill-name` so Codex activates it.
    let leading_ws = normalized_text.len() - normalized_text.trim_start_matches([' ', '\t']).len();
    let trimmed_start = &normalized_text[leading_ws..];

    if let Some(after_slash) = trimmed_start.strip_prefix('/') {
        let token_len = after_slash
            .find(char::is_whitespace)
            .unwrap_or(after_slash.len());

        let token = &after_slash[..token_len];

        if let Some(skill) = lookup_codex_skill(token, skills_by_name) {
            normalized_text.replace_range(leading_ws..leading_ws + 1, "$");

            push_codex_skill_input(skill, &mut seen, &mut skill_inputs);
        }
    }

    let mut search_from = 0usize;

    while let Some(rel_idx) = normalized_text[search_from..].find('$') {
        let dollar_idx = search_from + rel_idx;
        let after_dollar = &normalized_text[dollar_idx + 1..];

        let boundary_ok = dollar_idx == 0
            || normalized_text[..dollar_idx]
                .chars()
                .next_back()
                .is_some_and(is_valid_codex_skill_boundary);

        if boundary_ok && !after_dollar.is_empty() {
            let token_len = after_dollar
                .find(char::is_whitespace)
                .unwrap_or(after_dollar.len());

            let raw_token = &after_dollar[..token_len];

            if let Some(skill) = lookup_codex_skill(raw_token, skills_by_name) {
                push_codex_skill_input(skill, &mut seen, &mut skill_inputs);
            }
        }

        search_from = dollar_idx + 1;
    }

    (normalized_text, skill_inputs)
}

pub fn map_prompt_to_codex_inputs(
    submission: &PromptSubmission,
    skills_by_name: &HashMap<String, SlashCommand>,
) -> Vec<Value> {
    let (resolved_text, skill_inputs) =
        extract_codex_skill_inputs(&submission.text, skills_by_name);

    let mut inputs = Vec::new();

    if !resolved_text.is_empty() {
        inputs.push(json!({
            "type": "text",
            "text": resolved_text,
            "text_elements": [],
        }));
    }

    for image in &submission.images {
        if !image.base64_data.is_empty() {
            let data_url = format!("data:{};base64,{}", image.media_type, image.base64_data);

            inputs.push(json!({
                "type": "image",
                "url": data_url,
            }));
        }
    }

    for reference in &submission.references {
        let path = if reference.absolute_path.is_empty() {
            &reference.relative_path
        } else {
            &reference.absolute_path
        };

        inputs.push(json!({
            "type": "mention",
            "name": reference.relative_path,
            "path": path,
        }));
    }

    inputs.extend(skill_inputs);

    inputs
}

pub fn map_mcp_servers_to_codex_config(servers: &[McpServerConfig]) -> Option<Value> {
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

                obj.insert("url".to_string(), Value::String(url.clone()));

                if !headers.is_empty() {
                    let mut hdrs = Map::new();

                    for item in headers {
                        hdrs.insert(item.name.clone(), Value::String(item.value.clone()));
                    }

                    obj.insert("http_headers".to_string(), Value::Object(hdrs));
                }

                Value::Object(obj)
            }
            McpTransportConfig::Stdio { command, args, env } => {
                let mut obj = Map::new();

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
            McpTransportConfig::Sse { .. } => continue,
        };

        map.insert(name.to_string(), entry);
    }

    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

pub fn extract_codex_thread_id(params: &Value) -> Option<String> {
    let obj = params.as_object()?;

    for key in ["threadId", "thread_id", "conversationId"] {
        if let Some(id) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(id.to_string());
        }
    }

    obj.get("thread")
        .and_then(Value::as_object)
        .and_then(|thread| thread.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

pub fn extract_codex_parent_thread_id(params: &Value) -> Option<String> {
    let obj = params.as_object()?;

    for key in ["parentThreadId", "parent_thread_id"] {
        if let Some(id) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(id.to_string());
        }
    }

    let thread = obj.get("thread").and_then(Value::as_object)?;

    for key in ["parentThreadId", "parent_thread_id"] {
        if let Some(id) = thread
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(id.to_string());
        }
    }

    let source = thread.get("source").and_then(Value::as_object)?;

    let sub_agent = source
        .get("subAgent")
        .or_else(|| source.get("sub_agent"))
        .and_then(Value::as_object)?;

    let spawn = sub_agent
        .get("thread_spawn")
        .or_else(|| sub_agent.get("threadSpawn"))
        .and_then(Value::as_object)?;

    for key in ["parent_thread_id", "parentThreadId"] {
        if let Some(id) = spawn
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(id.to_string());
        }
    }

    None
}

pub fn extract_codex_subagent_total_tokens(token_usage: &Value) -> Option<u64> {
    let obj = token_usage.as_object()?;

    for section in ["total", "last"] {
        if let Some(total) = obj
            .get(section)
            .and_then(Value::as_object)
            .and_then(|entry| entry.get("totalTokens"))
            .and_then(Value::as_u64)
            .filter(|&val| val > 0)
        {
            return Some(total);
        }
    }

    None
}

pub fn parse_version_from_user_agent(user_agent: &str) -> Option<String> {
    let (_, after_slash) = user_agent.split_once('/')?;

    let version = after_slash
        .split(|c: char| c.is_whitespace() || c == ')')
        .next()?
        .trim();

    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

pub fn is_codex_auth_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();

    lower.contains("unauthorized")
        || lower.contains("401")
        || lower.contains("authentication")
        || lower.contains("not authenticated")
        || lower.contains("not logged in")
        || lower.contains("login required")
        || lower.contains("token expired")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
        || lower.contains("missing bearer")
        || lower.contains("auth required")
        || lower.contains("openai_api_key")
        || lower.contains("codex login")
        || lower.contains("sign in")
}

pub fn normalize_codex_plan_steps(raw: Option<&Value>) -> Vec<PlanStep> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;

            let content = obj
                .get("step")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)?
                .trim();

            if content.is_empty() {
                return None;
            }

            let status = match obj.get("status").and_then(Value::as_str) {
                Some("inProgress" | "in_progress") => PlanStepStatus::InProgress,
                Some("completed") => PlanStepStatus::Completed,
                _ => PlanStepStatus::Pending,
            };

            Some(PlanStep {
                content: content.to_string(),
                status,
                priority: None,
            })
        })
        .collect()
}

pub fn extract_codex_context_usage(token_usage: &Value) -> Option<ContextUsage> {
    let obj = token_usage.as_object()?;

    let window = obj
        .get("modelContextWindow")
        .and_then(Value::as_u64)
        .filter(|&val| val > 0)
        .unwrap_or(200_000);

    let used = obj
        .get("last")
        .or_else(|| obj.get("total"))
        .and_then(Value::as_object)
        .and_then(|entry| entry.get("totalTokens"))
        .and_then(Value::as_u64)?;

    if used == 0 {
        return None;
    }

    Some(ContextUsage {
        used_tokens: used,
        window_tokens: window,
    })
}

pub fn extract_codex_turn_usage_metrics(token_usage: &Value) -> Option<TurnUsageMetricsSample> {
    let obj = token_usage.as_object()?;
    let last = obj.get("last").and_then(Value::as_object);
    let total = obj.get("total").and_then(Value::as_object);

    let last_input = last.and_then(|entry| codex_u64(entry.get("inputTokens")));
    let last_cached_read = last.and_then(|entry| codex_u64(entry.get("cachedInputTokens")));
    let last_cache_write = last.and_then(|entry| codex_u64(entry.get("cacheWriteInputTokens")));
    let raw_last_output = last.and_then(|entry| codex_u64(entry.get("outputTokens")));

    let last_reasoning_output =
        last.and_then(|entry| codex_u64(entry.get("reasoningOutputTokens")));

    let last_output = match (raw_last_output, last_reasoning_output) {
        (Some(val), _) if val > 0 => Some(val),
        (_, Some(reasoning)) if reasoning > 0 => Some(reasoning),
        (raw, _) => raw,
    };

    let total_output = total.and_then(|entry| codex_u64(entry.get("outputTokens")));

    let total_reasoning_output =
        total.and_then(|entry| codex_u64(entry.get("reasoningOutputTokens")));

    let cumulative_output_tokens = match (total_output, total_reasoning_output) {
        (Some(val), _) if val > 0 => Some(val),
        (_, Some(reasoning)) if reasoning > 0 => Some(reasoning),
        (raw, _) => raw,
    };

    // OpenAI/Codex `inputTokens` includes cached input tokens; guard defensively in case a
    // compatible endpoint reports them separately.
    let total_input_tokens =
        if last_input.is_some() || last_cached_read.is_some() || last_cache_write.is_some() {
            Some(
                last_input.unwrap_or(0).max(
                    last_cached_read
                        .unwrap_or(0)
                        .saturating_add(last_cache_write.unwrap_or(0)),
                ),
            )
        } else {
            None
        };

    if total_input_tokens.is_none() && last_output.is_none() && cumulative_output_tokens.is_none() {
        return None;
    }

    Some(TurnUsageMetricsSample {
        scope: TurnUsageMetricsScope::Step,
        call_id: None,
        total_input_tokens,
        cached_read_tokens: last_cached_read,
        cache_write_tokens: last_cache_write,
        output_tokens: last_output,
        cumulative_output_tokens,
        thought_tokens: last_reasoning_output,
        api_ttft_ms: None,
    })
}

fn codex_u64(value: Option<&Value>) -> Option<u64> {
    let raw = value?;

    if let Some(int) = raw.as_u64() {
        return Some(int);
    }

    raw.as_f64()
        .filter(|val| val.is_finite() && *val >= 0.0)
        .map(|val| val.trunc() as u64)
}

pub fn normalize_codex_item_started_event(item: &Map<String, Value>) -> Option<TranscriptEvent> {
    let item_id = item.get("id").and_then(Value::as_str)?;
    let item_type = item.get("type").and_then(Value::as_str)?;

    match item_type {
        "commandExecution" => {
            let raw_command = item.get("command").and_then(Value::as_str).map(str::trim);
            let command = raw_command.filter(|val| !val.is_empty());

            let title = format!(
                "Run {}",
                truncate_chars(command.unwrap_or("shell command"), 80)
            );

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: "commandExecution".to_string(),
                title,
                tool_kind: ToolCallKind::Execute,
                status: map_codex_item_status(item.get("status").and_then(Value::as_str)),
                locations: Vec::new(),
                input_text: command.map(|cmd| truncate_chars(cmd, 4_096)),
            })
        }
        "fileChange" => {
            let locations = extract_file_change_locations(item.get("changes"));

            let title = locations
                .first()
                .map(|loc| format!("Edit {}", loc.path))
                .unwrap_or_else(|| "Edit files".to_string());

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: "fileChange".to_string(),
                title,
                tool_kind: ToolCallKind::Edit,
                status: map_codex_item_status(item.get("status").and_then(Value::as_str)),
                locations,
                input_text: None,
            })
        }
        "mcpToolCall" => {
            let server = item.get("server").and_then(Value::as_str).unwrap_or("mcp");
            let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
            let qualified = format!("{server}__{tool}");
            let formatted = format_mcp_tool_display(server, Some(tool), item.get("arguments"));

            let title = if formatted.title.is_empty() {
                qualified.clone()
            } else {
                formatted.title
            };

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: qualified,
                title,
                tool_kind: ToolCallKind::Other,
                status: map_codex_item_status(item.get("status").and_then(Value::as_str)),
                locations: Vec::new(),
                input_text: formatted.input_text,
            })
        }
        "webSearch" => {
            let query = item.get("query").and_then(Value::as_str).unwrap_or("");

            let title = if query.is_empty() {
                "Web search".to_string()
            } else {
                format!("Search: {}", truncate_chars(query, 80))
            };

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: "webSearch".to_string(),
                title,
                tool_kind: ToolCallKind::Fetch,
                status: ToolCallStatus::InProgress,
                locations: Vec::new(),
                input_text: None,
            })
        }
        "imageView" => {
            let path = item.get("path").and_then(Value::as_str).unwrap_or("");

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: "imageView".to_string(),
                title: format!("View {path}"),
                tool_kind: ToolCallKind::Read,
                status: ToolCallStatus::InProgress,
                locations: if path.is_empty() {
                    Vec::new()
                } else {
                    vec![ToolLocation {
                        path: path.to_string(),
                        line: None,
                    }]
                },
                input_text: None,
            })
        }
        _ => None,
    }
}

pub fn normalize_codex_item_completed_event(
    item: &Map<String, Value>,
    buffered_command_output: Option<String>,
) -> Option<TranscriptEvent> {
    let item_id = item.get("id").and_then(Value::as_str)?;
    let item_type = item.get("type").and_then(Value::as_str)?;

    match item_type {
        "commandExecution" => {
            let status = map_codex_item_status(item.get("status").and_then(Value::as_str));

            let exit_code = item
                .get("exitCode")
                .and_then(Value::as_i64)
                .and_then(|val| i32::try_from(val).ok());

            let output = item
                .get("aggregatedOutput")
                .and_then(Value::as_str)
                .filter(|val| !val.is_empty())
                .map(|val| truncate_chars(val, MAX_TOOL_OUTPUT_CHARS))
                .or(buffered_command_output);

            Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from(item_id),
                name: Some("commandExecution".to_string()),
                title: None,
                tool_kind: Some(ToolCallKind::Execute),
                status: Some(status),
                locations: Vec::new(),
                diffs: Vec::new(),
                images: Vec::new(),
                input_text: None,
                output_text: output,
                exit_code,
            }))
        }
        "fileChange" => {
            let status = map_codex_item_status(item.get("status").and_then(Value::as_str));
            let diffs = extract_file_change_diffs(item.get("changes"));
            let locations = extract_file_change_locations(item.get("changes"));

            Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from(item_id),
                name: Some("fileChange".to_string()),
                title: None,
                tool_kind: Some(ToolCallKind::Edit),
                status: Some(status),
                locations,
                diffs,
                images: Vec::new(),
                input_text: None,
                output_text: None,
                exit_code: None,
            }))
        }
        "mcpToolCall" => {
            let server = item.get("server").and_then(Value::as_str).unwrap_or("mcp");
            let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
            let qualified = format!("{server}__{tool}");
            let status = map_codex_item_status(item.get("status").and_then(Value::as_str));
            let formatted = format_mcp_tool_display(server, Some(tool), item.get("arguments"));
            let output_text = extract_mcp_tool_result_text(item.get("result"), item.get("error"));

            let images = extract_inline_images_from_value(
                item.get("result")
                    .and_then(Value::as_object)
                    .and_then(|res| res.get("content")),
            );

            Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from(item_id),
                name: Some(qualified),
                title: (!formatted.title.is_empty()).then_some(formatted.title),
                tool_kind: Some(ToolCallKind::Other),
                status: Some(status),
                locations: Vec::new(),
                diffs: Vec::new(),
                images,
                input_text: formatted.input_text,
                output_text,
                exit_code: None,
            }))
        }
        "webSearch" => Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
            tool_call_id: ToolCallId::from(item_id),
            name: Some(item_type.to_string()),
            title: None,
            tool_kind: None,
            status: Some(ToolCallStatus::Completed),
            locations: Vec::new(),
            diffs: Vec::new(),
            images: Vec::new(),
            input_text: None,
            output_text: None,
            exit_code: None,
        })),
        "imageView" => {
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty());

            let locations = path
                .map(|p| {
                    vec![ToolLocation {
                        path: p.to_string(),
                        line: None,
                    }]
                })
                .unwrap_or_default();

            let images = path
                .map(|p| {
                    vec![InlineImageSource::LocalFile {
                        path: p.to_string(),
                    }]
                })
                .unwrap_or_default();

            Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from(item_id),
                name: Some(item_type.to_string()),
                title: None,
                tool_kind: Some(ToolCallKind::Read),
                status: Some(ToolCallStatus::Completed),
                locations,
                diffs: Vec::new(),
                images,
                input_text: None,
                output_text: None,
                exit_code: None,
            }))
        }
        _ => None,
    }
}

pub fn is_codex_subagent_item_type(item_type: &str) -> bool {
    matches!(item_type, "collabAgentToolCall" | "subAgentActivity")
}

pub fn map_codex_subagent_status(raw: &str) -> Option<SubagentStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pendinginit" | "pending_init" | "pending" => Some(SubagentStatus::Pending),
        "inprogress" | "in_progress" | "running" | "active" => Some(SubagentStatus::Running),
        "idle" | "waiting" | "paused" => Some(SubagentStatus::Idle),
        "completed" | "done" | "succeeded" => Some(SubagentStatus::Completed),
        "failed" | "errored" | "error" => Some(SubagentStatus::Failed),
        "stopped" | "shutdown" | "interrupted" | "cancelled" | "canceled" | "declined"
        | "closed" => Some(SubagentStatus::Stopped),
        _ => None,
    }
}

pub fn normalize_codex_collab_subagent_deltas(
    item: &Map<String, Value>,
    phase_completed: bool,
    parent_subagent_id: Option<SubagentId>,
) -> Vec<SubagentDelta> {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

    if !is_codex_subagent_item_type(item_type) {
        return Vec::new();
    }

    let tool_name = item
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    let agents_states = item.get("agentsStates").and_then(Value::as_object);

    let mut receiver_ids: Vec<String> = Vec::new();

    if let Some(single) = item.get("agentThreadId").and_then(Value::as_str) {
        push_unique_non_empty(&mut receiver_ids, single);
    }

    if let Some(receivers) = item.get("receiverThreadIds").and_then(Value::as_array) {
        for entry in receivers {
            if let Some(id) = entry.as_str() {
                push_unique_non_empty(&mut receiver_ids, id);
            }
        }
    }

    if let Some(states) = agents_states {
        for key in states.keys() {
            push_unique_non_empty(&mut receiver_ids, key);
        }
    }

    if receiver_ids.is_empty()
        && item_type == "subAgentActivity"
        && let Some(fallback) = item.get("id").and_then(Value::as_str)
    {
        push_unique_non_empty(&mut receiver_ids, fallback);
    }

    if receiver_ids.is_empty() {
        return Vec::new();
    }

    let item_nickname = item
        .get("agentNickname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let item_role = item
        .get("agentRole")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let item_model = item
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let item_effort = item
        .get("reasoningEffort")
        .or_else(|| item.get("effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let prompt = item
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let item_status = item
        .get("status")
        .and_then(Value::as_str)
        .and_then(map_codex_subagent_status);

    let is_reopen = matches!(tool_name, "sendInput" | "resumeAgent");
    let is_close = tool_name == "closeAgent";
    let is_spawn = tool_name == "spawnAgent";
    let now = now_ms();

    receiver_ids
        .into_iter()
        .map(|tid| {
            let state_obj = agents_states
                .and_then(|map| map.get(&tid))
                .and_then(Value::as_object);

            let state_status = state_obj
                .and_then(|obj| obj.get("status"))
                .and_then(Value::as_str)
                .and_then(map_codex_subagent_status);

            let status = if is_close && phase_completed {
                Some(SubagentStatus::Stopped)
            } else if let Some(per_agent) = state_status {
                Some(per_agent)
            } else if !phase_completed {
                Some(SubagentStatus::Running)
            } else if is_spawn {
                match item_status {
                    Some(SubagentStatus::Failed) => Some(SubagentStatus::Failed),
                    Some(SubagentStatus::Stopped) => Some(SubagentStatus::Stopped),
                    _ => Some(SubagentStatus::Running),
                }
            } else {
                item_status
            };

            let is_terminal = status.is_some_and(SubagentStatus::is_terminal);

            let state_nickname = state_obj
                .and_then(|obj| {
                    obj.get("agentNickname")
                        .or_else(|| obj.get("nickname"))
                        .or_else(|| obj.get("name"))
                })
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let state_role = state_obj
                .and_then(|obj| obj.get("agentRole").or_else(|| obj.get("role")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let state_model = state_obj
                .and_then(|obj| obj.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let state_effort = state_obj
                .and_then(|obj| obj.get("reasoningEffort").or_else(|| obj.get("effort")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let state_message = state_obj
                .and_then(|obj| obj.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(|val| truncate_chars(val, MAX_RAW_INPUT_PREVIEW_CHARS));

            let state_error = state_obj
                .and_then(|obj| obj.get("error"))
                .and_then(|err| {
                    err.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| err.as_str())
                })
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(|val| truncate_chars(val, MAX_RAW_INPUT_PREVIEW_CHARS));

            let agent_type = state_role.or_else(|| item_role.clone());

            let label = state_nickname
                .or_else(|| item_nickname.clone())
                .or_else(|| agent_type.clone());

            let error = if status == Some(SubagentStatus::Failed) {
                state_error.or_else(|| state_message.clone())
            } else {
                state_error
            };

            let last_message = if status == Some(SubagentStatus::Failed) {
                None
            } else {
                state_message
            };

            let can_stop = if is_terminal {
                Some(false)
            } else if status.is_some_and(SubagentStatus::is_active) {
                Some(true)
            } else {
                None
            };

            SubagentDelta {
                subagent_id: SubagentId::from(tid),
                parent_subagent_id: parent_subagent_id.clone(),
                turn: None,
                label,
                agent_type,
                model: state_model.or_else(|| item_model.clone()),
                effort: state_effort.or_else(|| item_effort.clone()),
                status,
                started_at_ms: (!phase_completed || is_spawn).then_some(now),
                settled_at_ms: is_terminal.then_some(now),
                tokens: None,
                tool_count: None,
                current_operation: is_terminal.then_some(None),
                last_message,
                error,
                is_background: None,
                can_stop,
                has_transcript: Some(true),
                initial_prompt: (is_spawn && !is_reopen).then(|| prompt.clone()).flatten(),
                reopen: is_reopen,
            }
        })
        .collect()
}

pub fn normalize_codex_thread_read_history(
    response: &Value,
    subagent_id: &SubagentId,
) -> Option<LoadedSubagentHistory> {
    let thread = response.get("thread").and_then(Value::as_object)?;

    let mut events = Vec::new();
    let mut last_assistant_text: Option<String> = None;

    if let Some(turns) = thread.get("turns").and_then(Value::as_array) {
        for turn in turns {
            let Some(items) = turn.get("items").and_then(Value::as_array) else {
                continue;
            };

            for raw_item in items {
                let Some(item) = raw_item.as_object() else {
                    continue;
                };

                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

                match item_type {
                    "userMessage" => {
                        let text = extract_codex_user_message_text(item);
                        let images = extract_inline_images_from_value(item.get("content"));

                        if !text.is_empty() || !images.is_empty() {
                            events.push(TranscriptEvent::UserMessage {
                                text,
                                images,
                                created_at_ms: None,
                            });
                        }
                    }
                    "agentMessage" => {
                        if let Some(text) = item.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            last_assistant_text = Some(text.to_string());

                            events.push(TranscriptEvent::AssistantTextDelta(text.to_string()));
                        }

                        for image in extract_inline_images_from_value(item.get("content")) {
                            events.push(TranscriptEvent::AssistantImage(image));
                        }
                    }
                    "reasoning" => {
                        let text = extract_reasoning_item_text(item);

                        if !text.is_empty() {
                            events.push(TranscriptEvent::ThoughtTextDelta(text));
                        }
                    }
                    _ => {
                        if let Some(started) = normalize_codex_item_started_event(item) {
                            events.push(started);
                        }

                        if let Some(completed) = normalize_codex_item_completed_event(item, None) {
                            events.push(completed);
                        }
                    }
                }
            }
        }
    }

    let label = thread
        .get("name")
        .or_else(|| thread.get("agentNickname"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let model = thread
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let effort = thread
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    if events.is_empty() && label.is_none() && model.is_none() {
        return None;
    }

    let summary_patch = Some(SubagentDelta {
        subagent_id: subagent_id.clone(),
        label,
        model,
        effort,
        last_message: last_assistant_text
            .map(|text| truncate_chars(text.trim(), MAX_RAW_INPUT_PREVIEW_CHARS)),
        has_transcript: Some(true),
        ..SubagentDelta::default()
    });

    Some(LoadedSubagentHistory {
        events,
        summary_patch,
        refresh_on_reopen: false,
    })
}

fn push_unique_non_empty(list: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();

    if !trimmed.is_empty() && !list.iter().any(|existing| existing == trimmed) {
        list.push(trimmed.to_string());
    }
}

fn extract_codex_user_message_text(item: &Map<String, Value>) -> String {
    if let Some(text) = item
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        return text.to_string();
    }

    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return String::new();
    };

    let parts: Vec<&str> = content
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;

            if obj.get("type").and_then(Value::as_str) != Some("text") {
                return None;
            }

            obj.get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
        })
        .collect();

    parts.join("\n")
}

pub fn extract_reasoning_item_text(item: &Map<String, Value>) -> String {
    for key in ["summary", "content"] {
        if let Some(entries) = item.get(key).and_then(Value::as_array) {
            let parts: Vec<&str> = entries
                .iter()
                .filter_map(Value::as_str)
                .filter(|val| !val.is_empty())
                .collect();

            if !parts.is_empty() {
                return parts.join("\n\n");
            }
        }
    }

    String::new()
}

pub fn normalize_codex_server_request(
    method: &str,
    params: &Value,
) -> CodexNormalizedServerRequest {
    let Some(obj) = params.as_object() else {
        return CodexNormalizedServerRequest::Unsupported;
    };

    match method {
        "item/commandExecution/requestApproval" => {
            let item_id = obj
                .get("itemId")
                .or_else(|| obj.get("callId"))
                .and_then(Value::as_str)
                .unwrap_or("cmd-approval");

            let command = obj
                .get("command")
                .and_then(Value::as_str)
                .or_else(|| obj.get("reason").and_then(Value::as_str))
                .unwrap_or("Execute shell command");

            let mut decision_map = BTreeMap::new();

            decision_map.insert("accept".to_string(), Value::String("accept".to_string()));

            decision_map.insert(
                "accept_session".to_string(),
                Value::String("acceptForSession".to_string()),
            );

            decision_map.insert("decline".to_string(), Value::String("decline".to_string()));

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(item_id),
                title: format!("Run {}", truncate_chars(command, 80)),
                tool_kind: ToolCallKind::Execute,
                is_question: false,
                raw_input_preview: Some(truncate_chars(command, MAX_RAW_INPUT_PREVIEW_CHARS)),
                options: vec![
                    PermissionOption {
                        option_id: "accept".to_string(),
                        name: "Allow once".to_string(),
                        kind: PermissionOptionKind::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "accept_session".to_string(),
                        name: "Allow for session".to_string(),
                        kind: PermissionOptionKind::AllowAlways,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "decline".to_string(),
                        name: "Deny".to_string(),
                        kind: PermissionOptionKind::RejectOnce,
                        warning: None,
                    },
                ],
                subagent_id: None,
                subagent_label: None,
                mcp_target: None,
            };

            CodexNormalizedServerRequest::Permission {
                prompt,
                decision_map,
                kind: CodexApprovalKind::CommandOrFile,
            }
        }
        "item/fileChange/requestApproval" => {
            let item_id = obj
                .get("itemId")
                .or_else(|| obj.get("callId"))
                .and_then(Value::as_str)
                .unwrap_or("file-approval");

            let reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Apply file edits");

            let mut decision_map = BTreeMap::new();

            decision_map.insert("accept".to_string(), Value::String("accept".to_string()));

            decision_map.insert(
                "accept_session".to_string(),
                Value::String("acceptForSession".to_string()),
            );

            decision_map.insert("decline".to_string(), Value::String("decline".to_string()));

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(item_id),
                title: truncate_chars(reason, 80),
                tool_kind: ToolCallKind::Edit,
                is_question: false,
                raw_input_preview: obj
                    .get("grantRoot")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                options: vec![
                    PermissionOption {
                        option_id: "accept".to_string(),
                        name: "Allow once".to_string(),
                        kind: PermissionOptionKind::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "accept_session".to_string(),
                        name: "Allow for session".to_string(),
                        kind: PermissionOptionKind::AllowAlways,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "decline".to_string(),
                        name: "Deny".to_string(),
                        kind: PermissionOptionKind::RejectOnce,
                        warning: None,
                    },
                ],
                subagent_id: None,
                subagent_label: None,
                mcp_target: None,
            };

            CodexNormalizedServerRequest::Permission {
                prompt,
                decision_map,
                kind: CodexApprovalKind::CommandOrFile,
            }
        }
        "item/permissions/requestApproval" => {
            let item_id = obj
                .get("itemId")
                .and_then(Value::as_str)
                .unwrap_or("perm-approval");

            let reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Grant additional sandbox permissions");

            let requested_permissions = obj
                .get("permissions")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(item_id),
                title: truncate_chars(reason, 80),
                tool_kind: ToolCallKind::Other,
                is_question: false,
                raw_input_preview: serde_json::to_string_pretty(&requested_permissions)
                    .ok()
                    .map(|val| truncate_chars(&val, MAX_RAW_INPUT_PREVIEW_CHARS)),
                options: vec![
                    PermissionOption {
                        option_id: "allow_turn".to_string(),
                        name: "Allow for turn".to_string(),
                        kind: PermissionOptionKind::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "allow_session".to_string(),
                        name: "Allow for session".to_string(),
                        kind: PermissionOptionKind::AllowAlways,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "decline".to_string(),
                        name: "Deny".to_string(),
                        kind: PermissionOptionKind::RejectOnce,
                        warning: None,
                    },
                ],
                subagent_id: None,
                subagent_label: None,
                mcp_target: None,
            };

            CodexNormalizedServerRequest::Permission {
                prompt,
                decision_map: BTreeMap::new(),
                kind: CodexApprovalKind::Permissions {
                    requested_permissions,
                },
            }
        }
        "item/tool/requestUserInput" => parse_codex_user_input_request(obj),
        "mcpServer/elicitation/request" => parse_codex_mcp_elicitation(obj),
        _ => CodexNormalizedServerRequest::Unsupported,
    }
}

pub fn build_codex_approval_response(
    decision: PermissionDecision,
    decision_map: &BTreeMap<String, Value>,
    kind: &CodexApprovalKind,
) -> Value {
    match kind {
        CodexApprovalKind::CommandOrFile => match decision {
            PermissionDecision::Selected { option_id } => {
                let mapped = decision_map
                    .get(&option_id)
                    .cloned()
                    .unwrap_or_else(|| Value::String("decline".to_string()));

                json!({ "decision": mapped })
            }
            PermissionDecision::Cancelled => json!({ "decision": "cancel" }),
        },
        CodexApprovalKind::Permissions {
            requested_permissions,
        } => match decision {
            PermissionDecision::Selected { option_id } if option_id == "allow_turn" => json!({
                "permissions": requested_permissions,
                "scope": "turn",
            }),
            PermissionDecision::Selected { option_id } if option_id == "allow_session" => json!({
                "permissions": requested_permissions,
                "scope": "session",
            }),
            _ => json!({
                "permissions": {},
                "scope": "turn",
            }),
        },
    }
}

pub fn build_codex_user_input_response(
    decision: QuestionDecision,
    question_ids: &[String],
) -> Value {
    let mut answers_obj = Map::new();

    if let QuestionDecision::Accepted { answers } = decision {
        for qid in question_ids {
            if let Some(raw) = answers.get(qid) {
                let values: Vec<Value> = match raw {
                    Value::String(s) if !s.trim().is_empty() => vec![Value::String(s.clone())],
                    Value::Array(items) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| Value::String(s.to_string()))
                        .collect(),
                    other if !other.is_null() => vec![Value::String(other.to_string())],
                    _ => Vec::new(),
                };

                answers_obj.insert(qid.clone(), json!({ "answers": values }));
            }
        }
    }

    json!({ "answers": Value::Object(answers_obj) })
}

pub fn build_codex_mcp_question_response(decision: QuestionDecision) -> Value {
    match decision {
        QuestionDecision::Accepted { answers } => {
            let content: Map<String, Value> = answers.into_iter().collect();

            json!({
                "action": "accept",
                "content": Value::Object(content),
                "_meta": Value::Null,
            })
        }
        QuestionDecision::Declined => json!({
            "action": "decline",
            "content": Value::Null,
            "_meta": Value::Null,
        }),
        QuestionDecision::Cancelled => json!({
            "action": "cancel",
            "content": Value::Null,
            "_meta": Value::Null,
        }),
    }
}

pub fn build_codex_mcp_url_response(decision: UrlDecision) -> Value {
    let action = match decision {
        UrlDecision::Accepted => "accept",
        UrlDecision::Declined => "decline",
        UrlDecision::Cancelled => "cancel",
    };

    json!({
        "action": action,
        "content": Value::Null,
        "_meta": Value::Null,
    })
}

fn parse_codex_user_input_request(obj: &Map<String, Value>) -> CodexNormalizedServerRequest {
    let Some(raw_questions) = obj.get("questions").and_then(Value::as_array) else {
        return CodexNormalizedServerRequest::Unsupported;
    };

    let mut fields = Vec::new();
    let mut question_ids = Vec::new();

    for (idx, raw) in raw_questions.iter().enumerate() {
        let Some(q) = raw.as_object() else {
            continue;
        };

        let id = q
            .get("id")
            .and_then(Value::as_str)
            .filter(|val| !val.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("q_{idx}"));

        let prompt = q
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();

        let header = q.get("header").and_then(Value::as_str).map(str::to_string);

        let options: Vec<QuestionOption> = q
            .get("options")
            .and_then(Value::as_array)
            .map(|opts| {
                opts.iter()
                    .filter_map(|opt| {
                        let opt_obj = opt.as_object()?;
                        let label = opt_obj.get("label")?.as_str()?.trim();

                        if label.is_empty() {
                            return None;
                        }

                        Some(QuestionOption {
                            id: label.to_string(),
                            label: label.to_string(),
                            description: opt_obj
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            recommended: None,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let input_kind = if options.is_empty() {
            QuestionFieldKind::Text
        } else {
            QuestionFieldKind::SingleSelect
        };

        question_ids.push(id.clone());

        fields.push(QuestionField {
            id,
            header,
            prompt,
            input_kind,
            options,
            required: true,
            allow_other: q.get("isOther").and_then(Value::as_bool).unwrap_or(true),
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        });
    }

    if fields.is_empty() {
        return CodexNormalizedServerRequest::Unsupported;
    }

    let prompt = QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
        tool_call_id: obj
            .get("itemId")
            .and_then(Value::as_str)
            .map(ToolCallId::from),
        message: None,
        questions: fields,
        subagent_id: None,
        subagent_label: None,
    };

    CodexNormalizedServerRequest::UserInput {
        prompt,
        question_ids,
    }
}

fn parse_codex_mcp_elicitation(obj: &Map<String, Value>) -> CodexNormalizedServerRequest {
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
            return CodexNormalizedServerRequest::Unsupported;
        };

        let Some(display_host) = validate_http_url_host(url) else {
            return CodexNormalizedServerRequest::Unsupported;
        };

        let elicitation_id = obj
            .get("elicitationId")
            .and_then(Value::as_str)
            .filter(|val| !val.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        return CodexNormalizedServerRequest::McpElicitationUrl(UrlPrompt {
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

    let Some(props) = obj
        .get("requestedSchema")
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
    else {
        return CodexNormalizedServerRequest::Unsupported;
    };

    let mut fields = Vec::new();

    for (key, raw_field) in props {
        let Some(field_obj) = raw_field.as_object() else {
            continue;
        };

        let prompt = field_obj
            .get("description")
            .or_else(|| field_obj.get("title"))
            .and_then(Value::as_str)
            .unwrap_or(key)
            .to_string();

        fields.push(QuestionField {
            id: key.clone(),
            header: field_obj
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            prompt,
            input_kind: QuestionFieldKind::Text,
            options: Vec::new(),
            required: false,
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        });
    }

    if fields.is_empty() {
        return CodexNormalizedServerRequest::Unsupported;
    }

    CodexNormalizedServerRequest::McpElicitationForm(QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
        tool_call_id: None,
        message: (!message.trim().is_empty()).then_some(message),
        questions: fields,
        subagent_id: None,
        subagent_label: None,
    })
}

fn map_codex_item_status(raw: Option<&str>) -> ToolCallStatus {
    match raw {
        Some("completed") => ToolCallStatus::Completed,
        Some("failed") => ToolCallStatus::Failed,
        Some("declined") => ToolCallStatus::Cancelled,
        _ => ToolCallStatus::InProgress,
    }
}

fn extract_file_change_locations(changes: Option<&Value>) -> Vec<ToolLocation> {
    let Some(entries) = changes.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| {
            let path = entry.get("path")?.as_str()?.trim();

            (!path.is_empty()).then(|| ToolLocation {
                path: path.to_string(),
                line: None,
            })
        })
        .collect()
}

fn extract_file_change_diffs(changes: Option<&Value>) -> Vec<ToolDiff> {
    let Some(entries) = changes.and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut diffs = Vec::new();

    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };

        let Some(path) = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            continue;
        };

        let raw_diff = obj.get("diff").and_then(Value::as_str).unwrap_or("");

        let kind_str = obj
            .get("kind")
            .and_then(|k| k.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("update");

        let change_kind = match kind_str {
            "add" => ToolDiffChangeKind::Added,
            "delete" => ToolDiffChangeKind::Deleted,
            _ => ToolDiffChangeKind::Edited,
        };

        diffs.push(build_precomputed_unified_diff(
            path.to_string(),
            raw_diff,
            change_kind,
        ));
    }

    diffs
}

fn extract_mcp_tool_result_text(result: Option<&Value>, error: Option<&Value>) -> Option<String> {
    if let Some(err_msg) = error
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("message"))
        .and_then(Value::as_str)
        .filter(|val| !val.trim().is_empty())
    {
        return Some(truncate_chars(err_msg, MAX_TOOL_OUTPUT_CHARS));
    }

    let result_obj = result.and_then(Value::as_object)?;

    if let Some(entries) = result_obj.get("content").and_then(Value::as_array) {
        let mut parts = Vec::new();

        for entry in entries {
            if let Some(text) = entry.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                parts.push(text.to_string());
            }
        }

        if !parts.is_empty() {
            return Some(truncate_chars(&parts.join("\n"), MAX_TOOL_OUTPUT_CHARS));
        }
    }

    result_obj
        .get("structuredContent")
        .filter(|val| !val.is_null())
        .and_then(|val| serde_json::to_string(val).ok())
        .map(|text| truncate_chars(&text, MAX_TOOL_OUTPUT_CHARS))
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nmd_protocol::chat::{SlashCommand, SlashCommandKind};
    use serde_json::json;

    use super::{
        CODEX_DEFAULT_MODE_ID, CodexConfigSnapshot, build_codex_config_options,
        map_prompt_to_codex_inputs, normalize_codex_skills,
    };
    use crate::agent_client::PromptSubmission;

    #[test]
    fn normalize_codex_skills_filters_disabled_prefers_short_desc_and_dedupes() {
        let response = json!({
            "data": [
                {
                    "cwd": "/repo",
                    "skills": [
                        {
                            "name": "review-pr",
                            "description": "Full description",
                            "shortDescription": "Short review summary",
                            "path": "/repo/.codex/skills/review-pr/SKILL.md",
                            "enabled": true
                        },
                        {
                            "name": "disabled-skill",
                            "description": "Should be skipped",
                            "path": "/repo/.codex/skills/disabled/SKILL.md",
                            "enabled": false
                        },
                        {
                            "name": "Review-PR",
                            "description": "Duplicate case-insensitive name",
                            "path": "/other/SKILL.md",
                            "enabled": true
                        },
                        {
                            "name": "ui-check",
                            "interface": {
                                "shortDescription": "Nested short description"
                            },
                            "description": "Fallback description",
                            "path": "/repo/.codex/skills/ui-check/SKILL.md"
                        }
                    ]
                }
            ]
        });

        let skills = normalize_codex_skills(&response);

        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].name, "review-pr");
        assert_eq!(skills[0].description, "Short review summary");
        assert_eq!(skills[0].kind, SlashCommandKind::Skill);
        assert_eq!(
            skills[0].path.as_deref(),
            Some("/repo/.codex/skills/review-pr/SKILL.md")
        );

        assert_eq!(skills[1].name, "ui-check");
        assert_eq!(skills[1].description, "Nested short description");
        assert_eq!(skills[1].kind, SlashCommandKind::Skill);
    }

    #[test]
    fn map_prompt_to_codex_inputs_extracts_inline_and_leading_slash_skills() {
        let mut skills = HashMap::new();

        skills.insert(
            "review-pr".to_string(),
            SlashCommand::skill(
                "review-pr",
                "Review PR",
                Some("/skills/review-pr/SKILL.md".to_string()),
            ),
        );

        skills.insert(
            "lint-fix".to_string(),
            SlashCommand::skill(
                "lint-fix",
                "Fix lint",
                Some("/skills/lint-fix/SKILL.md".to_string()),
            ),
        );

        skills.insert(
            "no-path".to_string(),
            SlashCommand::skill("no-path", "No path", None),
        );

        let inline_submission = PromptSubmission {
            text: "Please run $review-pr, then ($lint-fix) and skip foo$lint-fix $100 $review-pr $no-path"
                .to_string(),
            images: Vec::new(),
            references: Vec::new(),
            title_prompt: None,
        };

        let inline_inputs = map_prompt_to_codex_inputs(&inline_submission, &skills);

        assert_eq!(inline_inputs.len(), 3);
        assert_eq!(inline_inputs[0]["type"], "text");
        assert_eq!(inline_inputs[0]["text"], inline_submission.text);
        assert_eq!(inline_inputs[1]["type"], "skill");
        assert_eq!(inline_inputs[1]["name"], "review-pr");
        assert_eq!(inline_inputs[1]["path"], "/skills/review-pr/SKILL.md");
        assert_eq!(inline_inputs[2]["type"], "skill");
        assert_eq!(inline_inputs[2]["name"], "lint-fix");
        assert_eq!(inline_inputs[2]["path"], "/skills/lint-fix/SKILL.md");

        let slash_submission = PromptSubmission {
            text: "  /review-pr focus on auth".to_string(),
            images: Vec::new(),
            references: Vec::new(),
            title_prompt: None,
        };

        let slash_inputs = map_prompt_to_codex_inputs(&slash_submission, &skills);

        assert_eq!(slash_inputs.len(), 2);
        assert_eq!(slash_inputs[0]["text"], "  $review-pr focus on auth");
        assert_eq!(slash_inputs[1]["type"], "skill");
        assert_eq!(slash_inputs[1]["name"], "review-pr");
    }

    #[test]
    fn codex_collab_subagent_deltas_handle_multi_receiver_started_completed_and_close() {
        use nmd_protocol::chat::SubagentStatus;

        use super::{
            extract_codex_parent_thread_id, normalize_codex_collab_subagent_deltas,
            normalize_codex_thread_read_history,
        };
        use crate::agent_client::TranscriptEvent;
        use nmd_protocol::id::SubagentId;

        let started = json!({
            "id": "call-1",
            "type": "collabAgentToolCall",
            "tool": "spawnAgent",
            "receiverThreadIds": ["child-1", "child-2"],
            "prompt": "Inspect auth flow",
            "model": "gpt-5.3-codex",
            "reasoningEffort": "high",
            "agentsStates": {
                "child-1": { "status": "inProgress", "agentNickname": "Auth Auditor" },
                "child-2": { "status": "pendingInit", "agentRole": "Explorer" }
            }
        });

        let deltas =
            normalize_codex_collab_subagent_deltas(started.as_object().unwrap(), false, None);

        assert_eq!(deltas.len(), 2);
        assert_eq!(deltas[0].subagent_id.as_str(), "child-1");
        assert_eq!(deltas[0].label.as_deref(), Some("Auth Auditor"));
        assert_eq!(deltas[0].status, Some(SubagentStatus::Running));
        assert_eq!(
            deltas[0].initial_prompt.as_deref(),
            Some("Inspect auth flow")
        );
        assert_eq!(deltas[0].model.as_deref(), Some("gpt-5.3-codex"));
        assert_eq!(deltas[0].effort.as_deref(), Some("high"));

        assert_eq!(deltas[1].subagent_id.as_str(), "child-2");
        assert_eq!(deltas[1].label.as_deref(), Some("Explorer"));
        assert_eq!(deltas[1].status, Some(SubagentStatus::Pending));

        let closed = json!({
            "id": "call-2",
            "type": "collabAgentToolCall",
            "tool": "closeAgent",
            "receiverThreadIds": ["child-1"]
        });

        let close_deltas =
            normalize_codex_collab_subagent_deltas(closed.as_object().unwrap(), true, None);

        assert_eq!(close_deltas.len(), 1);
        assert_eq!(close_deltas[0].status, Some(SubagentStatus::Stopped));
        assert_eq!(close_deltas[0].can_stop, Some(false));

        let parent = extract_codex_parent_thread_id(&json!({
            "thread": {
                "id": "child-1",
                "source": {
                    "subAgent": {
                        "thread_spawn": { "parent_thread_id": "main-thread-1" }
                    }
                }
            }
        }));

        assert_eq!(parent.as_deref(), Some("main-thread-1"));

        let history = normalize_codex_thread_read_history(
            &json!({
                "thread": {
                    "id": "child-1",
                    "name": "Auth Auditor",
                    "model": "gpt-5.3-codex",
                    "turns": [{
                        "items": [
                            { "type": "userMessage", "text": "Inspect auth flow" },
                            { "type": "reasoning", "summary": ["Checking middleware"] },
                            { "type": "agentMessage", "text": "Found two issues." }
                        ]
                    }]
                }
            }),
            &SubagentId::from("child-1"),
        )
        .expect("history parsed");

        assert_eq!(history.events.len(), 3);
        assert!(matches!(
            history.events[0],
            TranscriptEvent::UserMessage { .. }
        ));
        assert!(matches!(
            history.events[1],
            TranscriptEvent::ThoughtTextDelta(_)
        ));
        assert!(matches!(
            history.events[2],
            TranscriptEvent::AssistantTextDelta(_)
        ));
        assert_eq!(
            history
                .summary_patch
                .as_ref()
                .and_then(|p| p.last_message.as_deref()),
            Some("Found two issues.")
        );
    }

    #[test]
    fn build_codex_config_options_emits_model_when_catalog_empty_but_current_model_set() {
        let snapshot = CodexConfigSnapshot {
            mode_id: CODEX_DEFAULT_MODE_ID.to_string(),
            models: Vec::new(),
            current_model: Some("deepseek-flash".to_string()),
            current_effort: Some("max".to_string()),
            allow_bypass_permissions: true,
        };

        let opts = build_codex_config_options(&snapshot);

        let model_opt = opts
            .iter()
            .find(|opt| opt.id == "model")
            .expect("model option emitted even with empty catalog");

        assert_eq!(model_opt.current_value, "deepseek-flash");
        assert_eq!(model_opt.options.len(), 1);
        assert_eq!(model_opt.options[0].value, "deepseek-flash");
        assert_eq!(model_opt.options[0].is_custom, Some(true));

        let effort_opt = opts
            .iter()
            .find(|opt| opt.id == "thought_level")
            .expect("effort option emitted when current_effort is set");

        assert_eq!(effort_opt.current_value, "max");
    }
}
