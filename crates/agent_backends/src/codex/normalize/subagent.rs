//! Codex subagent/collab thread normalization and thread history replay helpers.

use nmd_agent_core::agent_client::{
    LoadedSubagentHistory, SubagentDelta, TranscriptEvent, extract_inline_images_from_value,
};
use nmd_agent_core::json_serde::{
    default_on_error, lossy_vec, non_empty_trimmed, parse_map_ref, parse_value_ref,
};
use nmd_agent_core::time::now_ms;
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::SubagentId;
use nmd_protocol::chat::SubagentStatus;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::codex::config::decode_codex_async_question_replies;
use crate::codex::normalize::{
    CodexErrorFieldDto, CodexTokenUsagePayloadDto, MAX_RAW_INPUT_PREVIEW_CHARS,
    normalize_codex_item_completed_event, normalize_codex_item_started_event,
};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct CodexThreadMetadataDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) name: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) agent_nickname: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) agent_role: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) model: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pub(crate) reasoning_effort: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexThreadRefDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexThreadIdParamsDto {
    #[serde(rename = "threadId", deserialize_with = "non_empty_trimmed")]
    thread_id: Option<String>,
    #[serde(rename = "thread_id", deserialize_with = "non_empty_trimmed")]
    thread_id_snake: Option<String>,
    #[serde(rename = "conversationId", deserialize_with = "non_empty_trimmed")]
    conversation_id: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    thread: Option<CodexThreadRefDto>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexThreadSpawnDto {
    #[serde(alias = "parentThreadId", deserialize_with = "non_empty_trimmed")]
    parent_thread_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexSubAgentSourceDto {
    #[serde(alias = "threadSpawn", deserialize_with = "default_on_error")]
    thread_spawn: Option<CodexThreadSpawnDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CodexThreadSourceDto {
    #[serde(alias = "sub_agent", deserialize_with = "default_on_error")]
    sub_agent: Option<CodexSubAgentSourceDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CodexParentThreadDto {
    #[serde(alias = "parent_thread_id", deserialize_with = "non_empty_trimmed")]
    parent_thread_id: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    source: Option<CodexThreadSourceDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CodexParentParamsDto {
    #[serde(alias = "parent_thread_id", deserialize_with = "non_empty_trimmed")]
    parent_thread_id: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    thread: Option<CodexParentThreadDto>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexThreadStatusKind {
    Active,
    Idle,
    NotLoaded,
    SystemError,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexThreadStatusInfo {
    pub thread_status: Option<CodexThreadStatusKind>,
    pub subagent_status: Option<SubagentStatus>,
    pub active_turn_id: Option<String>,
    pub error: Option<String>,
    pub has_turns: bool,
    pub label: Option<String>,
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub last_message: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CodexCollabAgentStateDto {
    status: Option<Value>,
    #[serde(alias = "agent_nickname", deserialize_with = "non_empty_trimmed")]
    agent_nickname: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    nickname: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    name: Option<String>,
    #[serde(alias = "agent_role", deserialize_with = "non_empty_trimmed")]
    agent_role: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    role: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    model: Option<String>,
    #[serde(alias = "reasoning_effort", deserialize_with = "non_empty_trimmed")]
    reasoning_effort: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    effort: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    message: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    error: Option<CodexErrorFieldDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CodexCollabItemDto {
    #[serde(rename = "type")]
    item_type: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    tool: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    id: Option<String>,
    #[serde(alias = "agent_thread_id", deserialize_with = "non_empty_trimmed")]
    agent_thread_id: Option<String>,
    #[serde(alias = "receiver_thread_ids", deserialize_with = "lossy_vec")]
    receiver_thread_ids: Vec<String>,
    #[serde(alias = "agent_nickname", deserialize_with = "non_empty_trimmed")]
    agent_nickname: Option<String>,
    #[serde(alias = "agent_role", deserialize_with = "non_empty_trimmed")]
    agent_role: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    model: Option<String>,
    #[serde(alias = "reasoning_effort", deserialize_with = "non_empty_trimmed")]
    reasoning_effort: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    effort: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    prompt: Option<String>,
    status: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexReasoningItemDto {
    #[serde(deserialize_with = "lossy_vec")]
    summary: Vec<String>,
    #[serde(deserialize_with = "lossy_vec")]
    content: Vec<String>,
}

pub fn extract_codex_thread_id(params: &Value) -> Option<String> {
    let dto: CodexThreadIdParamsDto = parse_value_ref(params)?;
    dto.thread_id
        .or(dto.thread_id_snake)
        .or(dto.conversation_id)
        .or_else(|| dto.thread.and_then(|thread| thread.id))
}

pub fn extract_codex_parent_thread_id(params: &Value) -> Option<String> {
    let dto: CodexParentParamsDto = parse_value_ref(params)?;

    dto.parent_thread_id.or_else(|| {
        let thread = dto.thread?;
        thread
            .parent_thread_id
            .or_else(|| thread.source?.sub_agent?.thread_spawn?.parent_thread_id)
    })
}

pub fn extract_codex_subagent_total_tokens(token_usage: &Value) -> Option<u64> {
    let dto: CodexTokenUsagePayloadDto = parse_value_ref(token_usage)?;

    dto.total
        .and_then(|entry| entry.total_tokens)
        .filter(|&val| val > 0)
        .or_else(|| {
            dto.last
                .and_then(|entry| entry.total_tokens)
                .filter(|&val| val > 0)
        })
}

pub fn is_codex_subagent_item_type(item_type: &str) -> bool {
    matches!(item_type, "collabAgentToolCall" | "subAgentActivity")
}

pub fn normalize_codex_collab_subagent_deltas(
    item: &Map<String, Value>,
    phase_completed: bool,
    parent_subagent_id: Option<SubagentId>,
) -> Vec<SubagentDelta> {
    let Some(dto) = parse_map_ref::<CodexCollabItemDto>(item) else {
        return Vec::new();
    };

    let item_type = dto.item_type.as_deref().unwrap_or("");

    if !is_codex_subagent_item_type(item_type) {
        return Vec::new();
    }

    let tool_name = dto.tool.as_deref().unwrap_or("");
    let agents_states = item
        .get("agentsStates")
        .or_else(|| item.get("agents_states"))
        .and_then(Value::as_object);
    let mut receiver_ids: Vec<String> = Vec::new();

    if let Some(ref single) = dto.agent_thread_id {
        push_unique_non_empty(&mut receiver_ids, single);
    }

    for id in &dto.receiver_thread_ids {
        push_unique_non_empty(&mut receiver_ids, id);
    }

    if let Some(states) = agents_states {
        for key in states.keys() {
            push_unique_non_empty(&mut receiver_ids, key);
        }
    }

    if receiver_ids.is_empty()
        && item_type == "subAgentActivity"
        && let Some(ref fallback) = dto.id
    {
        push_unique_non_empty(&mut receiver_ids, fallback);
    }

    if receiver_ids.is_empty() {
        return Vec::new();
    }

    let item_effort = dto.reasoning_effort.or(dto.effort);
    let item_status = dto
        .status
        .as_deref()
        .and_then(parse_codex_collab_status_str);

    let is_reopen = matches!(
        tool_name,
        "sendInput"
            | "send_input"
            | "resumeAgent"
            | "resume_agent"
            | "followupTask"
            | "followup_task"
    );

    let is_close = matches!(tool_name, "closeAgent" | "close_agent");
    let is_spawn = matches!(tool_name, "spawnAgent" | "spawn_agent");
    let now = now_ms();

    receiver_ids
        .into_iter()
        .map(|tid| {
            let raw_state = agents_states.and_then(|map| map.get(&tid));
            let state = raw_state
                .and_then(parse_value_ref::<CodexCollabAgentStateDto>)
                .unwrap_or_default();
            let (state_status, tagged_message) =
                extract_collab_agent_state_status(raw_state, &state);

            let status = if is_close && phase_completed {
                match state_status {
                    Some(s) if s.is_terminal() => Some(s),
                    _ => Some(SubagentStatus::Stopped),
                }
            } else if let Some(per_agent) = state_status {
                Some(per_agent)
            } else if !phase_completed {
                Some(SubagentStatus::Running)
            } else if is_spawn || is_reopen {
                match item_status {
                    Some(SubagentStatus::Failed) => Some(SubagentStatus::Failed),
                    Some(SubagentStatus::Stopped) => Some(SubagentStatus::Stopped),
                    _ => Some(SubagentStatus::Running),
                }
            } else {
                item_status
            };

            let state_message = state
                .message
                .or(tagged_message)
                .map(|val| truncate_chars_plain(&val, MAX_RAW_INPUT_PREVIEW_CHARS));
            let state_error = state
                .error
                .and_then(CodexErrorFieldDto::into_message)
                .map(|val| truncate_chars_plain(&val, MAX_RAW_INPUT_PREVIEW_CHARS));

            let agent_type = state
                .agent_role
                .or(state.role)
                .or_else(|| dto.agent_role.clone());

            let label = state
                .agent_nickname
                .or(state.nickname)
                .or(state.name)
                .or_else(|| dto.agent_nickname.clone())
                .or_else(|| agent_type.clone());

            let (last_message, error) = if status == Some(SubagentStatus::Failed) {
                (None, state_error.or(state_message))
            } else {
                (state_message, state_error)
            };

            let delta = SubagentDelta::new(tid)
                .with_parent(parent_subagent_id.clone())
                .with_label(label)
                .with_agent_type(agent_type)
                .with_model(state.model.or_else(|| dto.model.clone()))
                .with_effort(
                    state
                        .reasoning_effort
                        .or(state.effort)
                        .or_else(|| item_effort.clone()),
                )
                .with_started_at((!phase_completed || is_spawn).then_some(now))
                .with_last_message(last_message)
                .with_error(error)
                .with_has_transcript(true)
                .with_initial_prompt(
                    (is_spawn && !is_reopen)
                        .then(|| dto.prompt.clone())
                        .flatten(),
                )
                .with_reopen(is_reopen);

            match status {
                Some(s) if s.is_terminal() => delta.settle(s, now),
                Some(s) if s.is_active() => delta.with_status(s).with_can_stop(true),
                other => delta.with_opt_status(other),
            }
        })
        .collect()
}

pub fn parse_codex_thread_status(raw: &Value) -> Option<CodexThreadStatusKind> {
    let status_str = raw
        .as_str()
        .or_else(|| raw.get("type").and_then(Value::as_str))?;

    match status_str.trim().to_ascii_lowercase().as_str() {
        "active" | "running" | "inprogress" | "in_progress" => Some(CodexThreadStatusKind::Active),
        "idle" => Some(CodexThreadStatusKind::Idle),
        "notloaded" | "not_loaded" => Some(CodexThreadStatusKind::NotLoaded),
        "systemerror" | "system_error" | "error" | "failed" => {
            Some(CodexThreadStatusKind::SystemError)
        }
        _ => None,
    }
}

pub fn extract_codex_thread_status_changed(params: &Value) -> Option<CodexThreadStatusKind> {
    params
        .get("status")
        .or_else(|| params.get("thread").and_then(|thread| thread.get("status")))
        .and_then(parse_codex_thread_status)
}

pub fn extract_codex_thread_read_info(response: &Value) -> Option<CodexThreadStatusInfo> {
    let thread = response.get("thread").and_then(Value::as_object)?;
    let thread_status = thread.get("status").and_then(parse_codex_thread_status);
    let turns = thread.get("turns").and_then(Value::as_array);
    let has_turns = turns.is_some_and(|list| !list.is_empty());

    let latest_turn = turns
        .and_then(|list| list.last())
        .and_then(Value::as_object);

    let latest_turn_id = latest_turn
        .and_then(|turn| turn.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let latest_turn_status = latest_turn
        .and_then(|turn| turn.get("status"))
        .and_then(Value::as_str)
        .map(|val| val.trim().to_ascii_lowercase());
    let latest_turn_error = latest_turn
        .and_then(|turn| turn.get("error"))
        .and_then(parse_value_ref::<CodexErrorFieldDto>)
        .and_then(CodexErrorFieldDto::into_message);

    let in_progress_turn_id = turns.and_then(|list| {
        list.iter().rev().find_map(|raw_turn| {
            let turn = raw_turn.as_object()?;
            let status = turn
                .get("status")
                .and_then(Value::as_str)
                .map(|val| val.trim().to_ascii_lowercase())?;

            matches!(
                status.as_str(),
                "inprogress" | "in_progress" | "running" | "active"
            )
            .then(|| {
                turn.get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .map(str::to_string)
            })?
        })
    });

    let last_message = turns.and_then(|list| {
        list.iter().rev().find_map(|raw_turn| {
            let items = raw_turn.get("items").and_then(Value::as_array)?;

            items.iter().rev().find_map(|raw_item| {
                let item = raw_item.as_object()?;
                if item.get("type").and_then(Value::as_str) != Some("agentMessage") {
                    return None;
                }
                let text = item.get("text").and_then(Value::as_str)?.trim();
                (!text.is_empty()).then(|| truncate_chars_plain(text, MAX_RAW_INPUT_PREVIEW_CHARS))
            })
        })
    });

    let (subagent_status, active_turn_id, error) = match thread_status {
        Some(CodexThreadStatusKind::Active) => (
            Some(SubagentStatus::Running),
            in_progress_turn_id.or(latest_turn_id),
            None,
        ),
        Some(CodexThreadStatusKind::SystemError) => (
            Some(SubagentStatus::Failed),
            None,
            latest_turn_error.or_else(|| Some("Codex subagent failed".to_string())),
        ),
        Some(CodexThreadStatusKind::Idle | CodexThreadStatusKind::NotLoaded) => {
            match latest_turn_status.as_deref() {
                Some("completed") => (Some(SubagentStatus::Completed), None, None),
                Some("interrupted" | "cancelled" | "canceled") => {
                    (Some(SubagentStatus::Stopped), None, None)
                }
                Some("failed" | "error" | "errored") => (
                    Some(SubagentStatus::Failed),
                    None,
                    latest_turn_error.or_else(|| Some("Codex subagent failed".to_string())),
                ),
                Some(_) => (Some(SubagentStatus::Completed), None, None),
                None if has_turns => (Some(SubagentStatus::Completed), None, None),
                None => (None, None, None),
            }
        }
        None => match latest_turn_status.as_deref() {
            Some("inprogress" | "in_progress" | "running" | "active") => (
                Some(SubagentStatus::Running),
                in_progress_turn_id.or(latest_turn_id),
                None,
            ),
            Some("completed") => (Some(SubagentStatus::Completed), None, None),
            Some("interrupted" | "cancelled" | "canceled") => {
                (Some(SubagentStatus::Stopped), None, None)
            }
            Some("failed" | "error" | "errored") => (
                Some(SubagentStatus::Failed),
                None,
                latest_turn_error.or_else(|| Some("Codex subagent failed".to_string())),
            ),
            _ => (None, None, None),
        },
    };

    let meta = parse_map_ref::<CodexThreadMetadataDto>(thread).unwrap_or_default();

    Some(CodexThreadStatusInfo {
        thread_status,
        subagent_status,
        active_turn_id,
        error,
        has_turns,
        label: meta.name.or(meta.agent_nickname),
        agent_type: meta.agent_role,
        model: meta.model,
        effort: meta.reasoning_effort,
        last_message,
    })
}

pub fn normalize_codex_thread_read_history(
    response: &Value,
    subagent_id: &SubagentId,
) -> Option<LoadedSubagentHistory> {
    let thread = response.get("thread").and_then(Value::as_object)?;
    let info = extract_codex_thread_read_info(response).unwrap_or_default();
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
                            let async_question_replies = if images.is_empty() {
                                decode_codex_async_question_replies(&text)
                            } else {
                                None
                            };

                            events.push(TranscriptEvent::UserMessage {
                                text,
                                images,
                                async_question_replies,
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

    if events.is_empty()
        && info.label.is_none()
        && info.model.is_none()
        && info.subagent_status.is_none()
    {
        return None;
    }

    let is_terminal = info
        .subagent_status
        .is_some_and(SubagentStatus::is_terminal);
    let now = now_ms();

    let patch = SubagentDelta::new(subagent_id.clone())
        .with_label(info.label)
        .with_agent_type(info.agent_type)
        .with_model(info.model)
        .with_effort(info.effort)
        .with_last_message(
            last_assistant_text
                .map(|text| truncate_chars_plain(text.trim(), MAX_RAW_INPUT_PREVIEW_CHARS))
                .or(info.last_message),
        )
        .with_error(info.error)
        .with_has_transcript(true);

    let summary_patch = Some(match info.subagent_status {
        Some(status) if status.is_terminal() => patch.settle(status, now),
        Some(status) if status.is_active() => patch.with_status(status).with_can_stop(true),
        other => patch.with_opt_status(other),
    });

    Some(LoadedSubagentHistory {
        events,
        summary_patch,
        refresh_on_reopen: !is_terminal,
    })
}

fn parse_codex_collab_status_str(raw: &str) -> Option<SubagentStatus> {
    let lower = raw.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "notfound" | "not_found") {
        return Some(SubagentStatus::Unknown);
    }

    SubagentStatus::parse_known(&lower)
}

fn extract_collab_agent_state_status(
    raw_state: Option<&Value>,
    dto: &CodexCollabAgentStateDto,
) -> (Option<SubagentStatus>, Option<String>) {
    if let Some(status_val) = dto.status.as_ref() {
        let status_str = status_val
            .as_str()
            .or_else(|| status_val.get("type").and_then(Value::as_str));
        if let Some(parsed) = status_str.and_then(parse_codex_collab_status_str) {
            return (Some(parsed), None);
        }
    }

    if let Some(raw) = raw_state {
        if let Some(status_str) = raw.as_str() {
            return (parse_codex_collab_status_str(status_str), None);
        }

        if let Some(obj) = raw.as_object() {
            for (key, val) in obj {
                if let Some(parsed) = parse_codex_collab_status_str(key) {
                    let msg = val
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    return (Some(parsed), msg);
                }
            }
        }
    }

    (None, None)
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
    let Some(dto) = parse_map_ref::<CodexReasoningItemDto>(item) else {
        return String::new();
    };

    for entries in [dto.summary, dto.content] {
        let parts: Vec<&str> = entries
            .iter()
            .map(String::as_str)
            .filter(|val| !val.is_empty())
            .collect();

        if !parts.is_empty() {
            return parts.join("\n\n");
        }
    }

    String::new()
}
