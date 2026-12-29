//! DSH protocol normalization across launch config, catalogs, tools, waterfall prompts, and stream updates.

pub use self::catalog::*;
pub use self::launch::*;
pub use self::tools::*;
pub use self::waterfall::*;

mod catalog;
mod launch;
mod tools;
mod waterfall;

use std::collections::HashSet;

use nmd_agent_core::agent_client::{
    PromptSubmission, TranscriptEvent, TurnUsageMetricsSample, TurnUsageMetricsScope,
    extract_inline_image_from_block,
};
use nmd_agent_core::auth_errors::is_common_auth_error;
use nmd_agent_core::json_serde::{
    default_on_error, lenient_opt_f64, lenient_opt_u64, lenient_u64, non_empty_trimmed,
    parse_value_ref,
};
use nmd_agent_core::normalize_common::{
    contains_any_ascii_ci, join_non_empty_streams, json_u64, normalize_plan_steps,
};
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::BackgroundTaskId;
use nmd_base::utils::normalize_supported_image_media_type;
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskStatus, BackgroundTaskType, ChatSessionStats, ContextComposition,
    ContextSegment, ContextUsage, ContextUsageScope, PlanStep, ScopedTokenUsage, SlashCommand,
    SlashCommandType, TokenUsageBreakdown,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub const DSH_PLAN_MODE_ID: &str = "plan";
pub const DSH_BYPASS_MODE_ID: &str = "danger-full-access";
pub const DSH_DEFAULT_MODE_ID: &str = "workspace-write";
pub const DSH_CUSTOM_MODE_ID: &str = "custom";
pub const DSH_DEFAULT_PROVIDER_ID: &str = "deepseek-official";
pub const DSH_CUSTOM_PROVIDER_ID: &str = "niumadev-custom";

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

/// Extracts per-step usage and exact `decode_ms = event.time - firstTokenTime` from a durable DSH
/// `assistant/message` event, mirroring DSH's `sessionStats` projection logic.
pub fn extract_dsh_assistant_event_usage_metrics(
    event: &Map<String, Value>,
) -> Option<TurnUsageMetricsSample> {
    let data = event.get("data")?;
    let mut sample = extract_dsh_assistant_usage_metrics(data)?;

    if let Some(completed_ms) = json_u64(event.get("time"))
        && let Some(stream) = data.get("stream").and_then(Value::as_array)
        && let Some(first_token_ms) = extract_dsh_assistant_stream_first_token_time(stream)
    {
        sample.decode_ms = Some(completed_ms.saturating_sub(first_token_ms));
    }

    Some(sample)
}

/// Scans a compact DSH `assistant/message` stream for the first token delta timestamp, matching
/// DSH's `assistantStreamFirstTokenTime` (`isTokenDelta` + packed run reconstruction).
pub fn extract_dsh_assistant_stream_first_token_time(stream: &[Value]) -> Option<u64> {
    for record in stream {
        let Some(obj) = record.as_object() else {
            continue;
        };

        match obj.get("type").and_then(Value::as_str) {
            Some("chunk") => {
                let Some(chunk) = obj.get("chunk").and_then(Value::as_object) else {
                    continue;
                };

                let is_token = match chunk.get("type").and_then(Value::as_str) {
                    Some("text-delta" | "reasoning-delta") => chunk
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.is_empty()),
                    Some("tool-call-delta") => {
                        chunk
                            .get("argumentsDelta")
                            .and_then(Value::as_str)
                            .is_some_and(|args| !args.is_empty())
                            || chunk.get("name").is_some_and(|val| !val.is_null())
                    }
                    _ => false,
                };

                if is_token && let Some(time) = json_u64(obj.get("time")) {
                    return Some(time);
                }
            }
            Some("text-chunks" | "reasoning-chunks") => {
                if let Some(time) = first_packed_run_token_time(obj, "texts") {
                    return Some(time);
                }
            }
            Some("tool-call-chunks") => {
                if obj.get("name").is_some_and(|val| !val.is_null())
                    && let Some(time0) = json_u64(obj.get("time0"))
                {
                    return Some(time0);
                }
                if let Some(time) = first_packed_run_token_time(obj, "args") {
                    return Some(time);
                }
            }
            _ => {}
        }
    }

    None
}

fn first_packed_run_token_time(obj: &Map<String, Value>, fragments_key: &str) -> Option<u64> {
    let fragments = obj.get(fragments_key).and_then(Value::as_array)?;
    let mut time = json_u64(obj.get("time0"))?;
    let dt = obj.get("dt").and_then(Value::as_array);

    for (index, fragment) in fragments.iter().enumerate() {
        if index > 0 {
            let delta = dt
                .and_then(|arr| arr.get(index - 1))
                .and_then(|val| json_u64(Some(val)))?;
            time = time.saturating_add(delta);
        }

        if fragment.as_str().is_some_and(|text| !text.is_empty()) {
            return Some(time);
        }
    }

    None
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshTokenUsageProjectionDto {
    #[serde(deserialize_with = "lenient_opt_u64")]
    uncached_input_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    cache_read_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    cache_write_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    output_tokens: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshSessionStatsDto {
    #[serde(deserialize_with = "lenient_u64")]
    turns: u64,
    #[serde(deserialize_with = "lenient_u64")]
    steps: u64,
    #[serde(deserialize_with = "lenient_u64")]
    llm_ms: u64,
    #[serde(deserialize_with = "lenient_u64")]
    tool_ms: u64,
    #[serde(deserialize_with = "lenient_opt_u64")]
    decode_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    decode_ms: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshStepUsageDto {
    #[serde(deserialize_with = "lenient_opt_u64")]
    input_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    output_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    cache_read_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    cache_write_tokens: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshContextBreakdownDto {
    #[serde(deserialize_with = "lenient_opt_u64")]
    system_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    tools_tokens: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    message_tokens: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshContextPressureDto {
    #[serde(deserialize_with = "lenient_opt_f64")]
    projected_tokens: Option<f64>,
    #[serde(deserialize_with = "lenient_opt_f64")]
    pressure_tokens: Option<f64>,
    #[serde(deserialize_with = "lenient_opt_f64")]
    context_window: Option<f64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshCommandEntryDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    name: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    description: Option<String>,
    #[serde(alias = "argument_hint", deserialize_with = "non_empty_trimmed")]
    argument_hint: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DshSessionTitleFieldDto {
    Text(String),
    Object {
        #[serde(default, deserialize_with = "non_empty_trimmed")]
        title: Option<String>,
    },
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshSessionTitleDto {
    #[serde(deserialize_with = "default_on_error")]
    session_title: Option<DshSessionTitleFieldDto>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    title: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct DshJobOutputObjectDto {
    #[serde(deserialize_with = "lenient_u64")]
    pub(crate) total: u64,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) text: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) preview: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) tail: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) content: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) stdout: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) stderr: Option<String>,
    #[serde(
        alias = "output_file",
        alias = "path",
        alias = "file",
        deserialize_with = "non_empty_trimmed"
    )]
    pub(crate) output_file: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum DshJobOutputFieldDto {
    Text(String),
    Object(DshJobOutputObjectDto),
}

pub(crate) struct ExtractedDshJobOutput {
    pub(crate) preview: Option<String>,
    pub(crate) output_file: Option<String>,
    pub(crate) has_bytes: bool,
}

pub(crate) fn extract_dsh_job_output(
    direct_preview: Option<String>,
    direct_file: Option<String>,
    output_field: Option<DshJobOutputFieldDto>,
) -> ExtractedDshJobOutput {
    let mut preview = direct_preview.filter(|s| !s.trim().is_empty());
    let mut output_file = direct_file.filter(|s| !s.trim().is_empty());
    let mut has_bytes = false;

    match output_field {
        Some(DshJobOutputFieldDto::Text(text)) => {
            if !text.trim().is_empty() {
                has_bytes = true;
                if preview.is_none() {
                    preview = Some(text);
                }
            }
        }
        Some(DshJobOutputFieldDto::Object(obj)) => {
            has_bytes = obj.total > 0;

            if output_file.is_none() {
                output_file = obj.output_file;
            }

            if preview.is_none() {
                preview = obj
                    .text
                    .or(obj.preview)
                    .or(obj.tail)
                    .or(obj.content)
                    .or_else(|| {
                        join_non_empty_streams(obj.stdout.as_deref(), obj.stderr.as_deref())
                    });
            }
        }
        None => {}
    }

    let preview = preview.map(|raw| truncate_chars_plain(&raw, 4096));

    ExtractedDshJobOutput {
        has_bytes: has_bytes || preview.is_some() || output_file.is_some(),
        preview,
        output_file,
    }
}

pub(crate) fn map_dsh_job_task_type(kind: Option<&str>) -> BackgroundTaskType {
    let kind_str = kind.unwrap_or("").to_ascii_lowercase();

    if kind_str.contains("bash")
        || kind_str.contains("shell")
        || kind_str.contains("command")
        || kind_str.contains("exec")
    {
        BackgroundTaskType::Command
    } else if kind_str.contains("workflow") {
        BackgroundTaskType::Workflow
    } else if kind_str.contains("monitor")
        || kind_str.contains("watch")
        || kind_str.contains("cron")
    {
        BackgroundTaskType::Monitor
    } else {
        BackgroundTaskType::Unknown
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshJobViewDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    id: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    detail: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    label: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    command: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    cwd: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    progress: Option<String>,
    #[serde(deserialize_with = "lenient_u64")]
    started_at: u64,
    #[serde(deserialize_with = "lenient_opt_u64")]
    finished_at: Option<u64>,
    #[serde(alias = "exit_code", deserialize_with = "default_on_error")]
    exit_code: Option<i32>,
    #[serde(alias = "output_preview", deserialize_with = "non_empty_trimmed")]
    output_preview: Option<String>,
    #[serde(alias = "output_file", deserialize_with = "non_empty_trimmed")]
    output_file: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    error: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    output: Option<DshJobOutputFieldDto>,
}

/// Normalizes DSH's whole-session `tokenUsage` projection in a single pass into both
/// the structured [`TokenUsageBreakdown`] and the session-scoped [`TurnUsageMetricsSample`].
pub fn normalize_dsh_token_usage(
    raw: &Value,
) -> (Option<TokenUsageBreakdown>, Option<TurnUsageMetricsSample>) {
    let Some(dto) = parse_value_ref::<DshTokenUsageProjectionDto>(raw) else {
        return (None, None);
    };

    let breakdown = if dto.uncached_input_tokens.is_none()
        && dto.cache_read_tokens.is_none()
        && dto.cache_write_tokens.is_none()
        && dto.output_tokens.is_none()
    {
        None
    } else {
        let input_total = dto
            .uncached_input_tokens
            .unwrap_or(0)
            .saturating_add(dto.cache_read_tokens.unwrap_or(0))
            .saturating_add(dto.cache_write_tokens.unwrap_or(0));
        let total_tokens = input_total.saturating_add(dto.output_tokens.unwrap_or(0));

        Some(TokenUsageBreakdown {
            total_tokens,
            input_tokens: Some(input_total),
            cache_read_input_tokens: Some(dto.cache_read_tokens.unwrap_or(0)),
            cache_write_input_tokens: Some(dto.cache_write_tokens.unwrap_or(0)),
            output_tokens: Some(dto.output_tokens.unwrap_or(0)),
            reasoning_output_tokens: None,
        })
    };

    let metrics = dto.uncached_input_tokens.map(|uncached_input| {
        let cache_read = dto.cache_read_tokens.unwrap_or(0);
        let cache_write = dto.cache_write_tokens.unwrap_or(0);
        let total_input_tokens = uncached_input
            .saturating_add(cache_read)
            .saturating_add(cache_write);

        TurnUsageMetricsSample {
            scope: TurnUsageMetricsScope::Session,
            call_id: None,
            total_input_tokens: Some(total_input_tokens),
            cached_read_tokens: Some(cache_read),
            cache_write_tokens: Some(cache_write),
            output_tokens: None,
            decode_ms: None,
            cumulative_output_tokens: None,
            thought_tokens: None,
            api_ttft_ms: None,
        }
    });

    (breakdown, metrics)
}

/// Normalizes DSH's whole-session `sessionStats` projection in a single pass into both
/// [`ChatSessionStats`] and the session-scoped decode [`TurnUsageMetricsSample`].
pub fn normalize_dsh_session_stats(
    raw: &Value,
) -> (Option<ChatSessionStats>, Option<TurnUsageMetricsSample>) {
    let Some(dto) = parse_value_ref::<DshSessionStatsDto>(raw) else {
        return (None, None);
    };

    let decode_tokens = dto.decode_tokens.unwrap_or(0);
    let decode_ms = dto.decode_ms.unwrap_or(0);

    let stats = if dto.turns == 0
        && dto.steps == 0
        && dto.llm_ms == 0
        && dto.tool_ms == 0
        && decode_tokens == 0
    {
        None
    } else {
        Some(ChatSessionStats {
            turns: dto.turns,
            steps: dto.steps,
            model_ms: dto.llm_ms,
            tool_ms: dto.tool_ms,
            decode_tokens,
            decode_ms,
        })
    };

    let metrics = match (dto.decode_ms, dto.decode_tokens) {
        (Some(decode_ms), Some(decode_tokens)) => Some(TurnUsageMetricsSample {
            scope: TurnUsageMetricsScope::Session,
            call_id: None,
            total_input_tokens: None,
            cached_read_tokens: None,
            cache_write_tokens: None,
            output_tokens: Some(decode_tokens),
            decode_ms: Some(decode_ms),
            cumulative_output_tokens: None,
            thought_tokens: None,
            api_ttft_ms: None,
        }),
        _ => None,
    };

    (stats, metrics)
}

fn parse_dsh_token_usage_sample(raw: &Value) -> Option<TurnUsageMetricsSample> {
    let dto: DshStepUsageDto = parse_value_ref(raw)?;
    let input_tokens = dto.input_tokens?;
    let output_tokens = dto.output_tokens?;
    let total_input_tokens = input_tokens
        .saturating_add(dto.cache_read_tokens.unwrap_or(0))
        .saturating_add(dto.cache_write_tokens.unwrap_or(0));

    Some(TurnUsageMetricsSample {
        scope: TurnUsageMetricsScope::Step,
        call_id: None,
        total_input_tokens: Some(total_input_tokens),
        cached_read_tokens: dto.cache_read_tokens,
        cache_write_tokens: dto.cache_write_tokens,
        output_tokens: Some(output_tokens),
        decode_ms: None,
        cumulative_output_tokens: None,
        thought_tokens: None,
        api_ttft_ms: None,
    })
}

/// Normalizes DSH's `contextBreakdown` projection into [`ContextComposition`].
pub fn normalize_dsh_context_composition(
    raw: &Value,
    context_window: Option<u64>,
) -> Option<ContextComposition> {
    let dto: DshContextBreakdownDto = parse_value_ref(raw)?;

    let segments: Vec<ContextSegment> = [
        ("System prompt", dto.system_tokens),
        ("Tools", dto.tools_tokens),
        ("Messages", dto.message_tokens),
    ]
    .into_iter()
    .filter_map(|(label, tokens)| {
        Some(ContextSegment {
            label: label.to_string(),
            tokens: tokens?,
            color: None,
            deferred: false,
        })
    })
    .collect();

    if segments.is_empty() {
        return None;
    }

    Some(ContextComposition {
        used_tokens: segments.iter().map(|seg| seg.tokens).sum(),
        max_tokens: context_window.filter(|&w| w > 0),
        raw_max_tokens: None,
        auto_compact_threshold: None,
        segments,
    })
}

pub fn build_dsh_context_usage(
    used_tokens: Option<u64>,
    window_tokens: Option<u64>,
    cumulative: Option<TokenUsageBreakdown>,
) -> Option<ContextUsage> {
    let used_tokens = used_tokens?;
    let window_tokens = window_tokens.unwrap_or(0);

    if used_tokens == 0 && window_tokens == 0 {
        return None;
    }

    Some(ContextUsage {
        used_tokens,
        window_tokens,
        current: Some(TokenUsageBreakdown::total_only(used_tokens)),
        cumulative: cumulative.map(|breakdown| ScopedTokenUsage {
            scope: ContextUsageScope::Thread,
            breakdown,
        }),
    })
}

pub fn normalize_dsh_context_pressure(raw: &Value) -> Option<ContextUsage> {
    let dto: DshContextPressureDto = parse_value_ref(raw)?;
    let used = dto.projected_tokens.or(dto.pressure_tokens)?;
    let window = dto.context_window.filter(|&val| val > 0.0)?;
    let used_tokens = used.max(0.0).round() as u64;
    let window_tokens = window.round() as u64;

    Some(ContextUsage {
        used_tokens,
        window_tokens,
        current: Some(TokenUsageBreakdown::total_only(used_tokens)),
        cumulative: None,
    })
}

pub fn normalize_dsh_todos_to_plan(raw: &Value) -> Vec<PlanStep> {
    normalize_plan_steps(Some(raw), &["content"], false)
}

pub fn normalize_dsh_commands_and_skills(
    commands_val: Option<&Value>,
    skills_val: Option<&Value>,
) -> Vec<SlashCommand> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for (source, ty) in [
        (commands_val, SlashCommandType::Command),
        (skills_val, SlashCommandType::Skill),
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

        for entry in entries
            .iter()
            .filter_map(parse_value_ref::<DshCommandEntryDto>)
        {
            let Some(raw_name) = entry.name else {
                continue;
            };

            let name = raw_name.trim_start_matches('/').trim();

            if name.is_empty() || !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }

            out.push(SlashCommand {
                name: name.to_string(),
                description: entry.description.unwrap_or_default(),
                command_type: ty,
                argument_hint: entry.argument_hint,
                path: entry.path,
            });
        }
    }

    out
}

pub fn extract_dsh_session_title(projections: &Value) -> Option<String> {
    let dto: DshSessionTitleDto = parse_value_ref(projections)?;

    let primary = dto.session_title.and_then(|field| match field {
        DshSessionTitleFieldDto::Text(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        DshSessionTitleFieldDto::Object { title } => title,
    });

    primary.or(dto.title)
}

pub fn extract_assistant_stream_record_updates(records: &[Value]) -> Vec<TranscriptEvent> {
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
                        updates.push(TranscriptEvent::AssistantTextDelta(combined));
                    }
                }
            }
            Some("reasoning-chunks") => {
                if let Some(texts) = obj.get("texts").and_then(Value::as_array) {
                    let combined: String = texts.iter().filter_map(Value::as_str).collect();
                    if !combined.is_empty() {
                        updates.push(TranscriptEvent::ThoughtTextDelta(combined));
                    }
                }
            }
            Some("chunk") => {
                if let Some(chunk_val) = obj.get("chunk")
                    && let Some(chunk) = chunk_val.as_object()
                {
                    let chunk_type = chunk.get("type").and_then(Value::as_str);

                    if let Some(image) = extract_inline_image_from_block(Some(chunk_val)) {
                        updates.push(TranscriptEvent::AssistantImage(image));
                    } else if let Some(text) = chunk
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if chunk_type == Some("text-delta") {
                            updates.push(TranscriptEvent::AssistantTextDelta(text.to_string()));
                        } else if chunk_type == Some("reasoning-delta") {
                            updates.push(TranscriptEvent::ThoughtTextDelta(text.to_string()));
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
    let dto: DshJobViewDto = parse_value_ref(raw)?;
    let task_id = dto.id?;
    let ty = map_dsh_job_task_type(dto.kind.as_deref());

    let status = match dto.status.as_deref() {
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

    let (summary, error) = if status == BackgroundTaskStatus::Failed {
        (None, dto.error.or(dto.detail))
    } else {
        (dto.detail, dto.error)
    };

    let extracted = extract_dsh_job_output(dto.output_preview, dto.output_file, dto.output);

    Some(BackgroundTask {
        task_id: BackgroundTaskId::from(task_id),
        group_id: "default".to_string(),
        task_type: ty,
        label: dto
            .label
            .or_else(|| dto.command.clone())
            .unwrap_or_else(|| "Background job".to_string()),
        command: dto.command,
        cwd: dto.cwd,
        status,
        started_at_ms: dto.started_at,
        settled_at_ms: dto.finished_at,
        exit_code: dto.exit_code,
        progress: dto.progress,
        summary,
        error,
        output_preview: extracted.preview,
        output_file: extracted.output_file,
        can_stop: Some(is_active),
        has_output: Some(is_active || extracted.has_bytes),
        ..BackgroundTask::default()
    })
}

pub fn is_dsh_auth_error(message: &str) -> bool {
    is_common_auth_error(message)
        || contains_any_ascii_ci(message, &["deepseek_api_key", "authentication", "api key"])
}
