//! Incoming Claude Code NDJSON frame routing, stream event accumulation, and subagent/task events.

use std::sync::Arc;

use nmd_agent_core::agent_client::{
    ClientEvent, PromptStopReason, ToolCallNormalizedMeta, ToolCallUpdateData, TranscriptEvent,
    TranscriptTarget, TurnCheckpointType, TurnUsageMetricsScope, emit_transcript_event,
    extract_inline_image_from_block, normalize_chat_title,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::json_serde::{
    lenient_bool, lenient_opt_u64, lossy_vec, non_empty_trimmed, parse_value_ref,
};
use nmd_agent_core::mcp_approvals::extract_mcp_target_from_tool_and_input;
use nmd_agent_core::time::now_ms;
use nmd_base::id::{BackgroundTaskId, ToolCallId};
use nmd_chat_core::extract_tool_input_summary;
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskStatus, BackgroundTaskType, SlashCommandType,
    TokenUsageBreakdown, ToolCallStatus, ToolCallType,
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::claude::client::control::{
    handle_control_cancel_request, handle_control_response, handle_incoming_control_request,
};
use crate::claude::client::{ClaudeClientCore, spawn_refresh_context_composition};
use crate::claude::normalize::{
    build_claude_config_options, classify_claude_tool_kind, extract_claude_compact_post_tokens,
    extract_claude_context_window, extract_claude_plan_steps, extract_claude_tool_input_text,
    extract_claude_tool_locations, extract_claude_tool_output, extract_claude_turn_usage_metrics,
    format_claude_tool_title, is_claude_auth_error, is_claude_subagent_tool_name,
    is_valid_effort_level, map_claude_mode_to_ui, merge_claude_commands,
    parse_claude_token_usage_breakdown, parse_commands_list, parse_commands_list_with_kind,
    replace_claude_commands, update_claude_breakdown_output,
};
use crate::claude::quota::normalize_claude_live_quota_update;
use crate::claude::subagent_tracker::{ChildStreamState, ParentRoute, TaskSystemDecision};
use crate::shared::acp_transport::extract_previewable_image_locations;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ClaudeTitleFrameDto {
    custom_title: Option<String>,
    ai_title: Option<String>,
    title: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ClaudeSystemInitDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    session_id: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    model: Option<String>,
    #[serde(rename = "permissionMode", deserialize_with = "non_empty_trimmed")]
    permission_mode: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    effort: Option<String>,
    #[serde(rename = "apiKeySource")]
    api_key_source: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ClaudeTaskSystemEventDto {
    task_id: Option<String>,
    status: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    description: Option<String>,
    summary: Option<String>,
    output_file: Option<String>,
    tool_use_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ClaudeContentBlockDto {
    #[serde(rename = "type")]
    block_type: Option<String>,
    text: Option<String>,
    thinking: Option<String>,
    id: Option<String>,
    name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ClaudeResultMessageDto {
    subtype: Option<String>,
    #[serde(deserialize_with = "lenient_bool")]
    is_error: bool,
    #[serde(deserialize_with = "lenient_opt_u64")]
    ttft_ms: Option<u64>,
    #[serde(deserialize_with = "lenient_opt_u64")]
    ttft_stream_ms: Option<u64>,
    #[serde(deserialize_with = "lossy_vec")]
    errors: Vec<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    result: Option<String>,
}

impl ClaudeResultMessageDto {
    fn error_text(&self) -> Option<String> {
        let joined: Vec<&str> = self
            .errors
            .iter()
            .map(String::as_str)
            .filter(|val| !val.trim().is_empty())
            .collect();

        if !joined.is_empty() {
            return Some(joined.join("; "));
        }

        self.result.clone()
    }
}

pub(super) fn handle_incoming_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: Value,
) {
    let Some(msg_type) = message.get("type").and_then(Value::as_str) else {
        return;
    };

    match msg_type {
        "control_response" => handle_control_response(core, &message),
        "control_request" => handle_incoming_control_request(core, events_tx, &message),
        "control_cancel_request" => handle_control_cancel_request(core, &message),
        "system" => handle_system_message(core, events_tx, &message),
        "stream_event" => handle_stream_event(core, events_tx, &message),
        "assistant" => handle_assistant_message(core, events_tx, &message),
        "user" => handle_user_message(core, events_tx, &message),
        "result" => handle_result_message(core, events_tx, &message),
        "rate_limit_event" => {
            if let Some(rate_limit_info) = message.get("rate_limit_info") {
                let (account, telemetry, scoped_names) = {
                    let guard = core.lock();

                    let scoped = guard
                        .scoped_limit_names
                        .as_ref()
                        .and_then(|cache| {
                            guard
                                .provider_id
                                .as_ref()
                                .and_then(|id| cache.read().get(id).cloned())
                        })
                        .unwrap_or_default();

                    (guard.account.clone(), guard.telemetry.clone(), scoped)
                };

                if let Some(telemetry) = telemetry
                    && let Some(update) = normalize_claude_live_quota_update(
                        rate_limit_info,
                        account.as_ref(),
                        &scoped_names,
                    )
                {
                    telemetry.record_live_quota(update);
                }
            }
        }
        "custom-title" | "ai-title" => {
            let Some(dto) = parse_value_ref::<ClaudeTitleFrameDto>(&message) else {
                return;
            };

            let raw_title = if msg_type == "custom-title" {
                dto.custom_title.or(dto.title)
            } else {
                dto.ai_title.or(dto.title)
            };

            if let Some(title) = raw_title
                .as_deref()
                .map(normalize_chat_title)
                .filter(|val| !val.is_empty())
            {
                let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                    title: Some(title),
                    updated_at_ms: None,
                });
            }
        }
        _ => {}
    }
}

pub(super) fn handle_system_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let subtype = message.get("subtype").and_then(Value::as_str).unwrap_or("");

    match subtype {
        "init" => {
            let dto = parse_value_ref::<ClaudeSystemInitDto>(message).unwrap_or_default();
            let mut config_changed = false;
            let slash_commands = parse_commands_list(message.get("slash_commands"));
            let skills =
                parse_commands_list_with_kind(message.get("skills"), SlashCommandType::Skill);
            let has_command_update = !slash_commands.is_empty() || !skills.is_empty();

            let (updated_options, merged_commands, prev_model, sid_for_log) = {
                let mut guard = core.lock();
                let prev_model = guard.config.current_model.clone();

                if let Some(ref sid) = dto.session_id {
                    guard.session.active_session_id = Some(sid.clone());
                }

                if let Some(ref model) = dto.model
                    && guard.config.current_model.as_deref() != Some(model.as_str())
                {
                    guard.config.current_model = Some(model.clone());
                    config_changed = true;
                }

                if let Some(ref mode) = dto.permission_mode
                    && guard.config.permission_mode != *mode
                {
                    guard.config.permission_mode = mode.clone();
                    config_changed = true;
                }

                if !guard.effort_selected
                    && let Some(ref effort) = dto.effort
                    && is_valid_effort_level(effort)
                    && guard.config.current_effort.as_deref() != Some(effort.as_str())
                {
                    guard.config.current_effort = Some(effort.clone());
                    config_changed = true;
                }

                let merged = if has_command_update {
                    let with_cmds = merge_claude_commands(&guard.known_commands, &slash_commands);
                    let with_skills = merge_claude_commands(&with_cmds, &skills);
                    guard.known_commands = with_skills.clone();
                    Some(with_skills)
                } else {
                    None
                };

                (
                    config_changed.then(|| build_claude_config_options(&guard.config)),
                    merged,
                    prev_model,
                    guard.session.active_session_id.clone().unwrap_or_default(),
                )
            };

            tracing::debug!(
                session_id = sid_for_log.as_str(),
                init_model = ?dto.model.as_deref(),
                api_key_source = ?dto.api_key_source.as_deref(),
                permission_mode = ?dto.permission_mode.as_deref(),
                effort = ?dto.effort.as_deref(),
                prev_current_model = ?prev_model,
                config_changed,
                "received Claude system/init frame"
            );

            if let Some(options) = updated_options {
                let _ = events_tx.send(ClientEvent::ConfigOptionsUpdated(options));
            }

            if let Some(commands) = merged_commands
                && !commands.is_empty()
            {
                let _ = events_tx.send(ClientEvent::CommandsUpdated(commands));
            }

            spawn_refresh_context_composition(core, events_tx);
        }
        "status" => {
            if let Some(mode) =
                parse_value_ref::<ClaudeSystemInitDto>(message).and_then(|dto| dto.permission_mode)
            {
                let changed = {
                    let mut guard = core.lock();

                    if guard.config.permission_mode != mode {
                        guard.config.permission_mode = mode.clone();
                        true
                    } else {
                        false
                    }
                };

                if changed {
                    let _ = events_tx.send(ClientEvent::ModeChanged {
                        mode_id: map_claude_mode_to_ui(&mode),
                    });
                }
            }
        }
        "commands_changed" => {
            let incoming_cmds = parse_commands_list(message.get("commands"));
            let incoming_skills =
                parse_commands_list_with_kind(message.get("skills"), SlashCommandType::Skill);
            let combined = merge_claude_commands(&incoming_cmds, &incoming_skills);

            let updated = {
                let mut guard = core.lock();
                let next = replace_claude_commands(&guard.known_commands, &combined);
                guard.known_commands = next.clone();
                next
            };

            let _ = events_tx.send(ClientEvent::CommandsUpdated(updated));
        }
        "permission_denied" => {
            if let Some(tool_id) = message
                .get("tool_use_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let _ = events_tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from(tool_id),
                        name: None,
                        title: None,
                        tool_type: None,
                        status: Some(ToolCallStatus::Failed),
                        locations: Vec::new(),
                        diffs: Vec::new(),
                        images: Vec::new(),
                        input_text: None,
                        output_text: message
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        exit_code: None,
                        ..ToolCallUpdateData::default()
                    }),
                ));
            }
        }
        "elicitation_complete" => {
            if let Some(elicitation_id) = message
                .get("elicitation_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let _ = events_tx.send(ClientEvent::UrlCompleted {
                    elicitation_id: elicitation_id.to_string(),
                });
            }
        }
        "compact_boundary" => {
            let summary = message
                .get("content")
                .or_else(|| message.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let compacted_usage = extract_claude_compact_post_tokens(message).and_then(|tokens| {
                let mut guard = core.lock();
                guard.stream_tracker.current_context_usage =
                    Some(TokenUsageBreakdown::total_only(tokens));
                guard.stream_tracker.context_window_usage()
            });

            let _ = events_tx.send(ClientEvent::ContextCompacted { message: summary });

            if let Some(usage) = compacted_usage {
                let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
            }

            let _ = events_tx.send(ClientEvent::ContextCompositionUpdated(None));
            spawn_refresh_context_composition(core, events_tx);
        }
        "task_started" | "task_progress" | "task_updated" | "task_notification" => {
            handle_task_system_event(core, events_tx, subtype, message);
        }
        _ => {}
    }
}

pub(super) fn handle_task_system_event(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    subtype: &str,
    message: &Value,
) {
    let now = now_ms();
    let decision = core
        .lock()
        .subagents
        .on_task_system_event(subtype, message, now);

    match decision {
        TaskSystemDecision::Ignore => return,
        TaskSystemDecision::Subagent(events) => {
            for event in events {
                let _ = events_tx.send(event);
            }
            return;
        }
        TaskSystemDecision::BackgroundTask => {}
    }

    let Some(dto) = parse_value_ref::<ClaudeTaskSystemEventDto>(message) else {
        return;
    };
    let Some(task_id) = dto.task_id.filter(|id| !id.is_empty()) else {
        return;
    };

    let raw_status = dto
        .status
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let status = match raw_status.as_str() {
        "completed" | "done" | "succeeded" => BackgroundTaskStatus::Completed,
        "failed" | "error" => BackgroundTaskStatus::Failed,
        "stopped" | "killed" | "cancelled" | "canceled" | "aborted" => {
            BackgroundTaskStatus::Stopped
        }
        "pending" => BackgroundTaskStatus::Pending,
        "stopping" => BackgroundTaskStatus::Stopping,
        "running" | "in_progress" => BackgroundTaskStatus::Running,
        _ if subtype == "task_notification" => BackgroundTaskStatus::Completed,
        _ => BackgroundTaskStatus::Running,
    };

    let label = dto
        .description
        .or_else(|| {
            dto.summary
                .as_deref()
                .filter(|val| !val.trim().is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "Background task".to_string());

    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
        task_id: BackgroundTaskId::from(task_id),
        group_id: "default".to_string(),
        task_type: BackgroundTaskType::Command,
        label,
        status,
        started_at_ms: now,
        settled_at_ms: matches!(
            status,
            BackgroundTaskStatus::Completed
                | BackgroundTaskStatus::Failed
                | BackgroundTaskStatus::Stopped
        )
        .then_some(now),
        progress: dto.summary.clone(),
        summary: dto.summary,
        output_file: dto.output_file,
        parent_tool_call_id: dto.tool_use_id.map(ToolCallId::from),
        can_stop: Some(status == BackgroundTaskStatus::Running),
        has_output: Some(message.get("output_file").is_some()),
        ..BackgroundTask::default()
    }));
}

pub(super) fn resolve_claude_target(route: &ParentRoute) -> Option<TranscriptTarget> {
    match route {
        ParentRoute::Excluded => None,
        ParentRoute::Main => Some(TranscriptTarget::Main),
        ParentRoute::Subagent {
            subagent_id,
            parent_subagent_id,
        } => Some(TranscriptTarget::Subagent {
            subagent_id: subagent_id.clone(),
            parent_subagent_id: parent_subagent_id.clone(),
        }),
    }
}

pub(super) fn stream_for_target_mut<'a>(
    guard: &'a mut ClaudeClientCore,
    target: &TranscriptTarget,
) -> &'a mut ChildStreamState {
    match target {
        TranscriptTarget::Main => &mut guard.stream_tracker.stream,
        TranscriptTarget::Subagent { subagent_id, .. } => {
            guard.subagents.child_stream_mut(subagent_id)
        }
    }
}

pub(super) fn handle_stream_event(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let parent_tool_use_id = message.get("parent_tool_use_id").and_then(Value::as_str);
    let route = core
        .lock()
        .subagents
        .resolve_parent_route(parent_tool_use_id);

    let Some(target) = resolve_claude_target(&route) else {
        return;
    };
    let Some(event) = message.get("event").and_then(Value::as_object) else {
        return;
    };

    match event.get("type").and_then(Value::as_str).unwrap_or("") {
        "message_start" => {
            let msg_obj = event.get("message").and_then(Value::as_object);
            let msg_id = msg_obj
                .and_then(|obj| obj.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);

            match &target {
                TranscriptTarget::Main => {
                    let msg_usage = msg_obj.and_then(|obj| obj.get("usage"));

                    let metrics_sample = extract_claude_turn_usage_metrics(
                        TurnUsageMetricsScope::Step,
                        msg_id.as_deref(),
                        msg_usage,
                        None,
                    );

                    let usage = {
                        let mut guard = core.lock();
                        guard.stream_tracker.stream.current_message_id = msg_id;

                        if let Some(parsed) = parse_claude_token_usage_breakdown(msg_usage) {
                            guard.stream_tracker.current_context_usage = Some(parsed);
                            guard.stream_tracker.context_window_usage()
                        } else {
                            None
                        }
                    };

                    if let Some(usage) = usage {
                        let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
                    }
                    if let Some(sample) = metrics_sample {
                        let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
                    }
                }
                TranscriptTarget::Subagent { subagent_id, .. } => {
                    let raw_model = msg_obj
                        .and_then(|obj| obj.get("model"))
                        .and_then(Value::as_str);

                    let model_event = {
                        let mut guard = core.lock();
                        guard
                            .subagents
                            .child_stream_mut(subagent_id)
                            .current_message_id = msg_id;

                        guard
                            .subagents
                            .observe_subagent_model(subagent_id, raw_model)
                    };

                    if let Some(ev) = model_event {
                        let _ = events_tx.send(ev);
                    }
                }
            }
        }
        "content_block_start" => {
            let Some(block) = event
                .get("content_block")
                .and_then(parse_value_ref::<ClaudeContentBlockDto>)
            else {
                return;
            };

            match block.block_type.as_deref() {
                Some("text") => {
                    if let Some(text) = block.text.filter(|val| !val.is_empty()) {
                        stream_for_target_mut(&mut core.lock(), &target).record_streamed_text();
                        emit_transcript_event(
                            events_tx,
                            &target,
                            TranscriptEvent::AssistantTextDelta(text),
                        );
                    }
                }
                Some("thinking") => {
                    if let Some(thinking) = block.thinking.filter(|val| !val.is_empty()) {
                        stream_for_target_mut(&mut core.lock(), &target).record_streamed_thinking();
                        emit_transcript_event(
                            events_tx,
                            &target,
                            TranscriptEvent::ThoughtTextDelta(thinking),
                        );
                    }
                }
                Some("image") => {
                    if let Some(image) = extract_inline_image_from_block(event.get("content_block"))
                    {
                        emit_transcript_event(
                            events_tx,
                            &target,
                            TranscriptEvent::AssistantImage(image),
                        );
                    }
                }
                Some("tool_use") => {
                    let Some(tool_id) = block.id else {
                        return;
                    };

                    let tool_name = block.name.as_deref().unwrap_or("tool");

                    let parent_subagent = match &target {
                        TranscriptTarget::Main => None,
                        TranscriptTarget::Subagent { subagent_id, .. } => Some(subagent_id.clone()),
                    };

                    {
                        let mut guard = core.lock();

                        if let TranscriptTarget::Subagent { subagent_id, .. } = &target {
                            guard
                                .subagents
                                .record_child_tool_owner(&tool_id, subagent_id);
                        }

                        stream_for_target_mut(&mut guard, &target)
                            .tool_names_by_id
                            .insert(tool_id.clone(), tool_name.to_string());

                        if is_claude_subagent_tool_name(tool_name) {
                            guard
                                .subagents
                                .on_subagent_tool_use_started(&tool_id, parent_subagent);
                            return;
                        }

                        stream_for_target_mut(&mut guard, &target)
                            .announced_tool_ids
                            .insert(tool_id.clone());
                    }

                    let mcp_target = extract_mcp_target_from_tool_and_input(tool_name, None);

                    emit_transcript_event(
                        events_tx,
                        &target,
                        TranscriptEvent::ToolCallStarted {
                            tool_call_id: ToolCallId::from(tool_id),
                            name: tool_name.to_string(),
                            title: tool_name.to_string(),
                            tool_kind: classify_claude_tool_kind(tool_name),
                            status: ToolCallStatus::InProgress,
                            locations: Vec::new(),
                            input_text: None,
                            normalized: ToolCallNormalizedMeta::default()
                                .with_mcp_target(mcp_target),
                        },
                    );
                }
                _ => {}
            }
        }
        "content_block_delta" => {
            let Some(delta) = event.get("delta").and_then(Value::as_object) else {
                return;
            };

            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        stream_for_target_mut(&mut core.lock(), &target).record_streamed_text();
                        emit_transcript_event(
                            events_tx,
                            &target,
                            TranscriptEvent::AssistantTextDelta(text.to_string()),
                        );
                    }
                }
                Some("thinking_delta") => {
                    if let Some(thinking) = delta.get("thinking").and_then(Value::as_str)
                        && !thinking.is_empty()
                    {
                        stream_for_target_mut(&mut core.lock(), &target).record_streamed_thinking();
                        emit_transcript_event(
                            events_tx,
                            &target,
                            TranscriptEvent::ThoughtTextDelta(thinking.to_string()),
                        );
                    }
                }
                Some("input_json_delta") if matches!(target, TranscriptTarget::Main) => {
                    if let Some(partial_json) = delta.get("partial_json").and_then(Value::as_str)
                        && !partial_json.is_empty()
                    {
                        let _ = events_tx.send(ClientEvent::ToolInputDelta {
                            delta: partial_json.to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
        "message_delta" if matches!(target, TranscriptTarget::Main) => {
            if let Some(output_tokens) = event
                .get("usage")
                .and_then(Value::as_object)
                .and_then(|obj| obj.get("output_tokens"))
                .and_then(Value::as_u64)
            {
                let usage = {
                    let mut guard = core.lock();

                    if update_claude_breakdown_output(
                        &mut guard.stream_tracker.current_context_usage,
                        output_tokens,
                    ) {
                        guard.stream_tracker.context_window_usage()
                    } else {
                        None
                    }
                };

                if let Some(usage) = usage {
                    let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
                }
            }
        }
        _ => {}
    }
}

pub(super) fn handle_assistant_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let parent_tool_use_id = message.get("parent_tool_use_id").and_then(Value::as_str);
    let route = core
        .lock()
        .subagents
        .resolve_parent_route(parent_tool_use_id);

    let Some(target) = resolve_claude_target(&route) else {
        return;
    };

    let is_main = matches!(target, TranscriptTarget::Main);

    if is_main {
        if let Some(uuid) = message
            .get("uuid")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            let _ = events_tx.send(ClientEvent::TurnCheckpointRecorded {
                ty: TurnCheckpointType::AssistantMessage,
                id: uuid.to_string(),
            });
        }

        if let Some(err_str) = message
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            let detail =
                extract_assistant_text_blocks(message).unwrap_or_else(|| err_str.to_string());
            let message_model = message
                .get("message")
                .and_then(|inner| inner.get("model"))
                .and_then(Value::as_str);
            let mut guard = core.lock();

            tracing::warn!(
                session_id = guard.session.active_session_id().unwrap_or(""),
                current_model = ?guard.config.current_model,
                message_model = ?message_model,
                error_code = err_str,
                detail = detail.as_str(),
                "received Claude assistant error message"
            );

            if is_claude_auth_error(err_str) || is_claude_auth_error(&detail) {
                guard.stream_tracker.last_auth_error = Some(detail.clone());
            }

            guard.stream_tracker.last_assistant_error = Some(detail);

            return;
        }
    }

    let Some(inner) = message.get("message").and_then(Value::as_object) else {
        return;
    };

    let msg_id = inner.get("id").and_then(Value::as_str).unwrap_or("");

    let (streamed_text_count, streamed_thinking_count, usage, model_event) = {
        let mut guard = core.lock();

        let (usage, model_ev) = match &target {
            TranscriptTarget::Main => (
                parse_claude_token_usage_breakdown(inner.get("usage")).and_then(|parsed| {
                    guard.stream_tracker.current_context_usage = Some(parsed);
                    guard.stream_tracker.context_window_usage()
                }),
                None,
            ),
            TranscriptTarget::Subagent { subagent_id, .. } => (
                None,
                guard.subagents.observe_subagent_model(
                    subagent_id,
                    inner.get("model").and_then(Value::as_str),
                ),
            ),
        };

        let stream = stream_for_target_mut(&mut guard, &target);

        (
            stream
                .streamed_text_by_msg
                .get(msg_id)
                .copied()
                .unwrap_or(0),
            stream
                .streamed_thinking_by_msg
                .get(msg_id)
                .copied()
                .unwrap_or(0),
            usage,
            model_ev,
        )
    };

    if let Some(usage) = usage {
        let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
    }
    if let Some(ev) = model_event {
        let _ = events_tx.send(ev);
    }

    if is_main
        && let Some(sample) = extract_claude_turn_usage_metrics(
            TurnUsageMetricsScope::Step,
            Some(msg_id),
            inner.get("usage"),
            None,
        )
    {
        let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
    }

    let Some(content) = inner.get("content").and_then(Value::as_array) else {
        return;
    };

    for raw_block in content {
        let Some(block) = parse_value_ref::<ClaudeContentBlockDto>(raw_block) else {
            continue;
        };

        match block.block_type.as_deref() {
            Some("thinking") => {
                if streamed_thinking_count == 0
                    && let Some(thinking) = block.thinking.filter(|val| !val.is_empty())
                {
                    emit_transcript_event(
                        events_tx,
                        &target,
                        TranscriptEvent::ThoughtTextDelta(thinking),
                    );
                }
            }
            Some("text") => {
                if streamed_text_count == 0
                    && let Some(text) = block.text.filter(|val| !val.is_empty())
                {
                    emit_transcript_event(
                        events_tx,
                        &target,
                        TranscriptEvent::AssistantTextDelta(text),
                    );
                }
            }
            Some("image") => {
                if let Some(image) = extract_inline_image_from_block(Some(raw_block)) {
                    emit_transcript_event(
                        events_tx,
                        &target,
                        TranscriptEvent::AssistantImage(image),
                    );
                }
            }
            Some("tool_use") => {
                let Some(tool_id) = block.id else {
                    continue;
                };

                let tool_name = block.name.as_deref().unwrap_or("tool");
                let input = raw_block.get("input");

                let parent_subagent = match &target {
                    TranscriptTarget::Main => None,
                    TranscriptTarget::Subagent { subagent_id, .. } => Some(subagent_id.clone()),
                };

                if is_claude_subagent_tool_name(tool_name) {
                    let sub_events = {
                        let mut guard = core.lock();
                        stream_for_target_mut(&mut guard, &target)
                            .tool_names_by_id
                            .insert(tool_id.clone(), tool_name.to_string());

                        guard.subagents.on_subagent_tool_use_complete(
                            &tool_id,
                            input,
                            parent_subagent,
                            now_ms(),
                        )
                    };

                    for ev in sub_events {
                        let _ = events_tx.send(ev);
                    }

                    continue;
                }

                if is_main && let Some(steps) = extract_claude_plan_steps(tool_name, input) {
                    let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
                }

                let title = format_claude_tool_title(tool_name, input);
                let input_text = extract_claude_tool_input_text(tool_name, input);
                let locations = extract_claude_tool_locations(input);
                let tool_kind = classify_claude_tool_kind(tool_name);
                let input_summary = extract_tool_input_summary(input, tool_kind);
                let mcp_target = extract_mcp_target_from_tool_and_input(tool_name, input);

                let local_image_paths = if tool_kind == ToolCallType::Read
                    || matches!(
                        tool_name.to_ascii_lowercase().as_str(),
                        "read" | "read_file" | "read_image" | "view_image"
                    ) {
                    extract_previewable_image_locations(&locations).unwrap_or_default()
                } else {
                    Vec::new()
                };

                let already_announced = {
                    let mut guard = core.lock();

                    if let TranscriptTarget::Subagent { subagent_id, .. } = &target {
                        guard
                            .subagents
                            .record_child_tool_owner(&tool_id, subagent_id);
                    }

                    let stream = stream_for_target_mut(&mut guard, &target);
                    stream
                        .tool_names_by_id
                        .insert(tool_id.clone(), tool_name.to_string());

                    !stream.announced_tool_ids.insert(tool_id.clone())
                };

                let event = if already_announced {
                    TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from(tool_id),
                        name: Some(tool_name.to_string()),
                        title: Some(title),
                        tool_type: Some(tool_kind),
                        locations,
                        input_text,
                        input_summary,
                        local_image_paths,
                        mcp_target,
                        ..ToolCallUpdateData::default()
                    })
                } else {
                    TranscriptEvent::ToolCallStarted {
                        tool_call_id: ToolCallId::from(tool_id),
                        name: tool_name.to_string(),
                        title,
                        tool_kind,
                        status: ToolCallStatus::InProgress,
                        locations,
                        input_text,
                        normalized: ToolCallNormalizedMeta::default()
                            .with_input_summary(input_summary)
                            .with_local_image_paths(local_image_paths)
                            .with_mcp_target(mcp_target),
                    }
                };

                emit_transcript_event(events_tx, &target, event);
            }
            _ => {}
        }
    }
}

pub(super) fn handle_user_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let parent_tool_use_id = message.get("parent_tool_use_id").and_then(Value::as_str);
    let route = core
        .lock()
        .subagents
        .resolve_parent_route(parent_tool_use_id);

    let Some(target) = resolve_claude_target(&route) else {
        return;
    };

    let is_main = matches!(target, TranscriptTarget::Main);

    let tool_use_result = message.get("tool_use_result");
    let content_val = message.get("message").and_then(|msg| msg.get("content"));

    if is_main {
        let has_tool_result = content_val.and_then(Value::as_array).is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        });

        if !has_tool_result
            && tool_use_result.is_none_or(Value::is_null)
            && let Some(uuid) = message
                .get("uuid")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
        {
            let _ = events_tx.send(ClientEvent::TurnCheckpointRecorded {
                ty: TurnCheckpointType::UserMessage,
                id: uuid.to_string(),
            });
        }
    }

    let Some(content) = content_val.and_then(Value::as_array) else {
        return;
    };

    for block in content {
        let Some(obj) = block.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let Some(tool_id) = obj.get("tool_use_id").and_then(Value::as_str) else {
            continue;
        };

        let tool_name = stream_for_target_mut(&mut core.lock(), &target)
            .tool_names_by_id
            .remove(tool_id)
            .unwrap_or_else(|| "tool".to_string());
        let is_error = obj
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if is_claude_subagent_tool_name(&tool_name) {
            let sub_events = core.lock().subagents.on_subagent_tool_result(
                tool_id,
                is_error,
                obj.get("content"),
                tool_use_result,
                now_ms(),
            );

            for ev in sub_events {
                let _ = events_tx.send(ev);
            }

            continue;
        }

        if is_main && let Some(steps) = extract_claude_plan_steps(&tool_name, tool_use_result) {
            let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
        }

        let extracted = extract_claude_tool_output(&tool_name, obj.get("content"), tool_use_result);

        emit_transcript_event(
            events_tx,
            &target,
            TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from(tool_id),
                name: Some(tool_name),
                status: Some(if is_error {
                    ToolCallStatus::Failed
                } else {
                    ToolCallStatus::Completed
                }),
                diffs: extracted.diffs,
                images: extracted.images,
                output_text: extracted.output_text,
                exit_code: extracted.exit_code,
                ..ToolCallUpdateData::default()
            }),
        );
    }
}

pub(super) fn handle_result_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let dto = parse_value_ref::<ClaudeResultMessageDto>(message).unwrap_or_default();
    let subtype = dto.subtype.as_deref().unwrap_or("success");
    let is_error = dto.is_error;

    let (
        usage,
        active_turn,
        auth_error,
        assistant_error,
        sid_for_log,
        current_model_for_log,
        recent_stderr,
    ) = {
        let mut guard = core.lock();

        if let Some(window_tokens) = extract_claude_context_window(
            message.get("modelUsage"),
            guard.config.current_model.as_deref(),
        ) {
            guard.stream_tracker.known_window_tokens = window_tokens;
        }

        let last_turn = parse_claude_token_usage_breakdown(message.get("usage"));

        if last_turn.is_some() {
            guard.stream_tracker.last_turn_usage = last_turn;
        }
        if guard.stream_tracker.current_context_usage.is_none() {
            guard.stream_tracker.current_context_usage = last_turn;
        }

        let usage = guard.stream_tracker.context_window_usage();

        let auth_err = guard.stream_tracker.last_auth_error.clone();
        let assistant_err = guard.stream_tracker.last_assistant_error.clone();
        let sid = guard.session.active_session_id.clone().unwrap_or_default();
        let current_model = guard.config.current_model.clone();

        let stderr_tail = if is_error || subtype.starts_with("error") {
            guard.process.as_ref().map(|proc| {
                let lines = proc.recent_stderr();
                let start = lines.len().saturating_sub(5);
                lines[start..].to_vec()
            })
        } else {
            None
        };

        guard.stream_tracker.reset_turn();
        guard.subagents.reset_turn_streams();

        (
            usage,
            guard.session.active_turn.take(),
            auth_err,
            assistant_err,
            sid,
            current_model,
            stderr_tail,
        )
    };

    if let Some(usage) = usage {
        let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
    }

    spawn_refresh_context_composition(core, events_tx);

    let api_ttft_ms = (subtype == "success")
        .then(|| dto.ttft_ms.or(dto.ttft_stream_ms))
        .flatten();

    if let Some(sample) = extract_claude_turn_usage_metrics(
        TurnUsageMetricsScope::Turn,
        None,
        message.get("usage"),
        api_ttft_ms,
    ) {
        let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
    }

    let Some(turn) = active_turn else {
        return;
    };
    if turn.cancel_requested() {
        turn.finish_cancelled(usage);
        return;
    }

    if is_error || subtype.starts_with("error") {
        let had_auth_error = auth_error.is_some();

        let error_text = dto
            .error_text()
            .or(auth_error)
            .or(assistant_error)
            .unwrap_or_else(|| format!("Claude turn failed ({subtype})"));

        let model_usage_keys: Vec<&str> = message
            .get("modelUsage")
            .and_then(Value::as_object)
            .map(|obj| obj.keys().map(String::as_str).collect())
            .unwrap_or_default();

        tracing::warn!(
            session_id = sid_for_log.as_str(),
            current_model = ?current_model_for_log,
            subtype,
            is_error,
            error = error_text.as_str(),
            model_usage_keys = ?model_usage_keys,
            recent_stderr = ?recent_stderr,
            "Claude turn ended with error result"
        );

        let err = if had_auth_error || is_claude_auth_error(&error_text) {
            ChatError::auth_required(error_text)
        } else {
            ChatError::internal(error_text)
        };

        turn.finish_error(err);

        return;
    }

    turn.finish_ok(PromptStopReason::EndTurn, usage);
}

pub(super) fn extract_assistant_text_blocks(message: &Value) -> Option<String> {
    let blocks = message
        .get("message")
        .and_then(|inner| inner.get("content"))
        .and_then(Value::as_array)?;

    let parts: Vec<String> = blocks
        .iter()
        .filter_map(parse_value_ref::<ClaudeContentBlockDto>)
        .filter_map(|block| {
            (block.block_type.as_deref() == Some("text"))
                .then_some(block.text)
                .flatten()
                .map(|text| text.trim().to_string())
                .filter(|val| !val.is_empty())
        })
        .collect();

    (!parts.is_empty()).then(|| parts.join("\n"))
}

#[cfg(test)]
mod error_dedup_tests {
    use nmd_base::error::DomainErrorCode;
    use nmd_protocol::chat::SubagentStatus;
    use serde_json::json;

    use super::super::*;
    use super::*;

    fn test_core(session_id: &str) -> Arc<Mutex<ClaudeClientCore>> {
        let mut session = ClientSessionCore::new("Claude");
        session.active_session_id = (!session_id.is_empty()).then(|| session_id.to_string());

        Arc::new(Mutex::new(ClaudeClientCore {
            session,
            transport: None,
            process: None,
            config: ClaudeConfigSnapshot {
                permission_mode: CLAUDE_DEFAULT_PERMISSION_MODE.to_string(),
                models: Vec::new(),
                current_model: None,
                current_effort: Some("high".to_string()),
                fast_mode: false,
                thinking_enabled: true,
                allow_bypass_permissions: false,
            },
            effort_selected: false,
            known_commands: Vec::new(),
            account: None,
            telemetry: None,
            provider_id: None,
            scoped_limit_names: None,
            pending_control_requests: HashMap::new(),
            stream_tracker: StreamTrackerState::new(),
            subagents: ClaudeSubagentTracker::new(),
            title_coordinator: TitleGenerationCoordinator::new(),
            context_composition_in_flight: false,
        }))
    }

    #[test]
    fn claude_assistant_error_frame_skips_text_delta_and_classifies_account_on_hold_as_auth() {
        let core = test_core("sess-1");
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        let mut done_rx = core
            .lock()
            .session
            .active_turn
            .try_begin(ClaudeTurnMeta::default(), "busy")
            .expect("begin turn");

        let error_text = "Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted";

        let assistant_frame = json!({
            "type": "assistant",
            "error": "account_on_hold",
            "message": {
                "id": "msg-err-1",
                "model": "<synthetic>",
                "content": [
                    { "type": "text", "text": error_text }
                ]
            }
        });
        handle_assistant_message(&core, &events_tx, &assistant_frame);
        let mut emitted_text = Vec::new();

        while let Ok(event) = events_rx.try_recv() {
            if let ClientEvent::Transcript {
                target: TranscriptTarget::Main,
                event: TranscriptEvent::AssistantTextDelta(delta),
            } = event
            {
                emitted_text.push(delta);
            }
        }

        assert!(
            emitted_text.is_empty(),
            "assistant frame with an error field must not emit black AssistantTextDelta"
        );

        let result_frame = json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "result": error_text
        });
        handle_result_message(&core, &events_tx, &result_frame);
        let outcome = done_rx.try_recv().expect("turn responder settled");
        let err = outcome.expect_err("error result must resolve to Err");
        assert_eq!(err.code(), DomainErrorCode::AuthRequired);
        assert_eq!(err.user_message(), error_text);
    }

    #[test]
    fn task_system_events_settle_subagents_without_task_type_and_task_updated_terminals() {
        let core = test_core("claude-task-test");
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        // 1. Subagent starts with task_type, then settles via task_notification omitting task_type.
        handle_task_system_event(
            &core,
            &events_tx,
            "task_started",
            &json!({
                "task_id": "sub-1",
                "task_type": "local_agent",
                "description": "Research agent"
            }),
        );

        handle_task_system_event(
            &core,
            &events_tx,
            "task_notification",
            &json!({
                "task_id": "sub-1",
                "status": "completed",
                "summary": "Finished research"
            }),
        );

        match events_rx.try_recv().expect("started event") {
            ClientEvent::SubagentUpserted(sub) => {
                assert_eq!(sub.subagent_id.as_str(), "sub-1");
                assert_eq!(sub.status, Some(SubagentStatus::Running));
            }
            _ => panic!("expected SubagentUpserted start"),
        }

        match events_rx.try_recv().expect("settled event") {
            ClientEvent::SubagentUpserted(sub) => {
                assert_eq!(sub.subagent_id.as_str(), "sub-1");
                assert_eq!(sub.status, Some(SubagentStatus::Completed));
                assert_eq!(sub.last_message.as_deref(), Some("Finished research"));
            }
            _ => panic!("expected SubagentUpserted settlement even when task_type is omitted"),
        }

        // 2. Background command task settles via task_updated with status = "killed".
        handle_task_system_event(
            &core,
            &events_tx,
            "task_started",
            &json!({
                "task_id": "bash-1",
                "task_type": "local_bash",
                "description": "cargo test"
            }),
        );

        handle_task_system_event(
            &core,
            &events_tx,
            "task_updated",
            &json!({
                "task_id": "bash-1",
                "status": "killed"
            }),
        );

        match events_rx.try_recv().expect("bg start") {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.task_id.as_str(), "bash-1");
                assert_eq!(task.status, BackgroundTaskStatus::Running);
            }
            _ => panic!("expected BackgroundTaskUpserted start"),
        }

        match events_rx.try_recv().expect("bg killed") {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.task_id.as_str(), "bash-1");
                assert_eq!(task.status, BackgroundTaskStatus::Stopped);
            }
            _ => panic!("expected BackgroundTaskUpserted Stopped from task_updated"),
        }
    }

    #[tokio::test]
    async fn claude_subagent_rebinds_streams_child_events_and_protects_async_background_runs() {
        let core = test_core("claude-subagent-flow");
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        // 1. Main assistant starts Agent tool_use -> emits provisional subagent delta.
        handle_assistant_message(
            &core,
            &events_tx,
            &json!({
                "type": "assistant",
                "message": {
                    "id": "msg-main-1",
                    "content": [{
                        "type": "tool_use",
                        "id": "toolu_agent_1",
                        "name": "Agent",
                        "input": {
                            "description": "Audit codebase",
                            "subagent_type": "Explore",
                            "prompt": "Find all callers",
                            "run_in_background": true
                        }
                    }]
                }
            }),
        );

        match events_rx.try_recv().expect("provisional upsert") {
            ClientEvent::SubagentUpserted(delta) => {
                assert_eq!(delta.subagent_id.as_str(), "provisional:toolu_agent_1");
                assert_eq!(delta.label.as_deref(), Some("Audit codebase"));
                assert_eq!(delta.agent_type.as_deref(), Some("Explore"));
                assert_eq!(delta.initial_prompt.as_deref(), Some("Find all callers"));
                assert_eq!(delta.is_background, Some(true));
                assert_eq!(delta.can_stop, Some(false));
            }
            _ => panic!("expected provisional SubagentUpserted"),
        }

        // 2. task_started rebinds provisional -> canonical task_id.
        handle_task_system_event(
            &core,
            &events_tx,
            "task_started",
            &json!({
                "task_id": "agent-real-1",
                "task_type": "local_agent",
                "tool_use_id": "toolu_agent_1",
                "description": "Audit codebase"
            }),
        );

        match events_rx.try_recv().expect("rebind") {
            ClientEvent::SubagentRebound {
                from_subagent_id,
                to_subagent_id,
            } => {
                assert_eq!(from_subagent_id.as_str(), "provisional:toolu_agent_1");
                assert_eq!(to_subagent_id.as_str(), "agent-real-1");
            }
            _ => panic!("expected SubagentRebound"),
        }

        match events_rx.try_recv().expect("canonical upsert") {
            ClientEvent::SubagentUpserted(delta) => {
                assert_eq!(delta.subagent_id.as_str(), "agent-real-1");
                assert_eq!(delta.can_stop, Some(true));
            }
            _ => panic!("expected canonical SubagentUpserted"),
        }

        // 3. Child stream_event with parent_tool_use_id routes to agent-real-1.
        handle_stream_event(
            &core,
            &events_tx,
            &json!({
                "type": "stream_event",
                "parent_tool_use_id": "toolu_agent_1",
                "event": {
                    "type": "message_start",
                    "message": { "id": "child-msg-1", "model": "claude-sonnet-4-5" }
                }
            }),
        );

        match events_rx.try_recv().expect("observed model") {
            ClientEvent::SubagentUpserted(delta) => {
                assert_eq!(delta.subagent_id.as_str(), "agent-real-1");
                assert_eq!(delta.model.as_deref(), Some("claude-sonnet-4-5"));
            }
            _ => panic!("expected observed model update"),
        }

        handle_stream_event(
            &core,
            &events_tx,
            &json!({
                "type": "stream_event",
                "parent_tool_use_id": "toolu_agent_1",
                "event": {
                    "type": "content_block_delta",
                    "delta": { "type": "text_delta", "text": "Scanning files..." }
                }
            }),
        );

        match events_rx.try_recv().expect("child text delta") {
            ClientEvent::Transcript {
                target: TranscriptTarget::Subagent { subagent_id, .. },
                event: TranscriptEvent::AssistantTextDelta(text),
            } => {
                assert_eq!(subagent_id.as_str(), "agent-real-1");
                assert_eq!(text, "Scanning files...");
            }
            _ => panic!("expected subagent transcript text delta"),
        }

        // 4. Async tool_result must NOT settle the background subagent early.
        handle_user_message(
            &core,
            &events_tx,
            &json!({
                "type": "user",
                "tool_use_result": { "isAsync": true, "agentId": "agent-real-1" },
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "toolu_agent_1",
                        "content": "Launched in background"
                    }]
                }
            }),
        );

        match events_rx.try_recv().expect("async bg keep-running") {
            ClientEvent::SubagentUpserted(delta) => {
                assert_eq!(delta.subagent_id.as_str(), "agent-real-1");
                assert_eq!(delta.status, None);
                assert_eq!(delta.is_background, Some(true));
            }
            _ => panic!("expected non-settling SubagentUpserted"),
        }

        // 5. Permission control_request with agentID attributes to agent-real-1.
        handle_incoming_control_request(
            &core,
            &events_tx,
            &json!({
                "type": "control_request",
                "request_id": "req-perm-1",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "Bash",
                    "tool_use_id": "toolu_child_bash",
                    "agentID": "agent-real-1",
                    "input": { "command": "rg foo" }
                }
            }),
        );

        match events_rx.try_recv().expect("permission prompt") {
            ClientEvent::PermissionRequested { prompt, .. } => {
                assert_eq!(
                    prompt.subagent_id.as_ref().map(SubagentId::as_str),
                    Some("agent-real-1")
                );
            }
            _ => panic!("expected PermissionRequested"),
        }
    }

    #[test]
    fn stream_input_json_delta_emits_tool_input_delta_event() {
        let core = test_core("claude-input-json-delta");
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        handle_stream_event(
            &core,
            &events_tx,
            &json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": "{\"path\":\"Cargo.toml\"}"
                    }
                }
            }),
        );

        match events_rx.try_recv().expect("tool input delta") {
            ClientEvent::ToolInputDelta { delta } => {
                assert_eq!(delta, "{\"path\":\"Cargo.toml\"}");
            }
            _ => panic!("expected ToolInputDelta"),
        }
    }

    #[test]
    fn compact_boundary_system_message_emits_context_compacted() {
        let core = test_core("claude-compact-boundary");
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        handle_system_message(
            &core,
            &events_tx,
            &json!({
                "type": "system",
                "subtype": "compact_boundary",
                "compact_metadata": {
                    "trigger": "auto",
                    "pre_tokens": 120000
                }
            }),
        );

        match events_rx.try_recv().expect("context compacted event") {
            ClientEvent::ContextCompacted { message } => {
                assert_eq!(message, None);
            }
            _ => panic!("expected ContextCompacted"),
        }

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::ContextCompositionUpdated(None))
        ));
    }

    #[test]
    fn claude_result_preserves_current_context_and_attaches_last_turn_cumulative() {
        use nmd_protocol::chat::ContextUsageScope;

        let core = test_core("claude-context-result");
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        handle_stream_event(
            &core,
            &events_tx,
            &json!({
                "type": "stream_event",
                "event": {
                    "type": "message_start",
                    "message": {
                        "id": "msg-1",
                        "usage": {
                            "input_tokens": 5_000,
                            "cache_read_input_tokens": 30_000,
                            "cache_creation_input_tokens": 2_000,
                            "output_tokens": 100
                        }
                    }
                }
            }),
        );

        handle_stream_event(
            &core,
            &events_tx,
            &json!({
                "type": "stream_event",
                "event": {
                    "type": "message_delta",
                    "usage": { "output_tokens": 1_500 }
                }
            }),
        );

        // Drain streaming events before result.
        while events_rx.try_recv().is_ok() {}

        handle_result_message(
            &core,
            &events_tx,
            &json!({
                "type": "result",
                "subtype": "success",
                "usage": {
                    "input_tokens": 15_000,
                    "cache_read_input_tokens": 90_000,
                    "cache_creation_input_tokens": 6_000,
                    "output_tokens": 4_500
                },
                "modelUsage": {
                    "claude-opus-4-6": {
                        "contextWindow": 1_000_000
                    }
                }
            }),
        );

        let usage = match events_rx.try_recv().expect("result usage event") {
            ClientEvent::UsageUpdated(usage) => usage,
            _ => panic!("expected UsageUpdated"),
        };

        // Current context stays at the latest single-request size (37k input + 1.5k output),
        // not overwritten by the multi-step cumulative turn total (115.5k).
        assert_eq!(usage.used_tokens, 38_500);
        assert_eq!(usage.window_tokens, 1_000_000);
        let current = usage.current.expect("current breakdown");
        assert_eq!(current.input_tokens, Some(37_000));
        assert_eq!(current.cache_read_input_tokens, Some(30_000));
        assert_eq!(current.cache_write_input_tokens, Some(2_000));
        assert_eq!(current.output_tokens, Some(1_500));
        let cumulative = usage.cumulative.expect("last turn cumulative");
        assert_eq!(cumulative.scope, ContextUsageScope::LastTurn);
        assert_eq!(cumulative.breakdown.total_tokens, 115_500);
        assert_eq!(cumulative.breakdown.input_tokens, Some(111_000));
        assert_eq!(cumulative.breakdown.output_tokens, Some(4_500));
    }

    #[test]
    fn compact_boundary_with_post_tokens_replaces_current_breakdown_with_total_only() {
        let core = test_core("claude-compact-post-tokens");
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        handle_system_message(
            &core,
            &events_tx,
            &json!({
                "type": "system",
                "subtype": "compact_boundary",
                "compact_metadata": {
                    "trigger": "auto",
                    "pre_tokens": 180_000,
                    "post_tokens": 22_000
                }
            }),
        );

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::ContextCompacted { .. })
        ));

        match events_rx.try_recv().expect("compacted usage update") {
            ClientEvent::UsageUpdated(usage) => {
                assert_eq!(usage.used_tokens, 22_000);
                assert_eq!(usage.current, Some(TokenUsageBreakdown::total_only(22_000)));
            }
            _ => panic!("expected UsageUpdated"),
        }

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::ContextCompositionUpdated(None))
        ));
    }

    #[test]
    fn rate_limit_event_routes_directly_to_telemetry_sink_without_emitting_client_event() {
        use nmd_agent_core::agent_client::{ProviderTelemetryHandle, ProviderTelemetrySink};
        use nmd_agent_core::harness::NormalizedQuotaUpdate;
        use nmd_base::id::ProviderId;
        use parking_lot::RwLock;

        use crate::claude::quota::ClaudeScopedLimitNames;

        struct RecordingSink {
            normalized: Mutex<Vec<(ProviderId, NormalizedQuotaUpdate)>>,
        }

        impl ProviderTelemetrySink for RecordingSink {
            fn record_live_quota(&self, provider_id: ProviderId, update: NormalizedQuotaUpdate) {
                self.normalized.lock().push((provider_id, update));
            }
        }

        let sink = Arc::new(RecordingSink {
            normalized: Mutex::new(Vec::new()),
        });
        let provider_id = ProviderId::from("prov-claude");
        let core = test_core("claude-rate-limit");
        core.lock().telemetry = Some(ProviderTelemetryHandle::new(
            provider_id.clone(),
            Arc::clone(&sink) as Arc<dyn ProviderTelemetrySink>,
        ));
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        // Standard windows normalize directly even before a scoped-limit cache is populated.
        handle_incoming_message(
            &core,
            &events_tx,
            json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "rate_limit_type": "five_hour",
                    "utilization": 0.25,
                    "resets_at": 1_800_000_000_u64
                }
            }),
        );

        assert!(events_rx.try_recv().is_err());
        assert_eq!(sink.normalized.lock().len(), 1);
        assert_eq!(sink.normalized.lock()[0].1.windows[0].id, "five_hour");

        // Model-scoped overage events stay skipped until the scoped-limit name is known.
        handle_incoming_message(
            &core,
            &events_tx,
            json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "rate_limit_type": "seven_day_overage_included",
                    "utilization": 0.5,
                    "resets_at": 1_800_000_000_u64
                }
            }),
        );

        assert!(events_rx.try_recv().is_err());
        assert_eq!(sink.normalized.lock().len(), 1);

        // With an injected scoped-limit cache, normalize model-scoped events into live quota updates.
        let mut cache_map = HashMap::new();

        cache_map.insert(
            provider_id.clone(),
            ClaudeScopedLimitNames {
                overage_included: Some("Fable".to_string()),
            },
        );

        {
            let mut guard = core.lock();
            guard.provider_id = Some(provider_id.clone());
            guard.scoped_limit_names = Some(Arc::new(RwLock::new(cache_map)));
        }

        handle_incoming_message(
            &core,
            &events_tx,
            json!({
                "type": "rate_limit_event",
                "rate_limit_info": {
                    "rate_limit_type": "seven_day_overage_included",
                    "utilization": 0.42,
                    "resets_at": 1_800_000_000_u64
                }
            }),
        );

        assert!(events_rx.try_recv().is_err());
        let recorded = sink.normalized.lock();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[1].0.as_str(), "prov-claude");
        assert_eq!(recorded[1].1.windows.len(), 1);
        assert_eq!(recorded[1].1.windows[0].id, "seven_day_fable");
        assert_eq!(recorded[1].1.windows[0].label, "Weekly · Fable");
    }
}
