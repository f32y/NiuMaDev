//! Codex item lifecycle, plan, usage, diff, and tool result normalization.

pub use self::catalog::*;
pub use self::interactions::*;
pub use self::skills::*;
pub use self::subagent::*;

mod catalog;
mod interactions;
mod skills;
mod subagent;

use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{
    ContextUsage, ContextUsageScope, PlanStep, PlanStepStatus, ScopedTokenUsage,
    TokenUsageBreakdown, ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType, ToolLocation,
};
use serde_json::{Map, Value};

use crate::agent_client::{
    InlineImageSource, ToolCallUpdateData, TranscriptEvent, TurnUsageMetricsSample,
    TurnUsageMetricsScope, extract_inline_images_from_value,
};
use crate::diff_builder::build_precomputed_unified_diff;
use crate::mcp_approvals::format_mcp_tool_display;
use crate::normalize_common::{json_u64, truncate_chars, truncate_single_line};

pub const CODEX_FULL_ACCESS_UI_MODE: &str = "full-access";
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

fn parse_codex_token_usage_breakdown(entry: &Value) -> Option<TokenUsageBreakdown> {
    let obj = entry.as_object()?;

    Some(TokenUsageBreakdown {
        total_tokens: json_u64(obj.get("totalTokens"))?,
        input_tokens: json_u64(obj.get("inputTokens")),
        cache_read_input_tokens: json_u64(obj.get("cachedInputTokens")),
        cache_write_input_tokens: json_u64(obj.get("cacheWriteInputTokens")),
        output_tokens: json_u64(obj.get("outputTokens")),
        reasoning_output_tokens: json_u64(obj.get("reasoningOutputTokens")),
    })
}

pub fn extract_codex_context_usage(token_usage: &Value) -> Option<ContextUsage> {
    let obj = token_usage.as_object()?;

    let window = obj
        .get("modelContextWindow")
        .and_then(Value::as_u64)
        .filter(|&val| val > 0)
        .unwrap_or(0);

    let last = obj.get("last").and_then(parse_codex_token_usage_breakdown);
    let total = obj.get("total").and_then(parse_codex_token_usage_breakdown);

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
    let obj = token_usage.as_object()?;
    let last = obj.get("last").and_then(Value::as_object);
    let total = obj.get("total").and_then(Value::as_object);

    let last_input = last.and_then(|entry| json_u64(entry.get("inputTokens")));
    let last_cached_read = last.and_then(|entry| json_u64(entry.get("cachedInputTokens")));
    let last_cache_write = last.and_then(|entry| json_u64(entry.get("cacheWriteInputTokens")));
    let raw_last_output = last.and_then(|entry| json_u64(entry.get("outputTokens")));

    let last_reasoning_output = last.and_then(|entry| json_u64(entry.get("reasoningOutputTokens")));

    let last_output = match (raw_last_output, last_reasoning_output) {
        (Some(val), _) if val > 0 => Some(val),
        (_, Some(reasoning)) if reasoning > 0 => Some(reasoning),
        (raw, _) => raw,
    };

    let total_output = total.and_then(|entry| json_u64(entry.get("outputTokens")));

    let total_reasoning_output =
        total.and_then(|entry| json_u64(entry.get("reasoningOutputTokens")));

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
        decode_ms: None,
        cumulative_output_tokens,
        thought_tokens: last_reasoning_output,
        api_ttft_ms: None,
    })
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
                truncate_single_line(command.unwrap_or("shell command"), 80)
            );

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: "commandExecution".to_string(),
                title,
                tool_kind: ToolCallType::Execute,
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
                tool_kind: ToolCallType::Edit,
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
                tool_kind: ToolCallType::Other,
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
                format!("Search: {}", truncate_single_line(query, 80))
            };

            Some(TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from(item_id),
                name: "webSearch".to_string(),
                title,
                tool_kind: ToolCallType::Fetch,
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
                tool_kind: ToolCallType::Read,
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
                tool_type: Some(ToolCallType::Execute),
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
                tool_type: Some(ToolCallType::Edit),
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
                tool_type: Some(ToolCallType::Other),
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
            tool_type: None,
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
                tool_type: Some(ToolCallType::Read),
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
            "add" => ToolDiffChangeType::Added,
            "delete" => ToolDiffChangeType::Deleted,
            _ => ToolDiffChangeType::Edited,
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nmd_protocol::chat::{SlashCommand, SlashCommandType};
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
