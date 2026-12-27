//! ACP session update, config option, usage, plan, and command normalization.

pub use self::interactions::{
    NormalizedElicitation, build_permission_response, build_question_elicitation_response,
    build_url_elicitation_response, normalize_elicitation_request, normalize_permission_request,
};

pub(crate) use self::interactions::extract_mcp_target_from_session_update;
pub(crate) use self::tools::extract_mcp_target_from_acp_fields;

mod artifacts;
mod interactions;
mod tools;

#[cfg(test)]
mod tests;

use agent_client_protocol::v1::schema as acp;
use nmd_agent_core::agent_client::{
    ClientEvent, TranscriptEvent, TurnUsageMetricsSample, TurnUsageMetricsScope,
    extract_inline_image_from_block, normalize_chat_title,
};
use nmd_agent_core::json_serde::{
    default_on_error, lenient_opt_u64, lenient_timestamp_ms, lossy_vec, non_empty_trimmed,
    parse_map_ref, parse_value_ref,
};
use nmd_agent_core::normalize_common::{is_elevated_permission_mode, normalize_plan_steps};
use nmd_protocol::chat::{
    ChatConfigOption, ChatConfigOptionCategory, ChatConfigOptionType, ConfigOptionPresentation,
    ConfigSelectOption, ContextUsage, PlanStep, PlanStepStatus, SlashCommand,
};
use serde::Deserialize;
use serde_json::{Map, Number, Value};

use self::artifacts::normalize_artifact_update;
use self::tools::{normalize_tool_call_started_with_meta, normalize_tool_call_update_with_meta};
use crate::acp::subagent_dialects::{
    is_generic_acp_subagent_update_kind, normalize_generic_acp_subagent_update,
};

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
                return vec![ClientEvent::main_transcript(
                    TranscriptEvent::AssistantImage(image),
                )];
            }

            let text = extract_content_block_text(update.get("content"));

            if text.is_empty() {
                Vec::new()
            } else {
                vec![ClientEvent::main_transcript(
                    TranscriptEvent::AssistantTextDelta(text),
                )]
            }
        }
        "agent_thought_chunk" => {
            let text = extract_content_block_text(update.get("content"));

            if text.is_empty() {
                Vec::new()
            } else {
                vec![ClientEvent::main_transcript(
                    TranscriptEvent::ThoughtTextDelta(text),
                )]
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
                    is_elevated_permission: is_elevated_permission_mode(&value, Some(&mode.name)),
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
                option_category: ChatConfigOptionCategory::Mode,
                category: Some("mode".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: mode_state.current_mode_id.to_string(),
                options: choices,
                presentation: None,
            },
        );
    }

    normalized
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AcpCompactionUpdateDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    message: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    summary: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    text: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    status: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    state: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AcpSessionInfoUpdateDto {
    title: Option<String>,
    #[serde(deserialize_with = "lenient_timestamp_ms")]
    updated_at: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AcpCommandInputDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    hint: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AcpCommandEntryDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    name: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    description: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    input: Option<AcpCommandInputDto>,
    #[serde(alias = "argument_hint", deserialize_with = "non_empty_trimmed")]
    argument_hint: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AcpConfigValueDto {
    String(String),
    Bool(bool),
    Number(Number),
}

impl AcpConfigValueDto {
    fn into_string(self) -> String {
        match self {
            Self::String(s) => s,
            Self::Bool(b) => b.to_string(),
            Self::Number(n) => n.to_string(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AcpSelectEntryDto {
    #[serde(deserialize_with = "lossy_vec")]
    options: Vec<AcpSelectEntryDto>,
    value: Option<String>,
    name: Option<String>,
    description: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AcpConfigOptionDto {
    id: Option<String>,
    name: Option<String>,
    category: Option<String>,
    description: Option<String>,
    #[serde(rename = "type")]
    option_type: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    current_value: Option<AcpConfigValueDto>,
    #[serde(deserialize_with = "lossy_vec")]
    options: Vec<AcpSelectEntryDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AcpPromptUsageDto {
    #[serde(alias = "input_tokens", deserialize_with = "lenient_opt_u64")]
    input_tokens: Option<u64>,
    #[serde(alias = "output_tokens", deserialize_with = "lenient_opt_u64")]
    output_tokens: Option<u64>,
    #[serde(alias = "thought_tokens", deserialize_with = "lenient_opt_u64")]
    thought_tokens: Option<u64>,
    #[serde(alias = "cached_read_tokens", deserialize_with = "lenient_opt_u64")]
    cached_read_tokens: Option<u64>,
    #[serde(alias = "cached_write_tokens", deserialize_with = "lenient_opt_u64")]
    cached_write_tokens: Option<u64>,
    #[serde(alias = "total_tokens", deserialize_with = "lenient_opt_u64")]
    total_tokens: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AcpUsageUpdateDto {
    #[serde(deserialize_with = "lenient_opt_u64")]
    used: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    used_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    size: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    window_tokens: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AcpResourceBodyDto {
    text: Option<String>,
    uri: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AcpContentBlockDto {
    #[serde(rename = "type")]
    block_type: Option<String>,
    text: Option<String>,
    name: Option<String>,
    uri: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    resource: Option<AcpResourceBodyDto>,
}

fn extract_compaction_message(update: &Map<String, Value>) -> Option<String> {
    parse_map_ref::<AcpCompactionUpdateDto>(update)
        .and_then(|dto| dto.message.or(dto.summary).or(dto.text))
        .or_else(|| {
            let content = extract_content_block_text(update.get("content"));
            let trimmed = content.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
}

fn is_compaction_update_completed(update: &Map<String, Value>) -> bool {
    let Some(status) =
        parse_map_ref::<AcpCompactionUpdateDto>(update).and_then(|dto| dto.status.or(dto.state))
    else {
        return true;
    };

    matches!(
        status.to_ascii_lowercase().as_str(),
        "completed" | "done" | "finished" | "succeeded" | "ok"
    )
}

fn normalize_session_info_update(update: &Map<String, Value>) -> Option<ClientEvent> {
    let dto: AcpSessionInfoUpdateDto = parse_map_ref(update)?;

    let title = dto
        .title
        .as_deref()
        .map(normalize_chat_title)
        .filter(|val| !val.is_empty());

    if title.is_none() && dto.updated_at.is_none() {
        return None;
    }

    Some(ClientEvent::SessionInfoUpdated {
        title,
        updated_at_ms: dto.updated_at,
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

fn extract_update_steps_input(raw_input: Option<&Value>) -> Option<Vec<PlanStep>> {
    let entries = raw_input?
        .as_object()?
        .get("steps")
        .filter(|val| val.is_array())?;

    Some(normalize_plan_steps(
        Some(entries),
        &["title", "content"],
        false,
    ))
}

fn normalize_plan_entries(raw: Option<&Value>) -> Vec<PlanStep> {
    normalize_plan_steps(raw, &["content"], true)
}

fn normalize_commands(raw: Option<&Value>) -> Vec<SlashCommand> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(parse_value_ref::<AcpCommandEntryDto>)
        .filter_map(|entry| {
            let raw_name = entry.name?;
            let name = raw_name.trim_start_matches('/').trim();

            if name.is_empty() {
                return None;
            }

            let argument_hint = entry
                .input
                .and_then(|input| input.hint)
                .or(entry.argument_hint);

            Some(
                SlashCommand::command(name, entry.description.unwrap_or_default())
                    .with_argument_hint(argument_hint),
            )
        })
        .collect()
}

pub fn normalize_config_options_json(raw: Option<&Value>) -> Vec<ChatConfigOption> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(parse_value_ref::<AcpConfigOptionDto>)
        .filter_map(|dto| {
            let id = dto.id.filter(|val| !val.is_empty())?;
            let name = dto
                .name
                .filter(|val| !val.is_empty())
                .unwrap_or_else(|| id.clone());

            let option_type = match dto.option_type.as_deref() {
                Some("boolean") => ChatConfigOptionType::Boolean,
                _ => ChatConfigOptionType::Select,
            };

            let current_value = dto
                .current_value
                .map(AcpConfigValueDto::into_string)
                .unwrap_or_default();

            let mut choices = Vec::new();

            for choice in dto.options {
                collect_select_options(choice, &mut choices);
            }

            let option_category = ChatConfigOptionCategory::infer(&id, dto.category.as_deref());

            if option_category == ChatConfigOptionCategory::Mode {
                for choice in &mut choices {
                    choice.is_elevated_permission =
                        is_elevated_permission_mode(&choice.value, Some(&choice.name));
                }
            }

            let presentation = if option_type == ChatConfigOptionType::Boolean
                && id.eq_ignore_ascii_case("thinking")
            {
                Some(ConfigOptionPresentation {
                    show_in_summary_pill: false,
                    hide_summary_when_default: false,
                })
            } else if option_type == ChatConfigOptionType::Select
                && (id.eq_ignore_ascii_case("service_tier")
                    || id.eq_ignore_ascii_case("servicetier"))
            {
                Some(ConfigOptionPresentation {
                    show_in_summary_pill: true,
                    hide_summary_when_default: true,
                })
            } else {
                None
            };

            Some(ChatConfigOption {
                id,
                name,
                option_category,
                category: dto.category,
                description: dto.description,
                option_type,
                current_value,
                options: choices,
                presentation,
            })
        })
        .collect()
}

fn collect_select_options(entry: AcpSelectEntryDto, out: &mut Vec<ConfigSelectOption>) {
    if !entry.options.is_empty() {
        for nested in entry.options {
            collect_select_options(nested, out);
        }
        return;
    }

    let Some(value) = entry.value.filter(|val| !val.is_empty()) else {
        return;
    };

    let name = entry
        .name
        .filter(|val| !val.is_empty())
        .unwrap_or_else(|| value.clone());

    out.push(ConfigSelectOption {
        value,
        name,
        description: entry.description,
        is_custom: None,
        is_favorite: None,
        is_elevated_permission: false,
    });
}

/// Extracts turn token and prompt-cache counts from an ACP `PromptResponse.usage` JSON object,
/// handling agents where `inputTokens` either includes or excludes cached tokens by cross-checking
/// `totalTokens`.
pub fn extract_acp_prompt_usage_metrics(usage: &Value) -> Option<TurnUsageMetricsSample> {
    let dto: AcpPromptUsageDto = parse_value_ref(usage)?;
    let raw_input = dto.input_tokens;
    let raw_output = dto.output_tokens;
    let thought_tokens = dto.thought_tokens;
    let cached_read = dto.cached_read_tokens;
    let cached_write = dto.cached_write_tokens;
    let total_tokens = dto.total_tokens;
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
        decode_ms: None,
        cumulative_output_tokens: None,
        thought_tokens,
        api_ttft_ms: None,
    })
}

fn normalize_usage_update(update: &Map<String, Value>) -> Option<ContextUsage> {
    let dto: AcpUsageUpdateDto = parse_map_ref(update)?;
    let used = dto.used.or(dto.used_tokens)?;
    let window = dto.size.or(dto.window_tokens).filter(|&val| val > 0)?;
    Some(ContextUsage::new(used, window))
}

fn extract_content_block_text(block: Option<&Value>) -> String {
    let Some(dto) = block.and_then(parse_value_ref::<AcpContentBlockDto>) else {
        return String::new();
    };

    match dto.block_type.as_deref() {
        Some("text") => dto.text.unwrap_or_default(),
        Some("resource_link") => {
            let label = dto.name.or(dto.uri).unwrap_or_default();

            if label.is_empty() {
                String::new()
            } else {
                format!("[{label}]")
            }
        }
        Some("resource") => {
            let Some(resource) = dto.resource else {
                return String::new();
            };
            if let Some(text) = resource.text.filter(|val| !val.is_empty()) {
                return text;
            }

            resource
                .uri
                .map(|uri| format!("[{uri}]"))
                .unwrap_or_default()
        }
        Some("image") => String::new(),
        _ => String::new(),
    }
}
