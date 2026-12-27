//! Codex item lifecycle, plan, usage, diff, and tool result normalization.

pub use self::catalog::*;
pub use self::interactions::*;
pub use self::skills::*;
pub use self::subagent::*;

mod catalog;
mod interactions;
mod skills;
mod subagent;

use nmd_agent_core::agent_client::{
    InlineImageSource, ToolCallNormalizedMeta, ToolCallUpdateData, TranscriptEvent,
    TurnUsageMetricsSample, TurnUsageMetricsScope, extract_inline_images_from_value,
};
use nmd_agent_core::auth_errors::is_common_auth_error;
use nmd_agent_core::diff_builder::build_precomputed_unified_diff;
use nmd_agent_core::json_serde::{
    default_on_error, lenient_opt_u64, non_empty_trimmed, parse_map_ref, parse_value_ref,
};
use nmd_agent_core::mcp_approvals::format_mcp_tool_display;
use nmd_agent_core::normalize_common::{
    DEFAULT_FULL_ACCESS_MODE_ID, contains_any_ascii_ci, normalize_plan_steps,
};
use nmd_base::format::{collapse_whitespace_truncated, truncate_chars_plain};
use nmd_base::id::ToolCallId;
use nmd_chat_core::{extract_tool_input_summary, summarize_tool_input_text};
use nmd_protocol::chat::{
    ContextUsage, ContextUsageScope, McpToolTarget, PlanStep, ScopedTokenUsage,
    TokenUsageBreakdown, ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType, ToolLocation,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::shared::acp_transport::extract_previewable_image_locations;

pub const CODEX_FULL_ACCESS_UI_MODE: &str = DEFAULT_FULL_ACCESS_MODE_ID;
pub const CODEX_DEFAULT_MODE_ID: &str = "auto";
pub const CODEX_BYPASS_PERMISSIONS_FLAG: &str = "--dangerously-bypass-approvals-and-sandbox";

const MAX_TOOL_OUTPUT_CHARS: usize = 128_000;
const MAX_RAW_INPUT_PREVIEW_CHARS: usize = 4_000;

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
    is_common_auth_error(message)
        || contains_any_ascii_ci(
            message,
            &[
                "401",
                "authentication",
                "openai_api_key",
                "codex login",
                "sign in",
            ],
        )
}

pub fn normalize_codex_plan_steps(raw: Option<&Value>) -> Vec<PlanStep> {
    normalize_plan_steps(raw, &["step", "content"], false)
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum CodexErrorFieldDto {
    Object {
        #[serde(default, deserialize_with = "non_empty_trimmed")]
        message: Option<String>,
    },
    Text(String),
}

impl CodexErrorFieldDto {
    pub(crate) fn into_message(self) -> Option<String> {
        match self {
            Self::Object { message } => message,
            Self::Text(text) => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
        }
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct CodexTokenUsageEntryDto {
    #[serde(deserialize_with = "lenient_opt_u64")]
    pub(super) total_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    input_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    cached_input_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    cache_write_input_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    output_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    reasoning_output_tokens: Option<u64>,
}

impl CodexTokenUsageEntryDto {
    fn to_breakdown(&self) -> Option<TokenUsageBreakdown> {
        Some(TokenUsageBreakdown {
            total_tokens: self.total_tokens?,
            input_tokens: self.input_tokens,
            cache_read_input_tokens: self.cached_input_tokens,
            cache_write_input_tokens: self.cache_write_input_tokens,
            output_tokens: self.output_tokens,
            reasoning_output_tokens: self.reasoning_output_tokens,
        })
    }

    fn effective_output_tokens(&self) -> Option<u64> {
        match (self.output_tokens, self.reasoning_output_tokens) {
            (Some(val), _) if val > 0 => Some(val),
            (_, Some(reasoning)) if reasoning > 0 => Some(reasoning),
            (raw, _) => raw,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct CodexTokenUsagePayloadDto {
    #[serde(deserialize_with = "lenient_opt_u64")]
    model_context_window: Option<u64>,
    #[serde(deserialize_with = "default_on_error")]
    pub(super) last: Option<CodexTokenUsageEntryDto>,
    #[serde(deserialize_with = "default_on_error")]
    pub(super) total: Option<CodexTokenUsageEntryDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CodexItemDto {
    id: Option<String>,
    #[serde(rename = "type")]
    item_type: Option<String>,
    status: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    command: Option<String>,
    server: Option<String>,
    tool: Option<String>,
    query: Option<String>,
    path: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    exit_code: Option<i32>,
    aggregated_output: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexFileChangeKindDto {
    #[serde(rename = "type")]
    kind_type: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexFileChangeDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    path: Option<String>,
    diff: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    kind: Option<CodexFileChangeKindDto>,
}

pub fn extract_codex_context_usage(token_usage: &Value) -> Option<ContextUsage> {
    let dto: CodexTokenUsagePayloadDto = parse_value_ref(token_usage)?;
    let window = dto.model_context_window.unwrap_or(0);
    let last = dto
        .last
        .as_ref()
        .and_then(CodexTokenUsageEntryDto::to_breakdown);
    let total = dto
        .total
        .as_ref()
        .and_then(CodexTokenUsageEntryDto::to_breakdown);

    let (current, cumulative) = match (last, total) {
        (Some(current), total) => (
            current,
            total.map(|breakdown| ScopedTokenUsage {
                scope: ContextUsageScope::Thread,
                breakdown,
            }),
        ),
        (None, Some(total)) => (total, None),
        (None, None) => return None,
    };

    if current.total_tokens == 0 {
        return None;
    }

    Some(ContextUsage {
        used_tokens: current.total_tokens,
        window_tokens: window,
        current: Some(current),
        cumulative,
    })
}

pub fn extract_codex_turn_usage_metrics(token_usage: &Value) -> Option<TurnUsageMetricsSample> {
    let dto: CodexTokenUsagePayloadDto = parse_value_ref(token_usage)?;
    let last = dto.last.unwrap_or_default();
    let total = dto.total.unwrap_or_default();
    let last_output = last.effective_output_tokens();
    let cumulative_output_tokens = total.effective_output_tokens();

    // OpenAI/Codex `inputTokens` includes cached input tokens; guard defensively in case a
    // compatible endpoint reports them separately.
    let total_input_tokens = if last.input_tokens.is_some()
        || last.cached_input_tokens.is_some()
        || last.cache_write_input_tokens.is_some()
    {
        Some(
            last.input_tokens.unwrap_or(0).max(
                last.cached_input_tokens
                    .unwrap_or(0)
                    .saturating_add(last.cache_write_input_tokens.unwrap_or(0)),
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
        cached_read_tokens: last.cached_input_tokens,
        cache_write_tokens: last.cache_write_input_tokens,
        output_tokens: last_output,
        decode_ms: None,
        cumulative_output_tokens,
        thought_tokens: last.reasoning_output_tokens,
        api_ttft_ms: None,
    })
}

pub fn normalize_codex_item_started_event(item: &Map<String, Value>) -> Option<TranscriptEvent> {
    let dto: CodexItemDto = parse_map_ref(item)?;
    let item_id = dto.id?;
    let item_type = dto.item_type?;

    match item_type.as_str() {
        "commandExecution" => {
            let command = dto.command.as_deref();
            let title = format!(
                "Run {}",
                collapse_whitespace_truncated(command.unwrap_or("shell command"), 80)
            );

            let input_summary =
                command.and_then(|cmd| summarize_tool_input_text(cmd, ToolCallType::Execute));

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: "commandExecution".to_string(),
                title,
                tool_kind: ToolCallType::Execute,
                status: map_codex_item_status(dto.status.as_deref()),
                locations: Vec::new(),
                input_text: command.map(|cmd| truncate_chars_plain(cmd, 4_096)),
                normalized: ToolCallNormalizedMeta::default().with_input_summary(input_summary),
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
                tool_kind: ToolCallType::Edit,
                status: map_codex_item_status(dto.status.as_deref()),
                locations,
                input_text: None,
                normalized: ToolCallNormalizedMeta::default(),
            })
        }
        "mcpToolCall" => {
            let server = dto.server.as_deref().unwrap_or("mcp");
            let tool = dto.tool.as_deref().unwrap_or("tool");
            let qualified = format!("{server}__{tool}");
            let formatted = format_mcp_tool_display(server, Some(tool), item.get("arguments"));

            let title = if formatted.title.is_empty() {
                qualified.clone()
            } else {
                formatted.title
            };

            let mcp_target = McpToolTarget::new(server, Some(tool.to_string()));
            let input_summary =
                extract_tool_input_summary(item.get("arguments"), ToolCallType::Other);

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: qualified,
                title,
                tool_kind: ToolCallType::Other,
                status: map_codex_item_status(dto.status.as_deref()),
                locations: Vec::new(),
                input_text: formatted.input_text,
                normalized: ToolCallNormalizedMeta::default()
                    .with_input_summary(input_summary)
                    .with_mcp_target(mcp_target),
            })
        }
        "webSearch" => {
            let query = dto.query.as_deref().unwrap_or("");

            let title = if query.is_empty() {
                "Web search".to_string()
            } else {
                format!("Search: {}", collapse_whitespace_truncated(query, 80))
            };

            let input_summary = (!query.is_empty())
                .then(|| summarize_tool_input_text(query, ToolCallType::Fetch))
                .flatten();

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: "webSearch".to_string(),
                title,
                tool_kind: ToolCallType::Fetch,
                status: ToolCallStatus::InProgress,
                locations: Vec::new(),
                input_text: None,
                normalized: ToolCallNormalizedMeta::default().with_input_summary(input_summary),
            })
        }
        "imageView" => {
            let path = dto.path.as_deref().unwrap_or("");

            let locations = if path.is_empty() {
                Vec::new()
            } else {
                vec![ToolLocation {
                    path: path.to_string(),
                    line: None,
                }]
            };

            let local_image_paths =
                extract_previewable_image_locations(&locations).unwrap_or_default();

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: "imageView".to_string(),
                title: format!("View {path}"),
                tool_kind: ToolCallType::Read,
                status: ToolCallStatus::InProgress,
                locations,
                input_text: None,
                normalized: ToolCallNormalizedMeta::default()
                    .with_local_image_paths(local_image_paths),
            })
        }
        _ => None,
    }
}

pub fn normalize_codex_item_completed_event(
    item: &Map<String, Value>,
    buffered_command_output: Option<String>,
) -> Option<TranscriptEvent> {
    let dto: CodexItemDto = parse_map_ref(item)?;
    let item_id = dto.id?;
    let item_type = dto.item_type?;

    match item_type.as_str() {
        "commandExecution" => {
            let output = dto
                .aggregated_output
                .as_deref()
                .filter(|val| !val.is_empty())
                .map(|val| truncate_chars_plain(val, MAX_TOOL_OUTPUT_CHARS))
                .or(buffered_command_output);

            Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from(item_id),
                name: Some("commandExecution".to_string()),
                title: None,
                tool_type: Some(ToolCallType::Execute),
                status: Some(map_codex_item_status(dto.status.as_deref())),
                locations: Vec::new(),
                diffs: Vec::new(),
                images: Vec::new(),
                input_text: None,
                output_text: output,
                exit_code: dto.exit_code,
                ..ToolCallUpdateData::default()
            }))
        }
        "fileChange" => Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
            tool_call_id: ToolCallId::from(item_id),
            name: Some("fileChange".to_string()),
            title: None,
            tool_type: Some(ToolCallType::Edit),
            status: Some(map_codex_item_status(dto.status.as_deref())),
            locations: extract_file_change_locations(item.get("changes")),
            diffs: extract_file_change_diffs(item.get("changes")),
            images: Vec::new(),
            input_text: None,
            output_text: None,
            exit_code: None,
            ..ToolCallUpdateData::default()
        })),
        "mcpToolCall" => {
            let server = dto.server.as_deref().unwrap_or("mcp");
            let tool = dto.tool.as_deref().unwrap_or("tool");
            let qualified = format!("{server}__{tool}");
            let formatted = format_mcp_tool_display(server, Some(tool), item.get("arguments"));
            let output_text = extract_mcp_tool_result_text(item.get("result"), item.get("error"));

            let images = extract_inline_images_from_value(
                item.get("result")
                    .and_then(Value::as_object)
                    .and_then(|res| res.get("content")),
            );

            let mcp_target = McpToolTarget::new(server, Some(tool.to_string()));

            Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from(item_id),
                name: Some(qualified),
                title: (!formatted.title.is_empty()).then_some(formatted.title),
                tool_type: Some(ToolCallType::Other),
                status: Some(map_codex_item_status(dto.status.as_deref())),
                locations: Vec::new(),
                diffs: Vec::new(),
                images,
                input_text: formatted.input_text,
                output_text,
                exit_code: None,
                mcp_target,
                ..ToolCallUpdateData::default()
            }))
        }
        "webSearch" => Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
            tool_call_id: ToolCallId::from(item_id),
            name: Some(item_type),
            title: None,
            tool_type: None,
            status: Some(ToolCallStatus::Completed),
            locations: Vec::new(),
            diffs: Vec::new(),
            images: Vec::new(),
            input_text: None,
            output_text: None,
            exit_code: None,
            ..ToolCallUpdateData::default()
        })),
        "imageView" => {
            let path = dto
                .path
                .as_deref()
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

            let local_image_paths =
                extract_previewable_image_locations(&locations).unwrap_or_default();

            Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from(item_id),
                name: Some(item_type),
                title: None,
                tool_type: Some(ToolCallType::Read),
                status: Some(ToolCallStatus::Completed),
                locations,
                diffs: Vec::new(),
                images,
                input_text: None,
                output_text: None,
                exit_code: None,
                local_image_paths,
                ..ToolCallUpdateData::default()
            }))
        }
        _ => None,
    }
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
        .filter_map(parse_value_ref::<CodexFileChangeDto>)
        .filter_map(|change| {
            Some(ToolLocation {
                path: change.path?,
                line: None,
            })
        })
        .collect()
}

fn extract_file_change_diffs(changes: Option<&Value>) -> Vec<ToolDiff> {
    let Some(entries) = changes.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(parse_value_ref::<CodexFileChangeDto>)
        .filter_map(|change| {
            let path = change.path?;
            let raw_diff = change.diff.as_deref().unwrap_or("");

            let change_kind = match change.kind.and_then(|k| k.kind_type).as_deref() {
                Some("add") => ToolDiffChangeType::Added,
                Some("delete") => ToolDiffChangeType::Deleted,
                _ => ToolDiffChangeType::Edited,
            };

            Some(build_precomputed_unified_diff(path, raw_diff, change_kind))
        })
        .collect()
}

fn extract_mcp_tool_result_text(result: Option<&Value>, error: Option<&Value>) -> Option<String> {
    if let Some(err_msg) = error
        .and_then(parse_value_ref::<CodexErrorFieldDto>)
        .and_then(CodexErrorFieldDto::into_message)
    {
        return Some(truncate_chars_plain(&err_msg, MAX_TOOL_OUTPUT_CHARS));
    }

    let result_obj = result.and_then(Value::as_object)?;

    if let Some(entries) = result_obj.get("content").and_then(Value::as_array) {
        let parts: Vec<&str> = entries
            .iter()
            .filter_map(|entry| entry.get("text").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
            .collect();

        if !parts.is_empty() {
            return Some(truncate_chars_plain(
                &parts.join("\n"),
                MAX_TOOL_OUTPUT_CHARS,
            ));
        }
    }

    result_obj
        .get("structuredContent")
        .filter(|val| !val.is_null())
        .and_then(|val| serde_json::to_string(val).ok())
        .map(|text| truncate_chars_plain(&text, MAX_TOOL_OUTPUT_CHARS))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nmd_agent_core::agent_client::PromptSubmission;
    use nmd_protocol::chat::{SlashCommand, SlashCommandType};
    use serde_json::json;

    use super::{
        CODEX_DEFAULT_MODE_ID, CodexConfigSnapshot, build_codex_config_options,
        map_prompt_to_codex_inputs, normalize_codex_skills,
    };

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
        assert_eq!(skills[0].command_type, SlashCommandType::Skill);
        assert_eq!(
            skills[0].path.as_deref(),
            Some("/repo/.codex/skills/review-pr/SKILL.md")
        );

        assert_eq!(skills[1].name, "ui-check");
        assert_eq!(skills[1].description, "Nested short description");
        assert_eq!(skills[1].command_type, SlashCommandType::Skill);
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
            async_question_replies: None,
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
            async_question_replies: None,
        };
        let slash_inputs = map_prompt_to_codex_inputs(&slash_submission, &skills);
        assert_eq!(slash_inputs.len(), 2);
        assert_eq!(slash_inputs[0]["text"], "  $review-pr focus on auth");
        assert_eq!(slash_inputs[1]["type"], "skill");
        assert_eq!(slash_inputs[1]["name"], "review-pr");

        use nmd_chat_core::parse_async_question_reply_message;
        use nmd_protocol::chat::AsyncQuestionAnswer;

        let reply_answers = vec![AsyncQuestionAnswer {
            source_message_id: "msg-codex-1".to_string(),
            question_index: 0,
            question: "Deploy target?".to_string(),
            answer: "Staging".to_string(),
        }];

        let reply_submission = PromptSubmission {
            text: "Deploy target?\nStaging".to_string(),
            images: Vec::new(),
            references: Vec::new(),
            title_prompt: None,
            async_question_replies: Some(reply_answers.clone()),
        };
        let reply_inputs = map_prompt_to_codex_inputs(&reply_submission, &skills);
        assert_eq!(reply_inputs.len(), 1);

        let encoded_text = reply_inputs[0]["text"].as_str().expect("encoded text");
        let parsed = parse_async_question_reply_message(encoded_text).expect("codex markup");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].answer, "Staging");

        let prefixed_submission = PromptSubmission {
            text: "Handoff summary\n\nDeploy target?\nStaging".to_string(),
            images: Vec::new(),
            references: Vec::new(),
            title_prompt: None,
            async_question_replies: Some(reply_answers),
        };
        let prefixed_inputs = map_prompt_to_codex_inputs(&prefixed_submission, &skills);
        let prefixed_text = prefixed_inputs[0]["text"].as_str().expect("prefixed text");
        assert!(prefixed_text.starts_with("Handoff summary\n\n<send_user_message_question_reply>"));
    }

    #[test]
    fn codex_collab_subagent_deltas_handle_multi_receiver_started_completed_and_close() {
        use nmd_protocol::chat::SubagentStatus;

        use super::{
            extract_codex_parent_thread_id, normalize_codex_collab_subagent_deltas,
            normalize_codex_thread_read_history,
        };
        use nmd_agent_core::agent_client::TranscriptEvent;
        use nmd_base::id::SubagentId;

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

        let completed_read = normalize_codex_thread_read_history(
            &json!({
                "thread": {
                    "id": "child-1",
                    "status": { "type": "idle" },
                    "turns": [{
                        "id": "sub-turn-1",
                        "status": "completed",
                        "items": [
                            { "type": "agentMessage", "text": "Finished auditing." }
                        ]
                    }]
                }
            }),
            &SubagentId::from("child-1"),
        )
        .expect("completed history parsed");

        assert_eq!(
            completed_read.summary_patch.as_ref().and_then(|p| p.status),
            Some(SubagentStatus::Completed)
        );
        assert_eq!(
            completed_read
                .summary_patch
                .as_ref()
                .and_then(|p| p.can_stop),
            Some(false)
        );
        assert!(!completed_read.refresh_on_reopen);

        let active_info = super::extract_codex_thread_read_info(&json!({
            "thread": {
                "id": "child-live",
                "status": { "type": "active" },
                "turns": [{
                    "id": "sub-turn-live",
                    "status": "inProgress",
                    "items": []
                }]
            }
        }))
        .expect("active thread info");
        assert_eq!(active_info.subagent_status, Some(SubagentStatus::Running));
        assert_eq!(active_info.active_turn_id.as_deref(), Some("sub-turn-live"));

        let close_completed = json!({
            "id": "call-3",
            "type": "collabAgentToolCall",
            "tool": "closeAgent",
            "receiverThreadIds": ["child-1"],
            "agentsStates": {
                "child-1": { "status": "completed", "message": "Done before close" }
            }
        });

        let close_completed_deltas = normalize_codex_collab_subagent_deltas(
            close_completed.as_object().unwrap(),
            true,
            None,
        );

        assert_eq!(
            close_completed_deltas[0].status,
            Some(SubagentStatus::Completed)
        );

        let not_found = json!({
            "id": "call-4",
            "type": "collabAgentToolCall",
            "tool": "wait",
            "receiverThreadIds": ["child-missing"],
            "agentsStates": {
                "child-missing": { "status": "notFound" }
            }
        });
        let not_found_deltas =
            normalize_codex_collab_subagent_deltas(not_found.as_object().unwrap(), true, None);

        assert_eq!(not_found_deltas[0].status, Some(SubagentStatus::Unknown));
        assert_eq!(not_found_deltas[0].can_stop, Some(false));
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

    #[test]
    fn extract_codex_context_usage_preserves_current_thread_and_categories() {
        use super::{ContextUsageScope, extract_codex_context_usage};

        let payload = serde_json::json!({
            "modelContextWindow": 258_400,
            "last": {
                "totalTokens": 18_500,
                "inputTokens": 16_000,
                "cachedInputTokens": 12_000,
                "cacheWriteInputTokens": 1_000,
                "outputTokens": 2_500,
                "reasoningOutputTokens": 900
            },
            "total": {
                "totalTokens": 92_000,
                "inputTokens": 80_000,
                "cachedInputTokens": 60_000,
                "outputTokens": 12_000,
                "reasoningOutputTokens": 4_000
            }
        });
        let usage = extract_codex_context_usage(&payload).expect("codex usage");

        assert_eq!(usage.used_tokens, 18_500);
        assert_eq!(usage.window_tokens, 258_400);

        let current = usage.current.expect("current breakdown");
        assert_eq!(current.total_tokens, 18_500);
        assert_eq!(current.input_tokens, Some(16_000));
        assert_eq!(current.cache_read_input_tokens, Some(12_000));
        assert_eq!(current.cache_write_input_tokens, Some(1_000));
        assert_eq!(current.output_tokens, Some(2_500));
        assert_eq!(current.reasoning_output_tokens, Some(900));
        let cumulative = usage.cumulative.expect("thread cumulative");
        assert_eq!(cumulative.scope, ContextUsageScope::Thread);
        assert_eq!(cumulative.breakdown.total_tokens, 92_000);
        assert_eq!(cumulative.breakdown.reasoning_output_tokens, Some(4_000));

        let no_window = serde_json::json!({
            "last": { "totalTokens": 5_000 }
        });
        let usage_no_window =
            extract_codex_context_usage(&no_window).expect("usage without window");
        assert_eq!(usage_no_window.window_tokens, 0);
        assert_eq!(usage_no_window.max_tokens(), None);
        assert_eq!(usage_no_window.used_percent(), None);
    }

    #[test]
    fn command_execution_started_collapses_multiline_title_while_preserving_input_text() {
        let multiline_cmd = "\"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe\" -Command \"@'\nimport os, glob, json\nprint(1)\n'@\"";

        let item = serde_json::json!({
            "id": "cmd-1",
            "type": "commandExecution",
            "status": "inProgress",
            "command": multiline_cmd,
        });

        let event =
            super::normalize_codex_item_started_event(item.as_object().expect("json object"))
                .expect("tool call started event");

        let super::TranscriptEvent::ToolCallStarted {
            title, input_text, ..
        } = event
        else {
            panic!("expected ToolCallStarted");
        };

        assert!(
            !title.contains('\n') && !title.contains('\r'),
            "single-line tool title must not contain newlines: {title:?}"
        );
        assert!(title.starts_with("Run \"C:\\\\Program Files\\\\PowerShell\\\\7\\\\pwsh.exe\" -Command \"@' import os, glob,"));
        assert_eq!(input_text.as_deref(), Some(multiline_cmd));
    }
}
