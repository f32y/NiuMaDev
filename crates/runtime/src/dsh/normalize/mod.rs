//! DSH protocol normalization across launch config, catalogs, tools, waterfall prompts, and stream updates.

pub use self::catalog::*;
pub use self::launch::*;
pub use self::tools::*;
pub use self::waterfall::*;
pub use crate::drivers::DSH_DEFAULT_COMMAND;

mod catalog;
mod launch;
mod tools;
mod waterfall;

use std::collections::HashSet;

use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, ContextUsage, PlanStep,
    PlanStepStatus, SlashCommand, SlashCommandKind,
};
use nmd_protocol::id::BackgroundTaskId;
use nmd_protocol::utils::normalize_supported_image_media_type;
use serde_json::{Value, json};

use crate::agent_client::{
    ClientEvent, PromptSubmission, TurnUsageMetricsSample, TurnUsageMetricsScope,
    extract_inline_image_from_block,
};
use crate::normalize_common::json_u64;

pub const DSH_PLAN_MODE_ID: &str = "plan";
pub const DSH_BYPASS_MODE_ID: &str = "danger-full-access";
pub const DSH_DEFAULT_MODE_ID: &str = "workspace-write";
pub const DSH_CUSTOM_MODE_ID: &str = "custom";
pub const DSH_DEFAULT_PROVIDER_ID: &str = "deepseek-official";

#[cfg(any(test, feature = "test-support"))]
pub const DSH_DEFAULT_PACKAGE: &str = "@deepseek-ai/dsh@0.2.2-rc.5";

const MAX_TOOL_OUTPUT_CHARS: usize = 256 * 1024;
const MAX_SERVER_NAME_LEN: usize = 32;

pub fn map_prompt_to_dsh_content(submission: &PromptSubmission) -> Vec<Value> {
    let mut parts = Vec::new();

    if !submission.text.is_empty() {
        parts.push(json!({
            "type": "text",
            "text": submission.text,
        }));
    }

    for image in &submission.images {
        if let Some(mime) = normalize_supported_image_media_type(&image.media_type)
            && !image.base64_data.is_empty()
        {
            parts.push(json!({
                "type": "image",
                "mediaType": mime,
                "data": image.base64_data,
            }));
        } else if !image.media_type.is_empty() {
            parts.push(json!({
                "type": "text",
                "text": format!("[Unsupported image attachment omitted: {}]", image.media_type),
            }));
        }
    }

    for reference in &submission.references {
        let label = if reference.relative_path.is_empty() {
            &reference.absolute_path
        } else {
            &reference.relative_path
        };

        let path = if reference.absolute_path.is_empty() {
            &reference.relative_path
        } else {
            &reference.absolute_path
        };

        if !label.is_empty() {
            parts.push(json!({
                "type": "text",
                "text": format!("@{label} ({path})"),
            }));
        }
    }

    parts
}

pub fn extract_dsh_assistant_usage_metrics(data: &Value) -> Option<TurnUsageMetricsSample> {
    let record = data.as_object()?;

    if let Some(sample) = record.get("usage").and_then(parse_dsh_token_usage_sample) {
        return Some(sample);
    }

    let stream = record.get("stream").and_then(Value::as_array)?;

    for item in stream.iter().rev() {
        let Some(item_obj) = item.as_object() else {
            continue;
        };

        if item_obj.get("type").and_then(Value::as_str) != Some("chunk") {
            continue;
        }

        let Some(chunk) = item_obj.get("chunk").and_then(Value::as_object) else {
            continue;
        };

        if chunk.get("type").and_then(Value::as_str) == Some("usage")
            && let Some(sample) = chunk.get("usage").and_then(parse_dsh_token_usage_sample)
        {
            return Some(sample);
        }
    }

    None
}

fn parse_dsh_token_usage_sample(raw: &Value) -> Option<TurnUsageMetricsSample> {
    let obj = raw.as_object()?;
    let input_tokens = json_u64(obj.get("inputTokens"))?;
    let output_tokens = json_u64(obj.get("outputTokens"))?;
    let cached_read_tokens = json_u64(obj.get("cacheReadTokens"));
    let cache_write_tokens = json_u64(obj.get("cacheWriteTokens"));

    let total_input_tokens = input_tokens
        .saturating_add(cached_read_tokens.unwrap_or(0))
        .saturating_add(cache_write_tokens.unwrap_or(0));

    Some(TurnUsageMetricsSample {
        scope: TurnUsageMetricsScope::Step,
        call_id: None,
        total_input_tokens: Some(total_input_tokens),
        cached_read_tokens,
        cache_write_tokens,
        output_tokens: Some(output_tokens),
        cumulative_output_tokens: None,
        thought_tokens: None,
        api_ttft_ms: None,
    })
}

pub fn normalize_dsh_context_pressure(raw: &Value) -> Option<ContextUsage> {
    let obj = raw.as_object()?;

    let used = obj
        .get("projectedTokens")
        .or_else(|| obj.get("pressureTokens"))
        .and_then(Value::as_f64)?;

    let window = obj.get("contextWindow").and_then(Value::as_f64)?;

    if !used.is_finite() || !window.is_finite() || window <= 0.0 {
        return None;
    }

    Some(ContextUsage {
        used_tokens: used.max(0.0).round() as u64,
        window_tokens: window.round() as u64,
    })
}

pub fn normalize_dsh_todos_to_plan(raw: &Value) -> Vec<PlanStep> {
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };

    items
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

            Some(PlanStep {
                content: content.to_string(),
                status,
                priority: None,
            })
        })
        .collect()
}

pub fn normalize_dsh_commands_and_skills(
    commands_val: Option<&Value>,
    skills_val: Option<&Value>,
) -> Vec<SlashCommand> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for (source, kind) in [
        (commands_val, SlashCommandKind::Command),
        (skills_val, SlashCommandKind::Skill),
    ] {
        let Some(source) = source else {
            continue;
        };

        let items = source
            .as_array()
            .or_else(|| source.get("items").and_then(Value::as_array))
            .or_else(|| source.get("commands").and_then(Value::as_array))
            .or_else(|| source.get("skills").and_then(Value::as_array));

        let Some(entries) = items else {
            continue;
        };

        for entry in entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };

            let Some(name) = obj
                .get("name")
                .and_then(Value::as_str)
                .map(|raw| raw.trim().trim_start_matches('/').trim())
                .filter(|val| !val.is_empty())
            else {
                continue;
            };

            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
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

            let path = obj
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            out.push(SlashCommand {
                name: name.to_string(),
                description,
                kind,
                argument_hint,
                path,
            });
        }
    }

    out
}

pub fn extract_dsh_session_title(projections: &Value) -> Option<String> {
    let obj = projections.as_object()?;

    if let Some(title) = obj
        .get("sessionTitle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        return Some(title.to_string());
    }

    if let Some(title) = obj
        .get("sessionTitle")
        .and_then(Value::as_object)
        .and_then(|inner| inner.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        return Some(title.to_string());
    }

    obj.get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

pub fn extract_assistant_stream_record_updates(records: &[Value]) -> Vec<ClientEvent> {
    let mut updates = Vec::new();

    for raw in records {
        let Some(obj) = raw.as_object() else {
            continue;
        };

        match obj.get("type").and_then(Value::as_str) {
            Some("text-chunks") => {
                if let Some(texts) = obj.get("texts").and_then(Value::as_array) {
                    let combined: String = texts.iter().filter_map(Value::as_str).collect();

                    if !combined.is_empty() {
                        updates.push(ClientEvent::AssistantTextDelta { delta: combined });
                    }
                }
            }
            Some("reasoning-chunks") => {
                if let Some(texts) = obj.get("texts").and_then(Value::as_array) {
                    let combined: String = texts.iter().filter_map(Value::as_str).collect();

                    if !combined.is_empty() {
                        updates.push(ClientEvent::ThoughtTextDelta { delta: combined });
                    }
                }
            }
            Some("chunk") => {
                if let Some(chunk_val) = obj.get("chunk")
                    && let Some(chunk) = chunk_val.as_object()
                {
                    let chunk_type = chunk.get("type").and_then(Value::as_str);

                    if let Some(image) = extract_inline_image_from_block(Some(chunk_val)) {
                        updates.push(ClientEvent::AssistantImage(image));
                    } else if let Some(text) = chunk
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if chunk_type == Some("text-delta") {
                            updates.push(ClientEvent::AssistantTextDelta {
                                delta: text.to_string(),
                            });
                        } else if chunk_type == Some("reasoning-delta") {
                            updates.push(ClientEvent::ThoughtTextDelta {
                                delta: text.to_string(),
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    updates
}

pub fn normalize_dsh_job_view(raw: &Value) -> Option<BackgroundTask> {
    let obj = raw.as_object()?;

    let task_id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())?
        .to_string();

    let kind_str = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    let kind = if kind_str.contains("bash")
        || kind_str.contains("shell")
        || kind_str.contains("command")
        || kind_str.contains("exec")
    {
        BackgroundTaskKind::Command
    } else if kind_str.contains("workflow") {
        BackgroundTaskKind::Workflow
    } else if kind_str.contains("monitor")
        || kind_str.contains("watch")
        || kind_str.contains("cron")
    {
        BackgroundTaskKind::Monitor
    } else {
        BackgroundTaskKind::Unknown
    };

    let status = match obj.get("status").and_then(Value::as_str) {
        Some("running") => BackgroundTaskStatus::Running,
        Some("stopping") => BackgroundTaskStatus::Stopping,
        Some("completed") => BackgroundTaskStatus::Completed,
        Some("killed") => BackgroundTaskStatus::Stopped,
        Some("failed") => BackgroundTaskStatus::Failed,
        _ => BackgroundTaskStatus::Unknown,
    };

    let is_active = matches!(
        status,
        BackgroundTaskStatus::Running | BackgroundTaskStatus::Stopping
    );

    let detail = obj
        .get("detail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);

    let (summary, error) = if status == BackgroundTaskStatus::Failed {
        (None, detail)
    } else {
        (detail, None)
    };

    let started_at_ms = obj.get("startedAt").and_then(Value::as_u64).unwrap_or(0);
    let settled_at_ms = obj.get("finishedAt").and_then(Value::as_u64);

    Some(BackgroundTask {
        task_id: BackgroundTaskId::from(task_id),
        group_id: "default".to_string(),
        task_kind: kind,
        label: obj
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("Background job")
            .to_string(),
        status,
        started_at_ms,
        settled_at_ms,
        progress: obj
            .get("progress")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        summary,
        error,
        can_stop: Some(is_active),
        has_output: Some(
            is_active
                || obj
                    .get("output")
                    .and_then(|o| o.get("total"))
                    .and_then(Value::as_u64)
                    .is_some_and(|total| total > 0),
        ),
        ..BackgroundTask::default()
    })
}

pub fn is_dsh_auth_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();

    lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("deepseek_api_key")
        || lower.contains("authentication")
        || lower.contains("api key")
}
