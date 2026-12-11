use std::collections::BTreeMap;

use agent_client_protocol::v1::schema as acp;
use nmd_protocol::chat::{
    ArtifactKind, ArtifactStatus, ChatConfigOption, ChatConfigOptionType, ConfigSelectOption,
    ContextUsage, PermissionOption, PermissionOptionKind, PermissionPrompt, PlanStep,
    PlanStepPriority, PlanStepStatus, QuestionField, QuestionFieldKind, QuestionOption,
    QuestionPrompt, QuestionPromptSource, SlashCommand, ToolCallKind, ToolCallStatus, ToolDiff,
    ToolLocation, UrlPrompt, fold_optional_freeform_fields, format_assistant_reply_preview,
};
use nmd_protocol::id::ToolCallId;
use nmd_protocol::mcp::McpPermissionTarget;
use nmd_protocol::path::normalize_local_path;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::acp::subagent_dialects::{
    client_event_to_transcript_event, extract_meta_subagent_delta, extract_meta_subagent_id,
    is_generic_acp_subagent_update_kind, normalize_generic_acp_subagent_update,
};
use crate::agent_client::{
    ArtifactUpsertData, ClientEvent, InlineImageSource, PermissionDecision, QuestionDecision,
    ToolCallUpdateData, TranscriptEvent, TurnUsageMetricsSample, TurnUsageMetricsScope,
    UrlDecision, extract_inline_image_from_block, extract_inline_images_from_value,
    normalize_chat_title,
};
use crate::diff_builder::build_precomputed_tool_diff;
use crate::external_sessions::paths::parse_timestamp_ms;
use crate::mcp_approvals::{
    extract_mcp_input_summary_and_text, extract_mcp_target_from_acp_fields,
    extract_shell_command_input, format_mcp_tool_display,
};

const MAX_TOOL_OUTPUT_CHARS: usize = 128_000;
const MAX_RAW_INPUT_PREVIEW_CHARS: usize = 4_000;
const TRUNCATED_OUTPUT_PREFIX: &str = "[Earlier output truncated]";

pub fn normalize_tool_kind(raw: Option<&str>) -> ToolCallKind {
    match raw {
        Some("read") => ToolCallKind::Read,
        Some("edit") => ToolCallKind::Edit,
        Some("delete") => ToolCallKind::Delete,
        Some("move") => ToolCallKind::Move,
        Some("search") => ToolCallKind::Search,
        Some("execute") => ToolCallKind::Execute,
        Some("think") => ToolCallKind::Think,
        Some("fetch") => ToolCallKind::Fetch,
        Some("switch_mode") => ToolCallKind::SwitchMode,
        _ => ToolCallKind::Other,
    }
}

pub fn normalize_tool_status(raw: Option<&str>) -> ToolCallStatus {
    match raw {
        Some("pending") => ToolCallStatus::Pending,
        Some("in_progress") => ToolCallStatus::InProgress,
        Some("completed") => ToolCallStatus::Completed,
        Some("failed") => ToolCallStatus::Failed,
        Some("cancelled") => ToolCallStatus::Cancelled,
        _ => ToolCallStatus::InProgress,
    }
}

pub fn normalize_tool_locations(raw: Option<&Value>) -> Vec<ToolLocation> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut locations = Vec::new();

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

        let line = obj
            .get("line")
            .and_then(Value::as_u64)
            .filter(|&val| val > 0)
            .and_then(|val| u32::try_from(val).ok());

        locations.push(ToolLocation {
            path: normalize_path_uri(path),
            line,
        });
    }

    locations
}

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
            .map(|mode| ConfigSelectOption {
                value: mode.id.to_string(),
                name: mode.name.clone(),
                description: mode.description.clone(),
                is_custom: None,
                is_favorite: None,
            })
            .collect();

        normalized.insert(
            0,
            ChatConfigOption {
                id: "mode".to_string(),
                name: "Mode".to_string(),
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

pub fn normalize_permission_request(request: &acp::RequestPermissionRequest) -> PermissionPrompt {
    let raw_tool = serde_json::to_value(&request.tool_call).unwrap_or(Value::Null);
    let fields = raw_tool.as_object();

    let tool_call_id = request.tool_call.tool_call_id.to_string();

    let title = fields
        .and_then(|obj| obj.get("title"))
        .and_then(Value::as_str)
        .filter(|val| !val.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "Permission requested".to_string());

    let tool_kind = normalize_tool_kind(
        fields
            .and_then(|obj| obj.get("kind"))
            .and_then(Value::as_str),
    );

    let raw_input_preview = fields.and_then(|obj| obj.get("rawInput")).and_then(|raw| {
        if raw.is_null() {
            return None;
        }

        let formatted = match raw {
            Value::String(text) => text.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
        };

        let trimmed = formatted.trim();

        if trimmed.is_empty() {
            None
        } else {
            Some(truncate_chars(trimmed, MAX_RAW_INPUT_PREVIEW_CHARS))
        }
    });

    let options = request
        .options
        .iter()
        .map(|opt| PermissionOption {
            option_id: opt.option_id.to_string(),
            name: opt.name.clone(),
            kind: match opt.kind {
                acp::PermissionOptionKind::AllowOnce => PermissionOptionKind::AllowOnce,
                acp::PermissionOptionKind::AllowAlways => PermissionOptionKind::AllowAlways,
                acp::PermissionOptionKind::RejectOnce => PermissionOptionKind::RejectOnce,
                acp::PermissionOptionKind::RejectAlways => PermissionOptionKind::RejectAlways,
                _ => PermissionOptionKind::Other,
            },
            warning: None,
        })
        .collect();

    let request_meta = serde_json::to_value(request)
        .ok()
        .and_then(|val| val.get("_meta").and_then(Value::as_object).cloned());

    let subagent_id = fields
        .and_then(|obj| obj.get("_meta"))
        .and_then(Value::as_object)
        .and_then(|meta| extract_meta_subagent_id(Some(meta)))
        .or_else(|| extract_meta_subagent_id(request_meta.as_ref()));

    let mcp_target = extract_mcp_target_from_acp_fields(fields, request_meta.as_ref());

    PermissionPrompt {
        permission_request_id: Uuid::new_v4().to_string(),
        tool_call_id: ToolCallId::from(tool_call_id),
        title,
        tool_kind,
        is_question: false,
        raw_input_preview,
        options,
        subagent_id,
        subagent_label: None,
        mcp_target,
    }
}

pub(crate) fn extract_mcp_target_from_session_update(
    params: &Value,
) -> Option<(ToolCallId, McpPermissionTarget)> {
    let update = params.get("update").and_then(Value::as_object)?;
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;

    if kind != "tool_call" && kind != "tool_call_update" {
        return None;
    }

    let tool_call_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;

    let target = extract_mcp_target_from_acp_fields(Some(update), None)?;

    Some((ToolCallId::from(tool_call_id), target))
}

pub fn build_permission_response(decision: PermissionDecision) -> acp::RequestPermissionResponse {
    let outcome = match decision {
        PermissionDecision::Selected { option_id } => acp::RequestPermissionOutcome::Selected(
            acp::SelectedPermissionOutcome::new(acp::PermissionOptionId::new(option_id)),
        ),
        PermissionDecision::Cancelled => acp::RequestPermissionOutcome::Cancelled,
    };

    acp::RequestPermissionResponse::new(outcome)
}

pub enum NormalizedElicitation {
    Form(QuestionPrompt),
    Url(UrlPrompt),
    Unsupported,
}

pub fn normalize_elicitation_request(
    request: &acp::CreateElicitationRequest,
) -> NormalizedElicitation {
    let tool_call_id = extract_elicitation_tool_call_id(request.scope());

    let subagent_id = serde_json::to_value(request)
        .ok()
        .and_then(|val| val.get("_meta").and_then(Value::as_object).cloned())
        .and_then(|meta| extract_meta_subagent_id(Some(&meta)));

    match &request.mode {
        acp::ElicitationMode::Form(form) => {
            let schema_json = serde_json::to_value(&form.requested_schema).unwrap_or(Value::Null);
            let fields = parse_elicitation_form_fields(&schema_json);

            if fields.is_empty() {
                return NormalizedElicitation::Unsupported;
            }

            NormalizedElicitation::Form(QuestionPrompt {
                question_request_id: Uuid::new_v4().to_string(),
                source: QuestionPromptSource::ElicitationForm,
                tool_call_id,
                message: (!request.message.trim().is_empty()).then(|| request.message.clone()),
                questions: fields,
                subagent_id,
                subagent_label: None,
            })
        }
        acp::ElicitationMode::Url(url_mode) => {
            let Some(display_host) = validate_http_url_host(&url_mode.url) else {
                return NormalizedElicitation::Unsupported;
            };

            NormalizedElicitation::Url(UrlPrompt {
                elicitation_request_id: Uuid::new_v4().to_string(),
                elicitation_id: url_mode.elicitation_id.to_string(),
                tool_call_id,
                message: request.message.clone(),
                url: url_mode.url.clone(),
                display_host,
                subagent_id,
                subagent_label: None,
            })
        }
        _ => NormalizedElicitation::Unsupported,
    }
}

pub fn build_question_elicitation_response(
    decision: QuestionDecision,
) -> acp::CreateElicitationResponse {
    let action = match decision {
        QuestionDecision::Accepted { answers } => {
            let mut content = BTreeMap::new();

            for (key, value) in answers {
                if let Some(converted) = json_to_elicitation_value(&value) {
                    content.insert(key, converted);
                }
            }

            acp::ElicitationAction::Accept(acp::ElicitationAcceptAction::new().content(content))
        }
        QuestionDecision::Declined => acp::ElicitationAction::Decline,
        QuestionDecision::Cancelled => acp::ElicitationAction::Cancel,
    };

    acp::CreateElicitationResponse::new(action)
}

pub fn build_url_elicitation_response(decision: UrlDecision) -> acp::CreateElicitationResponse {
    let action = match decision {
        UrlDecision::Accepted => {
            acp::ElicitationAction::Accept(acp::ElicitationAcceptAction::new())
        }
        UrlDecision::Declined => acp::ElicitationAction::Decline,
        UrlDecision::Cancelled => acp::ElicitationAction::Cancel,
    };

    acp::CreateElicitationResponse::new(action)
}

fn normalize_tool_call_started_with_meta(update: &Map<String, Value>) -> Vec<ClientEvent> {
    let base_events = normalize_tool_call_started(update);
    let meta = update.get("_meta").and_then(Value::as_object);

    let Some(delta) = extract_meta_subagent_delta(meta) else {
        return base_events;
    };

    let subagent_id = delta.subagent_id.clone();
    let parent_subagent_id = delta.parent_subagent_id.clone();

    let mut out = vec![ClientEvent::SubagentUpserted(delta)];

    for event in base_events {
        if let Some(transcript_event) = client_event_to_transcript_event(event) {
            out.push(ClientEvent::SubagentTranscript {
                subagent_id: subagent_id.clone(),
                parent_subagent_id: parent_subagent_id.clone(),
                event: transcript_event,
            });
        }
    }

    out
}

fn normalize_tool_call_update_with_meta(update: &Map<String, Value>) -> Vec<ClientEvent> {
    let Some(data) = normalize_tool_call_update(update) else {
        return Vec::new();
    };

    let meta = update.get("_meta").and_then(Value::as_object);

    let Some(delta) = extract_meta_subagent_delta(meta) else {
        return vec![ClientEvent::ToolCallUpdated(data)];
    };

    let subagent_id = delta.subagent_id.clone();
    let parent_subagent_id = delta.parent_subagent_id.clone();

    vec![
        ClientEvent::SubagentUpserted(delta),
        ClientEvent::SubagentTranscript {
            subagent_id,
            parent_subagent_id,
            event: TranscriptEvent::ToolCallUpdated(data),
        },
    ]
}

fn normalize_tool_call_started(update: &Map<String, Value>) -> Vec<ClientEvent> {
    let Some(tool_call_id) = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Vec::new();
    };

    let raw_title = update
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Tool call")
        .to_string();

    let name = extract_tool_name(update).unwrap_or_else(|| raw_title.clone());

    if name.eq_ignore_ascii_case("update_steps")
        && let Some(steps) = extract_update_steps_input(update.get("rawInput"))
    {
        return vec![ClientEvent::PlanUpdated(steps)];
    }

    let tool_kind = normalize_tool_kind(update.get("kind").and_then(Value::as_str));

    let (resolved_title, input_text) = resolve_acp_tool_title_and_input(
        update,
        Some(name.as_str()),
        Some(raw_title.as_str()),
        Some(tool_kind),
    );

    let title = resolved_title.unwrap_or(raw_title);
    let status = normalize_tool_status(update.get("status").and_then(Value::as_str));
    let locations = normalize_tool_locations(update.get("locations"));

    let mut events = vec![ClientEvent::ToolCallStarted {
        tool_call_id: ToolCallId::from(tool_call_id),
        name: name.clone(),
        title: title.clone(),
        tool_kind,
        status,
        locations: locations.clone(),
        input_text: input_text.clone(),
    }];

    let extracted = extract_tool_output(update.get("content"), update.get("rawOutput"));

    let detected_artifact =
        extract_artifact_from_tool_call(&name, update.get("rawInput"), &locations);

    if extracted.output_text.is_some()
        || !extracted.diffs.is_empty()
        || !extracted.images.is_empty()
        || extracted.exit_code.is_some()
    {
        events.push(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
            tool_call_id: ToolCallId::from(tool_call_id),
            name: Some(name),
            title: Some(title),
            tool_kind: Some(tool_kind),
            status: Some(status),
            locations,
            diffs: extracted.diffs,
            images: extracted.images,
            input_text,
            output_text: extracted.output_text,
            exit_code: extracted.exit_code,
        }));
    }

    if let Some(artifact) = detected_artifact {
        events.push(ClientEvent::ArtifactUpserted(artifact));
    }

    events
}

fn normalize_artifact_update(update: &Map<String, Value>) -> Option<ArtifactUpsertData> {
    let payload = update
        .get("artifact")
        .and_then(Value::as_object)
        .unwrap_or(update);

    let path = payload
        .get("path")
        .or_else(|| payload.get("filePath"))
        .or_else(|| payload.get("uri"))
        .and_then(Value::as_str)
        .map(normalize_local_path)
        .filter(|s| !s.is_empty());

    let title = payload
        .get("title")
        .or_else(|| payload.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            path.as_deref()
                .and_then(basename_from_path)
                .map(ToString::to_string)
        })?;

    let artifact_id = payload
        .get("artifactId")
        .or_else(|| payload.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| path.clone())
        .unwrap_or_else(|| title.clone());

    let summary = payload
        .get("summary")
        .or_else(|| payload.get("description"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let request_feedback = payload
        .get("requestFeedback")
        .or_else(|| payload.get("request_feedback"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let kind_raw = payload
        .get("artifactKind")
        .or_else(|| payload.get("artifactType"))
        .or_else(|| payload.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    let artifact_kind =
        if kind_raw.contains("plan") || is_plan_artifact_path(path.as_deref().unwrap_or(&title)) {
            ArtifactKind::Plan
        } else if kind_raw.contains("doc") || kind_raw.contains("markdown") {
            ArtifactKind::Document
        } else {
            ArtifactKind::Other
        };

    let status_raw = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    let status = match status_raw.as_str() {
        "approved" | "accepted" | "proceeded" => ArtifactStatus::Approved,
        "dismissed" | "rejected" | "cancelled" => ArtifactStatus::Dismissed,
        "awaiting_review" | "pending_review" | "needs_review" => ArtifactStatus::AwaitingReview,
        _ if request_feedback => ArtifactStatus::AwaitingReview,
        _ => ArtifactStatus::Draft,
    };

    Some(ArtifactUpsertData {
        artifact_id,
        artifact_kind,
        title,
        summary,
        path,
        request_feedback,
        status,
    })
}

fn extract_artifact_from_tool_call(
    tool_name: &str,
    raw_input: Option<&Value>,
    locations: &[ToolLocation],
) -> Option<ArtifactUpsertData> {
    let lower_tool = tool_name.to_ascii_lowercase();

    let is_write_tool = matches!(
        lower_tool.as_str(),
        "write_file" | "edit_file" | "write_to_file" | "replace_file_content" | "write" | "edit"
    );

    let input_obj = raw_input.and_then(Value::as_object);

    if let Some(meta) = input_obj
        .and_then(|obj| {
            obj.get("ArtifactMetadata")
                .or_else(|| obj.get("artifactMetadata"))
        })
        .and_then(Value::as_object)
    {
        let user_facing = meta
            .get("UserFacing")
            .or_else(|| meta.get("userFacing"))
            .and_then(Value::as_bool)
            .unwrap_or(true);

        if !user_facing {
            return None;
        }

        let path = input_obj
            .and_then(|obj| {
                obj.get("Path")
                    .or_else(|| obj.get("path"))
                    .or_else(|| obj.get("TargetFile"))
                    .and_then(Value::as_str)
            })
            .map(normalize_local_path)
            .filter(|s| !s.is_empty())
            .or_else(|| locations.first().map(|loc| loc.path.clone()));

        let title = path
            .as_deref()
            .and_then(basename_from_path)
            .unwrap_or("implementation_plan.md")
            .to_string();

        let summary = meta
            .get("Summary")
            .or_else(|| meta.get("summary"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let request_feedback = meta
            .get("RequestFeedback")
            .or_else(|| meta.get("requestFeedback"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let artifact_kind =
            if is_plan_artifact_path(path.as_deref().unwrap_or(&title)) || request_feedback {
                ArtifactKind::Plan
            } else {
                ArtifactKind::Document
            };

        return Some(ArtifactUpsertData {
            artifact_id: path.clone().unwrap_or_else(|| title.clone()),
            artifact_kind,
            title,
            summary,
            path,
            request_feedback,
            status: if request_feedback {
                ArtifactStatus::AwaitingReview
            } else {
                ArtifactStatus::Draft
            },
        });
    }

    if !is_write_tool {
        return None;
    }

    let path = input_obj
        .and_then(|obj| {
            obj.get("Path")
                .or_else(|| obj.get("path"))
                .or_else(|| obj.get("file_path"))
                .or_else(|| obj.get("TargetFile"))
                .and_then(Value::as_str)
        })
        .map(normalize_local_path)
        .filter(|s| !s.is_empty())
        .or_else(|| locations.first().map(|loc| loc.path.clone()))?;

    if !is_plan_artifact_path(&path) {
        return None;
    }

    let title = basename_from_path(&path)
        .unwrap_or("implementation_plan.md")
        .to_string();

    let summary = input_obj
        .and_then(|obj| {
            obj.get("Content")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)
        })
        .and_then(|content| format_assistant_reply_preview(content, 240));

    Some(ArtifactUpsertData {
        artifact_id: path.clone(),
        artifact_kind: ArtifactKind::Plan,
        title,
        summary,
        path: Some(path),
        request_feedback: true,
        status: ArtifactStatus::AwaitingReview,
    })
}

fn basename_from_path(path: &str) -> Option<&str> {
    path.rsplit(['/', '\\']).find(|part| !part.is_empty())
}

fn is_plan_artifact_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = basename_from_path(&lower).unwrap_or(&lower);

    base == "implementation_plan.md"
        || base == "plan.md"
        || base.ends_with(".plan.md")
        || base.ends_with("_plan.md")
}

fn normalize_tool_call_update(update: &Map<String, Value>) -> Option<ToolCallUpdateData> {
    let tool_call_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;

    let extracted = extract_tool_output(update.get("content"), update.get("rawOutput"));

    let name = extract_tool_name(update);

    let tool_kind = update
        .get("kind")
        .and_then(Value::as_str)
        .map(|raw| normalize_tool_kind(Some(raw)));

    let raw_title = update.get("title").and_then(Value::as_str);

    let (title, input_text) =
        resolve_acp_tool_title_and_input(update, name.as_deref(), raw_title, tool_kind);

    Some(ToolCallUpdateData {
        tool_call_id: ToolCallId::from(tool_call_id),
        name,
        title,
        tool_kind,
        status: update
            .get("status")
            .and_then(Value::as_str)
            .map(|raw| normalize_tool_status(Some(raw))),
        locations: normalize_tool_locations(update.get("locations")),
        diffs: extracted.diffs,
        images: extracted.images,
        input_text,
        output_text: extracted.output_text,
        exit_code: extracted.exit_code,
    })
}

fn is_generic_acp_command_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();

    lower.is_empty()
        || lower == "tool call"
        || lower == "run_command"
        || lower == "run command"
        || lower == "execute"
}

fn resolve_acp_tool_title_and_input(
    update: &Map<String, Value>,
    name: Option<&str>,
    raw_title: Option<&str>,
    tool_kind: Option<ToolCallKind>,
) -> (Option<String>, Option<String>) {
    if name.is_some_and(|n| n.eq_ignore_ascii_case("update_focus")) {
        let title =
            extract_focus_input(update.get("rawInput")).or_else(|| raw_title.map(str::to_string));

        return (title, None);
    }

    let raw_input = update.get("rawInput").or_else(|| update.get("args"));

    if let Some(target) = extract_mcp_target_from_acp_fields(Some(update), None) {
        let formatted =
            format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), raw_input);

        let title = if formatted.title.is_empty() {
            raw_title.map(str::to_string)
        } else {
            Some(formatted.title)
        };

        return (title, formatted.input_text);
    }

    if let Some(title_str) = raw_title
        && title_str
            .trim()
            .to_ascii_lowercase()
            .starts_with("mcp tool")
    {
        let (summary, input_text) = extract_mcp_input_summary_and_text(raw_input);

        let title = match summary {
            Some(detail) if !detail.is_empty() => format!("{}: {detail}", title_str.trim()),
            _ => title_str.to_string(),
        };

        return (Some(title), input_text);
    }

    let is_execute = tool_kind == Some(ToolCallKind::Execute)
        || name.is_some_and(|n| {
            matches!(
                n.to_ascii_lowercase().as_str(),
                "run_command" | "bash" | "shell" | "pwsh" | "exec"
            )
        });

    if is_execute && let Some(cmd) = extract_shell_command_input(raw_input) {
        let title = match raw_title {
            Some(existing) if !is_generic_acp_command_title(existing) => Some(existing.to_string()),
            _ => {
                let compact = cmd.split_whitespace().collect::<Vec<_>>().join(" ");

                let shortened = if compact.chars().count() > 100 {
                    format!("{}…", compact.chars().take(99).collect::<String>())
                } else {
                    compact
                };

                Some(shortened)
            }
        };

        return (title, Some(cmd));
    }

    (raw_title.map(str::to_string), None)
}

fn extract_tool_name(update: &Map<String, Value>) -> Option<String> {
    for key in ["name", "toolName"] {
        if let Some(val) = update
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Some(val.to_string());
        }
    }

    if let Some(meta) = update.get("_meta").and_then(Value::as_object) {
        for key in ["toolName", "name"] {
            if let Some(val) = meta
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return Some(val.to_string());
            }
        }
    }

    None
}

struct ExtractedToolOutput {
    output_text: Option<String>,
    diffs: Vec<ToolDiff>,
    images: Vec<InlineImageSource>,
    exit_code: Option<i32>,
}

fn extract_tool_output(content: Option<&Value>, raw_output: Option<&Value>) -> ExtractedToolOutput {
    let mut parts = Vec::new();
    let mut diffs = Vec::new();
    let mut images = Vec::new();
    let mut exit_code: Option<i32> = None;

    if let Some(entries) = content.and_then(Value::as_array) {
        for entry in entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };

            match obj.get("type").and_then(Value::as_str) {
                Some("diff") => {
                    if let Some(diff) = normalize_diff_entry(obj) {
                        diffs.push(diff);
                    }
                }
                Some("content") => {
                    if let Some(image) = extract_inline_image_from_block(obj.get("content")) {
                        images.push(image);
                    } else {
                        let text = extract_content_block_text(obj.get("content"));

                        if !text.is_empty() {
                            parts.push(text);
                        }
                    }
                }
                Some("text") => {
                    if let Some(text) = obj.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        parts.push(text.to_string());
                    }
                }
                _ => {
                    if let Some(image) = extract_inline_image_from_block(Some(entry)) {
                        images.push(image);
                    } else {
                        let text = extract_content_block_text(Some(entry));

                        if !text.is_empty() {
                            parts.push(text);
                        }
                    }
                }
            }
        }
    }

    if let Some(raw) = raw_output {
        if images.is_empty() {
            if let Some(obj) = raw.as_object() {
                images.extend(extract_inline_images_from_value(obj.get("content")));
            } else {
                images.extend(extract_inline_images_from_value(Some(raw)));
            }
        }

        if let Some(obj) = raw.as_object() {
            if let Some(code) = obj
                .get("exitCode")
                .or_else(|| obj.get("exit_code"))
                .and_then(Value::as_i64)
                .and_then(|val| i32::try_from(val).ok())
            {
                exit_code = Some(code);
            }

            if parts.is_empty() {
                if let Some(stdout) = obj.get("stdout").and_then(Value::as_str)
                    && !stdout.is_empty()
                {
                    parts.push(stdout.to_string());
                }

                if let Some(stderr) = obj.get("stderr").and_then(Value::as_str)
                    && !stderr.is_empty()
                {
                    parts.push(stderr.to_string());
                }

                if parts.is_empty()
                    && let Ok(serialized) = serde_json::to_string(raw)
                    && serialized != "{}"
                {
                    parts.push(serialized);
                }
            }
        } else if parts.is_empty() {
            match raw {
                Value::String(text) if !text.is_empty() => parts.push(text.clone()),
                Value::Null => {}
                other => parts.push(other.to_string()),
            }
        }
    }

    let output_text = if parts.is_empty() {
        None
    } else {
        Some(truncate_chars(&parts.join("\n"), MAX_TOOL_OUTPUT_CHARS))
    };

    ExtractedToolOutput {
        output_text,
        diffs,
        images,
        exit_code,
    }
}

fn normalize_diff_entry(obj: &Map<String, Value>) -> Option<ToolDiff> {
    let raw_path = obj
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())?;

    let path = normalize_path_uri(raw_path);
    let raw_old = obj.get("oldText").and_then(Value::as_str);
    let raw_new = obj.get("newText").and_then(Value::as_str).unwrap_or("");

    let old_has_marker = raw_old.is_some_and(|val| val.starts_with(TRUNCATED_OUTPUT_PREFIX));
    let new_has_marker = raw_new.starts_with(TRUNCATED_OUTPUT_PREFIX);
    let upstream_truncated = old_has_marker || new_has_marker;

    Some(build_precomputed_tool_diff(
        path,
        raw_old,
        raw_new,
        None,
        upstream_truncated,
    ))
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

        result.push(ChatConfigOption {
            id: id.to_string(),
            name,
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
    });
}

/// Extracts turn token and prompt-cache counts from an ACP `PromptResponse.usage` JSON object,
/// handling agents where `inputTokens` either includes or excludes cached tokens by cross-checking
/// `totalTokens`.
pub fn extract_acp_prompt_usage_metrics(usage: &Value) -> Option<TurnUsageMetricsSample> {
    let obj = usage.as_object()?;

    let raw_input = acp_u64(obj.get("inputTokens").or_else(|| obj.get("input_tokens")));
    let raw_output = acp_u64(obj.get("outputTokens").or_else(|| obj.get("output_tokens")));

    let thought_tokens = acp_u64(
        obj.get("thoughtTokens")
            .or_else(|| obj.get("thought_tokens")),
    );

    let cached_read = acp_u64(
        obj.get("cachedReadTokens")
            .or_else(|| obj.get("cached_read_tokens")),
    );

    let cached_write = acp_u64(
        obj.get("cachedWriteTokens")
            .or_else(|| obj.get("cached_write_tokens")),
    );

    let total_tokens = acp_u64(obj.get("totalTokens").or_else(|| obj.get("total_tokens")));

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

fn acp_u64(value: Option<&Value>) -> Option<u64> {
    let raw = value?;

    if let Some(int) = raw.as_u64() {
        return Some(int);
    }

    raw.as_f64()
        .filter(|val| val.is_finite() && *val >= 0.0)
        .map(|val| val.round() as u64)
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

fn extract_elicitation_tool_call_id(scope: &acp::ElicitationScope) -> Option<ToolCallId> {
    let raw = serde_json::to_value(scope).ok()?;

    raw.get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(ToolCallId::from)
}

fn parse_elicitation_form_fields(schema: &Value) -> Vec<QuestionField> {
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
            "boolean" => (QuestionFieldKind::Boolean, Vec::new()),
            "integer" => (QuestionFieldKind::Integer, Vec::new()),
            "number" => (QuestionFieldKind::Number, Vec::new()),
            "array" => {
                let choices = obj
                    .get("items")
                    .and_then(Value::as_object)
                    .map(extract_schema_choices)
                    .unwrap_or_default();

                (QuestionFieldKind::MultiSelect, choices)
            }
            _ => {
                let choices = extract_schema_choices(obj);

                if choices.is_empty() {
                    (QuestionFieldKind::Text, Vec::new())
                } else {
                    (QuestionFieldKind::SingleSelect, choices)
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
            input_kind,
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

fn json_to_elicitation_value(value: &Value) -> Option<acp::ElicitationContentValue> {
    match value {
        Value::String(s) => Some(acp::ElicitationContentValue::String(s.clone())),
        Value::Bool(b) => Some(acp::ElicitationContentValue::Boolean(*b)),
        Value::Number(n) => {
            if let Some(int_val) = n.as_i64() {
                Some(acp::ElicitationContentValue::Integer(int_val))
            } else {
                n.as_f64().map(acp::ElicitationContentValue::Number)
            }
        }
        Value::Array(items) => {
            let strings: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect();

            Some(acp::ElicitationContentValue::StringArray(strings))
        }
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

fn normalize_path_uri(raw: &str) -> String {
    normalize_local_path(raw)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{ArtifactKind, ArtifactStatus, PlanStepStatus};
    use serde_json::json;

    use super::{normalize_diff_entry, normalize_session_update_params, normalize_tool_locations};
    use crate::agent_client::{ClientEvent, InlineImageSource};

    #[test]
    fn normalizes_acp_plan_update_items_markdown_and_plan_removed() {
        let items_payload = json!({
            "update": {
                "sessionUpdate": "plan_update",
                "plan": {
                    "type": "items",
                    "planId": "p-1",
                    "entries": [
                        { "content": "Inspect codebase", "status": "completed", "priority": "high" },
                        { "content": "Build task panel", "status": "in_progress", "priority": "medium" },
                        { "content": "Run tests", "status": "pending", "priority": "low" }
                    ]
                }
            }
        });

        let events = normalize_session_update_params(&items_payload);

        assert_eq!(events.len(), 1);

        match &events[0] {
            ClientEvent::PlanUpdated(steps) => {
                assert_eq!(steps.len(), 3);
                assert_eq!(steps[0].status, PlanStepStatus::Completed);
                assert_eq!(steps[1].status, PlanStepStatus::InProgress);
                assert_eq!(steps[2].status, PlanStepStatus::Pending);
            }
            _ => panic!("expected PlanUpdated event"),
        }

        let md_payload = json!({
            "update": {
                "sessionUpdate": "plan_update",
                "plan": {
                    "type": "markdown",
                    "planId": "p-2",
                    "content": "- [x] Done step\n- [/] Active step\n- [ ] Todo step\n"
                }
            }
        });

        let md_events = normalize_session_update_params(&md_payload);

        match &md_events[0] {
            ClientEvent::PlanUpdated(steps) => {
                assert_eq!(steps.len(), 3);
                assert_eq!(steps[0].content, "Done step");
                assert_eq!(steps[1].status, PlanStepStatus::InProgress);
                assert_eq!(steps[2].content, "Todo step");
            }
            _ => panic!("expected markdown PlanUpdated event"),
        }

        let removed_payload = json!({
            "update": {
                "sessionUpdate": "plan_removed",
                "planId": "p-2"
            }
        });

        let removed_events = normalize_session_update_params(&removed_payload);

        assert!(matches!(
            removed_events.as_slice(),
            [ClientEvent::PlanUpdated(steps)] if steps.is_empty()
        ));
    }

    #[test]
    fn normalizes_update_focus_and_update_steps_tool_calls() {
        let focus_payload = json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-focus-1",
                "name": "update_focus",
                "title": "update_focus",
                "status": "completed",
                "rawInput": {
                    "focus": "Adding Waiting approval state and runtime APIs"
                }
            }
        });

        let focus_events = normalize_session_update_params(&focus_payload);

        assert!(matches!(
            focus_events.as_slice(),
            [ClientEvent::ToolCallStarted { name, title, .. }]
                if name == "update_focus" && title == "Adding Waiting approval state and runtime APIs"
        ));

        let steps_payload = json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-steps-1",
                "name": "update_steps",
                "title": "update_steps",
                "status": "completed",
                "rawInput": {
                    "steps": [
                        { "title": "First step", "status": "done" },
                        { "title": "Second step", "status": "in_progress" }
                    ]
                }
            }
        });

        let steps_events = normalize_session_update_params(&steps_payload);

        match steps_events.as_slice() {
            [ClientEvent::PlanUpdated(steps)] => {
                assert_eq!(steps.len(), 2);
                assert_eq!(steps[0].status, PlanStepStatus::Completed);
                assert_eq!(steps[1].status, PlanStepStatus::InProgress);
            }
            _ => panic!("expected PlanUpdated from update_steps"),
        }
    }

    #[test]
    fn normalizes_assistant_and_tool_inline_images() {
        let msg_payload = json!({
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "image",
                    "mimeType": "image/png",
                    "data": "iVBORw0KGgo="
                }
            }
        });

        let msg_events = normalize_session_update_params(&msg_payload);

        assert!(matches!(
            msg_events.as_slice(),
            [ClientEvent::AssistantImage(InlineImageSource::Base64 {
                media_type: Some(mime),
                base64_data,
            })] if mime == "image/png" && base64_data == "iVBORw0KGgo="
        ));

        let tool_payload = json!({
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-img-1",
                "status": "completed",
                "content": [
                    {
                        "type": "content",
                        "content": {
                            "type": "image",
                            "mimeType": "image/jpeg",
                            "data": "/9j/4AAQ"
                        }
                    },
                    {
                        "type": "text",
                        "text": "Captured viewport"
                    }
                ]
            }
        });

        let tool_events = normalize_session_update_params(&tool_payload);

        match tool_events.as_slice() {
            [ClientEvent::ToolCallUpdated(update)] => {
                assert_eq!(update.output_text.as_deref(), Some("Captured viewport"));
                assert_eq!(update.images.len(), 1);
                assert!(matches!(
                    &update.images[0],
                    InlineImageSource::Base64 {
                        media_type: Some(mime),
                        base64_data,
                    } if mime == "image/jpeg" && base64_data == "/9j/4AAQ"
                ));
            }
            _ => panic!("expected ToolCallUpdated with inline image"),
        }
    }

    #[test]
    fn normalizes_available_commands_update_with_input_hint() {
        let payload = json!({
            "update": {
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    {
                        "name": "/review",
                        "description": "Review branch changes",
                        "input": {
                            "hint": "[branch]"
                        }
                    },
                    {
                        "name": "compact",
                        "description": "Summarize context",
                        "input": {
                            "hint": "   "
                        }
                    }
                ]
            }
        });

        let events = normalize_session_update_params(&payload);

        match events.as_slice() {
            [ClientEvent::CommandsUpdated(commands)] => {
                assert_eq!(commands.len(), 2);
                assert_eq!(commands[0].name, "review");
                assert_eq!(commands[0].description, "Review branch changes");
                assert_eq!(commands[0].argument_hint.as_deref(), Some("[branch]"));
                assert_eq!(commands[1].name, "compact");
                assert_eq!(commands[1].argument_hint, None);
            }
            _ => panic!("expected CommandsUpdated event"),
        }
    }

    #[test]
    fn normalizes_generic_acp_subagent_summary_and_meta_attributed_tools() {
        use nmd_protocol::chat::SubagentStatus;

        use crate::agent_client::TranscriptEvent;

        let spawned = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "subagent.spawned",
                "subagentId": "acp-sub-1",
                "label": "Docs Writer",
                "agentType": "writer"
            }
        }));

        match spawned.as_slice() {
            [ClientEvent::SubagentUpserted(delta)] => {
                assert_eq!(delta.subagent_id.as_str(), "acp-sub-1");
                assert_eq!(delta.status, Some(SubagentStatus::Running));
                assert_eq!(delta.has_transcript, Some(false));
            }
            _ => panic!("expected SubagentUpserted for subagent.spawned"),
        }

        let failed = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "subagent_failed",
                "subagentId": "acp-sub-1",
                "error": "timed out"
            }
        }));

        match failed.as_slice() {
            [ClientEvent::SubagentUpserted(delta)] => {
                assert_eq!(delta.status, Some(SubagentStatus::Failed));
                assert_eq!(delta.error.as_deref(), Some("timed out"));
            }
            _ => panic!("expected SubagentUpserted for subagent_failed"),
        }

        let meta_tool = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-cog-1",
                "name": "read_file",
                "title": "Read main.rs",
                "kind": "read",
                "status": "in_progress",
                "_meta": {
                    "cognition.ai/subagent_id": "cog-1",
                    "cognition.ai/subagent_label": "Reviewer"
                }
            }
        }));

        assert_eq!(meta_tool.len(), 2);
        assert!(matches!(meta_tool[0], ClientEvent::SubagentUpserted(_)));
        assert!(matches!(
            &meta_tool[1],
            ClientEvent::SubagentTranscript {
                subagent_id,
                event: TranscriptEvent::ToolCallStarted { .. },
                ..
            } if subagent_id.as_str() == "cog-1"
        ));
    }

    #[test]
    fn normalizes_explicit_and_tool_call_plan_artifacts() {
        let explicit = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "plan_artifact",
                "artifactId": "art-plan-1",
                "title": "implementation_plan.md",
                "summary": "Port Onyx UI primitives into GPUI.",
                "path": "/tmp/implementation_plan.md",
                "requestFeedback": true
            }
        }));

        match explicit.as_slice() {
            [ClientEvent::ArtifactUpserted(art)] => {
                assert_eq!(art.artifact_id, "art-plan-1");
                assert_eq!(art.artifact_kind, ArtifactKind::Plan);
                assert_eq!(art.title, "implementation_plan.md");
                assert_eq!(art.status, ArtifactStatus::AwaitingReview);
                assert!(art.request_feedback);
            }
            _ => panic!("expected ArtifactUpserted from plan_artifact update"),
        }

        let tool_artifact = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-art-1",
                "name": "write_file",
                "title": "Write implementation_plan.md",
                "kind": "edit",
                "status": "completed",
                "rawInput": {
                    "Path": "C:/brain/implementation_plan.md",
                    "ArtifactMetadata": {
                        "UserFacing": true,
                        "RequestFeedback": true,
                        "Summary": "Detailed phased migration plan"
                    }
                }
            }
        }));

        assert!(tool_artifact.iter().any(|ev| matches!(
            ev,
            ClientEvent::ArtifactUpserted(art)
                if art.artifact_kind == ArtifactKind::Plan
                    && art.title == "implementation_plan.md"
                    && art.request_feedback
                    && art.summary.as_deref() == Some("Detailed phased migration plan")
        )));
    }

    #[test]
    fn normalize_diff_entry_precomputes_hunks_past_old_96k_limit() {
        let mut lines = Vec::with_capacity(3_000);

        for idx in 1..=3_000 {
            lines.push(format!(
                "let row_{idx:04} = \"filler_payload_exceeding_ninety_six_kilobytes_{idx:04}\";"
            ));
        }

        let old_text = lines.join("\n");

        assert!(old_text.len() > 150_000);

        lines[2_990] = "let row_2991 = \"edited_near_eof\";".to_string();

        let new_text = lines.join("\n");

        let raw = json!({
            "path": "src/big_file.rs",
            "oldText": old_text,
            "newText": new_text
        });

        let diff = normalize_diff_entry(raw.as_object().unwrap()).expect("diff must normalize");

        assert_eq!(diff.old_text, None);
        assert!(diff.new_text.is_empty());
        assert_eq!(diff.truncated, None);

        let pre = diff.precomputed.expect("precomputed hunks must exist");

        assert_eq!(pre.added, 1);
        assert_eq!(pre.deleted, 1);
        assert_eq!(pre.hunks.len(), 1);
        assert_eq!(pre.hunks[0].old_start, 2_988);
        assert!(
            pre.hunks[0]
                .lines
                .iter()
                .any(|l| l == "+let row_2991 = \"edited_near_eof\";")
        );
    }

    #[test]
    fn acp_paths_normalize_windows_file_uris_and_leading_slashes() {
        let diff_raw = json!({
            "path": "file:///C:/Projects/Demo/crates/chat_ui/src/diff_stats.rs",
            "oldText": "old\n",
            "newText": "new\n"
        });

        let diff = normalize_diff_entry(diff_raw.as_object().unwrap()).unwrap();

        assert_eq!(
            diff.path,
            "C:/Projects/Demo/crates/chat_ui/src/diff_stats.rs"
        );

        let slash_diff_raw = json!({
            "path": "/C:/Projects/Demo/crates/chat_ui/src/diff_card.rs",
            "oldText": "old\n",
            "newText": "new\n"
        });

        let slash_diff = normalize_diff_entry(slash_diff_raw.as_object().unwrap()).unwrap();

        assert_eq!(
            slash_diff.path,
            "C:/Projects/Demo/crates/chat_ui/src/diff_card.rs"
        );

        let locs = normalize_tool_locations(Some(&json!([
            { "path": "file:///c%3A/Projects/My%20Repo/src/lib.rs", "line": 42 }
        ])));

        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].path, "c:/Projects/My Repo/src/lib.rs");
        assert_eq!(locs[0].line, Some(42));
    }

    #[test]
    fn normalize_permission_request_extracts_antigravity_mcp_target() {
        use super::{McpPermissionTarget, acp, normalize_permission_request};

        let req: acp::RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "toolCall": {
                "toolCallId": "call_mcp_1",
                "name": "call_mcp_tool",
                "title": "MCP Tool run",
                "kind": "execute",
                "rawInput": {
                    "ServerName": "fastsh",
                    "ToolName": "run",
                    "Arguments": { "cmd": "echo hi" }
                }
            },
            "options": [
                { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
            ]
        }))
        .expect("deserialize RequestPermissionRequest");

        let prompt = normalize_permission_request(&req);

        assert_eq!(
            prompt.mcp_target,
            Some(McpPermissionTarget {
                server_name: "fastsh".to_string(),
                tool_name: Some("run".to_string()),
            })
        );

        let non_mcp: acp::RequestPermissionRequest = serde_json::from_value(json!({
            "sessionId": "sess-1",
            "toolCall": {
                "toolCallId": "call_shell_1",
                "name": "run_command",
                "title": "Run cargo test",
                "kind": "execute",
                "rawInput": { "CommandLine": "cargo test" }
            },
            "options": [
                { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
            ]
        }))
        .expect("deserialize non-MCP RequestPermissionRequest");

        assert_eq!(normalize_permission_request(&non_mcp).mcp_target, None);
    }

    #[test]
    fn normalize_session_update_handles_compaction_variants() {
        let compacted = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "context_compacted",
                "summary": "Trimmed older turns"
            }
        }));

        assert_eq!(compacted.len(), 1);
        assert!(matches!(
            &compacted[0],
            ClientEvent::ContextCompacted { message: Some(msg) } if msg == "Trimmed older turns"
        ));

        let in_progress = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "compaction",
                "status": "in_progress"
            }
        }));

        assert!(in_progress.is_empty());

        let completed = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "compaction",
                "status": "completed"
            }
        }));

        assert_eq!(completed.len(), 1);
        assert!(matches!(
            &completed[0],
            ClientEvent::ContextCompacted { message: None }
        ));
    }

    #[test]
    fn normalize_acp_mcp_tool_call_enriches_title_and_input_text() {
        let events = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-mcp-1",
                "name": "call_mcp_tool",
                "title": "MCP Tool run",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {
                    "ServerName": "fastsh",
                    "ToolName": "run",
                    "Arguments": {
                        "cmd": "git status -s && git log -1 --oneline",
                        "cwd": "C:\\Projects\\Demo"
                    }
                }
            }
        }));

        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            ClientEvent::ToolCallStarted {
                title,
                input_text: Some(input),
                ..
            } if title == "fastsh/run: git status -s && git log -1 --oneline"
                && input == "git status -s && git log -1 --oneline"
        ));

        let batch_events = normalize_session_update_params(&json!({
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-mcp-2",
                "title": "MCP Tool run_batch",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {
                    "ServerName": "fastsh",
                    "ToolName": "run_batch",
                    "Arguments": {
                        "cmds": ["rg -n foo crates/", "git status -s"]
                    }
                }
            }
        }));

        assert_eq!(batch_events.len(), 1);
        assert!(matches!(
            &batch_events[0],
            ClientEvent::ToolCallStarted {
                title,
                input_text: Some(input),
                ..
            } if title == "fastsh/run_batch: rg -n foo crates/ (+1 more)"
                && input == "1. rg -n foo crates/\n2. git status -s"
        ));
    }
}
