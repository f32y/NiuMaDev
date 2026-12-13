//! ACP session update, config option, usage, plan, and command normalization.

pub use self::interactions::{
    NormalizedElicitation, build_permission_response, build_question_elicitation_response,
    build_url_elicitation_response, normalize_elicitation_request, normalize_permission_request,
};

pub(crate) use self::interactions::extract_mcp_target_from_session_update;

mod artifacts;
mod interactions;
mod tools;

#[cfg(test)]
mod tests;

use agent_client_protocol::v1::schema as acp;
use nmd_protocol::chat::{
    ChatConfigOption, ChatConfigOptionType, ConfigSelectOption, ContextUsage, PlanStep,
    PlanStepPriority, PlanStepStatus, SlashCommand,
};
use serde_json::{Map, Value};

use self::artifacts::normalize_artifact_update;
use self::tools::{normalize_tool_call_started_with_meta, normalize_tool_call_update_with_meta};
use crate::acp::subagent_dialects::{
    is_generic_acp_subagent_update_kind, normalize_generic_acp_subagent_update,
};
use crate::agent_client::{
    ClientEvent, TurnUsageMetricsSample, TurnUsageMetricsScope, extract_inline_image_from_block,
    normalize_chat_title,
};
use crate::external_sessions::paths::parse_timestamp_ms;
use crate::normalize_common::json_u64;

const MAX_TOOL_OUTPUT_CHARS: usize = 128_000;
const MAX_RAW_INPUT_PREVIEW_CHARS: usize = 4_000;
const TRUNCATED_OUTPUT_PREFIX: &str = "[Earlier output truncated]";

/// Normalizes a raw ACP `session/update` notification payload into zero or more runtime events.
/// Unknown future `sessionUpdate` variants are ignored safely without failing the connection.
pub fn normalize_session_update_params(params: &Value) -> Vec<ClientEvent> {
    let Some(update) = params.get("update").and_then(Value::as_object) else {
        return Vec::new();
    };

    let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
        return Vec::new();
    };

    match kind {
        "agent_message_chunk" => {
            if let Some(image) = extract_inline_image_from_block(update.get("content")) {
                return vec![ClientEvent::AssistantImage(image)];
            }

            let text = extract_content_block_text(update.get("content"));

            if text.is_empty() {
                Vec::new()
            } else {
                vec![ClientEvent::AssistantTextDelta { delta: text }]
            }
        }
        "agent_thought_chunk" => {
            let text = extract_content_block_text(update.get("content"));

            if text.is_empty() {
                Vec::new()
            } else {
                vec![ClientEvent::ThoughtTextDelta { delta: text }]
            }
        }
        "tool_call" => normalize_tool_call_started_with_meta(update),
        "tool_call_update" => normalize_tool_call_update_with_meta(update),
        "plan" => vec![ClientEvent::PlanUpdated(normalize_plan_entries(
            update.get("entries"),
        ))],
        "plan_update" => normalize_plan_update(update.get("plan"))
            .map(|steps| vec![ClientEvent::PlanUpdated(steps)])
            .unwrap_or_default(),
        "plan_removed" => vec![ClientEvent::PlanUpdated(Vec::new())],
        "artifact" | "artifact_created" | "artifact_updated" | "plan_artifact" => {
            normalize_artifact_update(update)
                .map(|artifact| vec![ClientEvent::ArtifactUpserted(artifact)])
                .unwrap_or_default()
        }
        "available_commands_update" => vec![ClientEvent::CommandsUpdated(normalize_commands(
            update.get("availableCommands"),
        ))],
        "current_mode_update" => update
            .get("currentModeId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(|id| {
                vec![ClientEvent::ModeChanged {
                    mode_id: id.to_string(),
                }]
            })
            .unwrap_or_default(),
        "config_option_update" => {
            let options = normalize_config_options_json(update.get("configOptions"));

            vec![ClientEvent::ConfigOptionsUpdated(options)]
        }
        "session_info_update" => normalize_session_info_update(update).into_iter().collect(),
        "usage_update" => normalize_usage_update(update)
            .map(|usage| vec![ClientEvent::UsageUpdated(usage)])
            .unwrap_or_default(),
        "context_compacted" | "compaction_completed" | "compact_boundary" | "session_compacted" => {
            vec![ClientEvent::ContextCompacted {
                message: extract_compaction_message(update),
            }]
        }
        "compaction" | "context_compaction" => {
            if is_compaction_update_completed(update) {
                vec![ClientEvent::ContextCompacted {
                    message: extract_compaction_message(update),
                }]
            } else {
                Vec::new()
            }
        }
        other if is_generic_acp_subagent_update_kind(other) => {
            normalize_generic_acp_subagent_update(other, update)
                .map(|delta| vec![ClientEvent::SubagentUpserted(delta)])
                .unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

pub fn normalize_session_setup_config(
    modes: Option<&acp::SessionModeState>,
    config_options: Option<&[acp::SessionConfigOption]>,
) -> Vec<ChatConfigOption> {
    let mut normalized = Vec::new();

    if let Some(options) = config_options
        && let Ok(raw_value) = serde_json::to_value(options)
    {
        normalized = normalize_config_options_json(Some(&raw_value));
    }

    let has_mode_option = normalized
        .iter()
        .any(|opt| opt.id == "mode" || opt.category.as_deref() == Some("mode"));

    if !has_mode_option
        && let Some(mode_state) = modes
        && !mode_state.available_modes.is_empty()
    {
        let choices = mode_state
            .available_modes
            .iter()
            .map(|mode| {
                let value = mode.id.to_string();

                ConfigSelectOption {
                    is_elevated_permission: crate::drivers::is_elevated_permission_mode(
                        &value,
                        Some(&mode.name),
                    ),
                    value,
                    name: mode.name.clone(),
                    description: mode.description.clone(),
                    is_custom: None,
                    is_favorite: None,
                }
            })
            .collect();

        normalized.insert(
            0,
            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
                kind: nmd_protocol::chat::ChatConfigOptionKind::Mode,
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: mode_state.current_mode_id.to_string(),
                options: choices,
            },
        );
    }

    normalized
}

fn extract_compaction_message(update: &Map<String, Value>) -> Option<String> {
    update
        .get("message")
        .or_else(|| update.get("summary"))
        .or_else(|| update.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let content = extract_content_block_text(update.get("content"));
            let trimmed = content.trim();

            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
}

fn is_compaction_update_completed(update: &Map<String, Value>) -> bool {
    let Some(status) = update
        .get("status")
        .or_else(|| update.get("state"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    else {
        return true;
    };

    matches!(
        status.to_ascii_lowercase().as_str(),
        "completed" | "done" | "finished" | "succeeded" | "ok"
    )
}

fn normalize_session_info_update(update: &Map<String, Value>) -> Option<ClientEvent> {
    let title = update
        .get("title")
        .and_then(Value::as_str)
        .map(normalize_chat_title)
        .filter(|val| !val.is_empty());

    let updated_at_ms = update.get("updatedAt").and_then(parse_timestamp_ms);

    if title.is_none() && updated_at_ms.is_none() {
        return None;
    }

    Some(ClientEvent::SessionInfoUpdated {
        title,
        updated_at_ms,
    })
}

fn normalize_plan_update(raw: Option<&Value>) -> Option<Vec<PlanStep>> {
    let obj = raw?.as_object()?;

    match obj.get("type").and_then(Value::as_str) {
        Some("items") => Some(normalize_plan_entries(obj.get("entries"))),
        Some("markdown") => {
            let content = obj.get("content").and_then(Value::as_str)?;

            Some(parse_markdown_plan_steps(content))
        }
        _ => obj
            .get("entries")
            .map(|entries| normalize_plan_entries(Some(entries))),
    }
}

fn parse_markdown_plan_steps(markdown: &str) -> Vec<PlanStep> {
    let mut steps = Vec::new();

    for line in markdown.lines() {
        let trimmed = line.trim();

        let (status, rest) = if let Some(rest) = trimmed
            .strip_prefix("- [x] ")
            .or_else(|| trimmed.strip_prefix("- [X] "))
            .or_else(|| trimmed.strip_prefix("* [x] "))
            .or_else(|| trimmed.strip_prefix("* [X] "))
        {
            (PlanStepStatus::Completed, rest)
        } else if let Some(rest) = trimmed
            .strip_prefix("- [/] ")
            .or_else(|| trimmed.strip_prefix("- [~] "))
            .or_else(|| trimmed.strip_prefix("* [/] "))
        {
            (PlanStepStatus::InProgress, rest)
        } else if let Some(rest) = trimmed
            .strip_prefix("- [ ] ")
            .or_else(|| trimmed.strip_prefix("* [ ] "))
        {
            (PlanStepStatus::Pending, rest)
        } else {
            continue;
        };

        let content = rest.trim();

        if !content.is_empty() {
            steps.push(PlanStep {
                content: content.to_string(),
                status,
                priority: None,
            });
        }
    }

    steps
}

fn extract_focus_input(raw_input: Option<&Value>) -> Option<String> {
    let obj = raw_input?.as_object()?;

    for key in ["focus", "summary", "status", "title"] {
        if let Some(text) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(text.to_string());
        }
    }

    None
}

fn extract_update_steps_input(raw_input: Option<&Value>) -> Option<Vec<PlanStep>> {
    let entries = raw_input?.as_object()?.get("steps")?.as_array()?;

    let steps: Vec<PlanStep> = entries
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;

            let content = obj
                .get("title")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)?
                .trim();

            if content.is_empty() {
                return None;
            }

            let status = match obj.get("status").and_then(Value::as_str) {
                Some("in_progress") => PlanStepStatus::InProgress,
                Some("done" | "completed") => PlanStepStatus::Completed,
                _ => PlanStepStatus::Pending,
            };

            Some(PlanStep {
                content: content.to_string(),
                status,
                priority: None,
            })
        })
        .collect();

    Some(steps)
}

fn normalize_plan_entries(raw: Option<&Value>) -> Vec<PlanStep> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;
            let content = obj.get("content")?.as_str()?.trim();

            if content.is_empty() {
                return None;
            }

            let status = match obj.get("status").and_then(Value::as_str) {
                Some("in_progress") => PlanStepStatus::InProgress,
                Some("completed") => PlanStepStatus::Completed,
                _ => PlanStepStatus::Pending,
            };

            let priority = match obj.get("priority").and_then(Value::as_str) {
                Some("low") => Some(PlanStepPriority::Low),
                Some("medium") => Some(PlanStepPriority::Medium),
                Some("high") => Some(PlanStepPriority::High),
                _ => None,
            };

            Some(PlanStep {
                content: content.to_string(),
                status,
                priority,
            })
        })
        .collect()
}

fn normalize_commands(raw: Option<&Value>) -> Vec<SlashCommand> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;

            let name = obj
                .get("name")?
                .as_str()?
                .trim()
                .trim_start_matches('/')
                .trim();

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
                .get("input")
                .and_then(|input| input.get("hint"))
                .or_else(|| obj.get("argumentHint"))
                .or_else(|| obj.get("argument_hint"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            Some(SlashCommand::command(name, description).with_argument_hint(argument_hint))
        })
        .collect()
}

pub fn normalize_config_options_json(raw: Option<&Value>) -> Vec<ChatConfigOption> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut result = Vec::new();

    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };

        let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|val| !val.is_empty())
        else {
            continue;
        };

        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|val| !val.is_empty())
            .unwrap_or(id)
            .to_string();

        let category = obj
            .get("category")
            .and_then(Value::as_str)
            .map(str::to_string);

        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);

        let option_type = match obj.get("type").and_then(Value::as_str) {
            Some("boolean") => ChatConfigOptionType::Boolean,
            _ => ChatConfigOptionType::Select,
        };

        let current_value = match obj.get("currentValue") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Bool(b)) => b.to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };

        let mut choices = Vec::new();

        if let Some(raw_options) = obj.get("options").and_then(Value::as_array) {
            for choice in raw_options {
                collect_select_options(choice, &mut choices);
            }
        }

        let kind = nmd_protocol::chat::ChatConfigOptionKind::infer(id, category.as_deref());

        if kind == nmd_protocol::chat::ChatConfigOptionKind::Mode {
            for choice in &mut choices {
                choice.is_elevated_permission =
                    crate::drivers::is_elevated_permission_mode(&choice.value, Some(&choice.name));
            }
        }

        result.push(ChatConfigOption {
            id: id.to_string(),
            name,
            kind,
            category,
            description,
            option_type,
            current_value,
            options: choices,
        });
    }

    result
}

fn collect_select_options(entry: &Value, out: &mut Vec<ConfigSelectOption>) {
    let Some(obj) = entry.as_object() else {
        return;
    };

    if let Some(grouped) = obj.get("options").and_then(Value::as_array) {
        for nested in grouped {
            collect_select_options(nested, out);
        }

        return;
    }

    let Some(value) = obj
        .get("value")
        .and_then(Value::as_str)
        .filter(|val| !val.is_empty())
    else {
        return;
    };

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|val| !val.is_empty())
        .unwrap_or(value)
        .to_string();

    out.push(ConfigSelectOption {
        value: value.to_string(),
        name,
        description: obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        is_custom: None,
        is_favorite: None,
        is_elevated_permission: false,
    });
}

/// Extracts turn token and prompt-cache counts from an ACP `PromptResponse.usage` JSON object,
/// handling agents where `inputTokens` either includes or excludes cached tokens by cross-checking
/// `totalTokens`.
pub fn extract_acp_prompt_usage_metrics(usage: &Value) -> Option<TurnUsageMetricsSample> {
    let obj = usage.as_object()?;

    let raw_input = json_u64(obj.get("inputTokens").or_else(|| obj.get("input_tokens")));
    let raw_output = json_u64(obj.get("outputTokens").or_else(|| obj.get("output_tokens")));

    let thought_tokens = json_u64(
        obj.get("thoughtTokens")
            .or_else(|| obj.get("thought_tokens")),
    );

    let cached_read = json_u64(
        obj.get("cachedReadTokens")
            .or_else(|| obj.get("cached_read_tokens")),
    );

    let cached_write = json_u64(
        obj.get("cachedWriteTokens")
            .or_else(|| obj.get("cached_write_tokens")),
    );

    let total_tokens = json_u64(obj.get("totalTokens").or_else(|| obj.get("total_tokens")));

    let mut output_tokens = raw_output.or_else(|| thought_tokens.filter(|&val| val > 0));

    if let (Some(raw_out), Some(thought), Some(total), Some(raw_in)) =
        (raw_output, thought_tokens, total_tokens, raw_input)
        && thought > 0
        && raw_in.saturating_add(raw_out).saturating_add(thought) <= total.saturating_add(2)
        && raw_in
            .saturating_add(raw_out)
            .saturating_add(cached_read.unwrap_or(0))
            .saturating_add(cached_write.unwrap_or(0))
            < total
    {
        output_tokens = Some(raw_out.saturating_add(thought));
    }

    let mut total_input_tokens = raw_input;

    if let Some(raw_in) = raw_input
        && (cached_read.is_some() || cached_write.is_some())
    {
        let cache_sum = cached_read
            .unwrap_or(0)
            .saturating_add(cached_write.unwrap_or(0));

        let additive_input = raw_in.saturating_add(cache_sum);

        let additive_fits_total = match (total_tokens, output_tokens) {
            (Some(total), Some(out)) => {
                additive_input.saturating_add(out) <= total.saturating_add(2)
                    && raw_in.saturating_add(out) < total
            }
            _ => false,
        };

        total_input_tokens = Some(if additive_fits_total {
            additive_input
        } else {
            raw_in.max(cache_sum)
        });
    }

    if total_input_tokens.is_none() && output_tokens.is_none() && cached_read.is_none() {
        return None;
    }

    Some(TurnUsageMetricsSample {
        scope: TurnUsageMetricsScope::Turn,
        call_id: None,
        total_input_tokens,
        cached_read_tokens: cached_read,
        cache_write_tokens: cached_write,
        output_tokens,
        cumulative_output_tokens: None,
        thought_tokens,
        api_ttft_ms: None,
    })
}

fn normalize_usage_update(update: &Map<String, Value>) -> Option<ContextUsage> {
    let used = update
        .get("used")
        .or_else(|| update.get("usedTokens"))
        .and_then(Value::as_u64)?;

    let window = update
        .get("size")
        .or_else(|| update.get("windowTokens"))
        .and_then(Value::as_u64)?;

    if window == 0 {
        return None;
    }

    Some(ContextUsage {
        used_tokens: used,
        window_tokens: window,
    })
}

fn extract_content_block_text(block: Option<&Value>) -> String {
    let Some(obj) = block.and_then(Value::as_object) else {
        return String::new();
    };

    match obj.get("type").and_then(Value::as_str) {
        Some("text") => obj
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Some("resource_link") => {
            let label = obj
                .get("name")
                .or_else(|| obj.get("uri"))
                .and_then(Value::as_str)
                .unwrap_or("");

            if label.is_empty() {
                String::new()
            } else {
                format!("[{label}]")
            }
        }
        Some("resource") => {
            let Some(resource) = obj.get("resource").and_then(Value::as_object) else {
                return String::new();
            };

            if let Some(text) = resource.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                return text.to_string();
            }

            resource
                .get("uri")
                .and_then(Value::as_str)
                .map(|uri| format!("[{uri}]"))
                .unwrap_or_default()
        }
        Some("image") => String::new(),
        _ => String::new(),
    }
}
