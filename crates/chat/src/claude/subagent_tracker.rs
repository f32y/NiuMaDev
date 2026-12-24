use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::{env, fs};

use nmd_base::FieldPatch;
use nmd_base::id::{SubagentId, ToolCallId};
use nmd_platform::path::resolve_home_dir_from_lookup;
use nmd_protocol::chat::{SubagentOperation, SubagentStatus, ToolCallStatus};
use serde_json::{Map, Value};

use crate::agent_client::{
    ClientEvent, LoadedSubagentHistory, SubagentDelta, ToolCallUpdateData, TranscriptEvent,
    extract_inline_image_from_block,
};
use crate::claude::normalize::{
    classify_claude_tool_kind, extract_claude_tool_input_text, extract_claude_tool_locations,
    extract_claude_tool_output, format_claude_tool_title, is_claude_subagent_tool_name,
};
use crate::external_sessions::jsonl::{for_each_jsonl_line, parse_jsonl_bytes};
use crate::external_sessions::paths::{default_home_dir, parse_timestamp_ms};
use crate::normalize_common::truncate_chars;
use crate::provider_ops::get_env_value;

pub const PROVISIONAL_SUBAGENT_PREFIX: &str = "provisional:";
const MAX_SUBAGENT_HISTORY_LINES: usize = 5_000;
const MAX_OPERATION_SUMMARY_CHARS: usize = 160;
const MAX_RESULT_PREVIEW_CHARS: usize = 4_000;

pub fn is_provisional_subagent_id(id: &str) -> bool {
    id.starts_with(PROVISIONAL_SUBAGENT_PREFIX)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParentRoute {
    Main,
    Excluded,
    Subagent {
        subagent_id: SubagentId,
        parent_subagent_id: Option<SubagentId>,
    },
}

pub enum TaskSystemDecision {
    Subagent(Vec<ClientEvent>),
    BackgroundTask,
    Ignore,
}

#[derive(Default)]
pub struct ChildStreamState {
    pub current_message_id: Option<String>,
    pub streamed_text_by_msg: HashMap<String, usize>,
    pub streamed_thinking_by_msg: HashMap<String, usize>,
    pub tool_names_by_id: HashMap<String, String>,
    pub announced_tool_ids: HashSet<String>,
}

impl ChildStreamState {
    pub fn record_streamed_text(&mut self) {
        if let Some(msg_id) = self.current_message_id.clone() {
            *self.streamed_text_by_msg.entry(msg_id).or_insert(0) += 1;
        }
    }

    pub fn record_streamed_thinking(&mut self) {
        if let Some(msg_id) = self.current_message_id.clone() {
            *self.streamed_thinking_by_msg.entry(msg_id).or_insert(0) += 1;
        }
    }

    pub fn reset_turn_dedup(&mut self) {
        self.current_message_id = None;

        self.streamed_text_by_msg.clear();
        self.streamed_thinking_by_msg.clear();
    }
}

#[derive(Default)]
struct TrackedSubagent {
    known: bool,
    background: bool,
    parent: Option<SubagentId>,
    observed_model: Option<String>,
    stream: ChildStreamState,
}

/// Tracks Claude Code subagent lifecycle, provisional-to-canonical ID rebinding,
/// nested parent-child ancestry, background task protection, and child stream state.
#[derive(Default)]
pub struct ClaudeSubagentTracker {
    tool_use_to_subagent: HashMap<String, SubagentId>,
    tool_use_parent: HashMap<String, Option<SubagentId>>,
    excluded_task_ids: HashSet<String>,
    excluded_tool_use_ids: HashSet<String>,
    tool_call_owner: HashMap<String, SubagentId>,
    subagents: HashMap<SubagentId, TrackedSubagent>,
}

impl ClaudeSubagentTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear_all(&mut self) {
        self.tool_use_to_subagent.clear();
        self.tool_use_parent.clear();
        self.excluded_task_ids.clear();
        self.excluded_tool_use_ids.clear();
        self.tool_call_owner.clear();
        self.subagents.clear();
    }

    pub fn reset_turn_streams(&mut self) {
        for subagent in self.subagents.values_mut() {
            subagent.stream.reset_turn_dedup();
        }
    }

    pub fn resolve_parent_route(&self, parent_tool_use_id: Option<&str>) -> ParentRoute {
        let Some(raw) = parent_tool_use_id
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            return ParentRoute::Main;
        };

        if self.excluded_tool_use_ids.contains(raw) || self.excluded_task_ids.contains(raw) {
            return ParentRoute::Excluded;
        }

        if let Some(subagent_id) = self.tool_use_to_subagent.get(raw) {
            let parent_subagent_id = self
                .subagents
                .get(subagent_id)
                .and_then(|s| s.parent.clone());

            return ParentRoute::Subagent {
                subagent_id: subagent_id.clone(),
                parent_subagent_id,
            };
        }

        let direct_id = SubagentId::from(raw);

        if let Some(entry) = self.subagents.get(&direct_id)
            && entry.known
        {
            return ParentRoute::Subagent {
                subagent_id: direct_id,
                parent_subagent_id: entry.parent.clone(),
            };
        }

        ParentRoute::Excluded
    }

    pub fn child_stream_mut(&mut self, subagent_id: &SubagentId) -> &mut ChildStreamState {
        &mut self
            .subagents
            .entry(subagent_id.clone())
            .or_default()
            .stream
    }

    pub fn record_child_tool_owner(&mut self, tool_use_id: &str, owner: &SubagentId) {
        if !tool_use_id.is_empty() {
            self.tool_call_owner
                .insert(tool_use_id.to_string(), owner.clone());
        }
    }

    pub fn resolve_control_request_subagent(
        &self,
        request_obj: &Map<String, Value>,
        tool_use_id: &str,
    ) -> Option<SubagentId> {
        for key in ["agentID", "agent_id", "agentId", "task_id", "taskId"] {
            if let Some(raw) = request_obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            {
                if self.excluded_task_ids.contains(raw) {
                    return None;
                }

                return Some(SubagentId::from(raw));
            }
        }

        for key in ["parent_tool_use_id", "parentToolUseId"] {
            if let Some(raw) = request_obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                && let Some(subagent_id) = self.tool_use_to_subagent.get(raw)
            {
                return Some(subagent_id.clone());
            }
        }

        if !tool_use_id.is_empty()
            && let Some(owner) = self.tool_call_owner.get(tool_use_id)
        {
            return Some(owner.clone());
        }

        None
    }

    pub fn on_subagent_tool_use_started(
        &mut self,
        tool_use_id: &str,
        parent_subagent_id: Option<SubagentId>,
    ) {
        if tool_use_id.is_empty() {
            return;
        }

        self.tool_use_parent
            .insert(tool_use_id.to_string(), parent_subagent_id.clone());

        if !self.tool_use_to_subagent.contains_key(tool_use_id) {
            let provisional = provisional_id_for_tool_use(tool_use_id);

            self.tool_use_to_subagent
                .insert(tool_use_id.to_string(), provisional.clone());

            let entry = self.subagents.entry(provisional).or_default();

            entry.known = true;

            if let Some(parent_id) = parent_subagent_id {
                entry.parent = Some(parent_id);
            }
        }
    }

    pub fn on_subagent_tool_use_complete(
        &mut self,
        tool_use_id: &str,
        input: Option<&Value>,
        parent_subagent_id: Option<SubagentId>,
        now: u64,
    ) -> Vec<ClientEvent> {
        if tool_use_id.is_empty() {
            return Vec::new();
        }

        let resolved_parent = parent_subagent_id
            .or_else(|| self.tool_use_parent.get(tool_use_id).and_then(Clone::clone));

        self.tool_use_parent
            .insert(tool_use_id.to_string(), resolved_parent.clone());

        let obj = input.and_then(Value::as_object);

        let resume_id = obj
            .and_then(|map| map.get("resume"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty());

        let is_resume = resume_id.is_some();

        let description = obj
            .and_then(|map| {
                map.get("description")
                    .or_else(|| map.get("name"))
                    .or_else(|| map.get("title"))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let subagent_type = obj
            .and_then(|map| map.get("subagent_type").or_else(|| map.get("agent_type")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let model = obj
            .and_then(|map| map.get("model"))
            .and_then(Value::as_str)
            .and_then(normalize_claude_model_name);

        let prompt = obj
            .and_then(|map| map.get("prompt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let run_in_background = obj
            .and_then(|map| {
                map.get("run_in_background")
                    .or_else(|| map.get("runInBackground"))
            })
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut events = Vec::new();

        let subagent_id = if let Some(resume) = resume_id {
            let target = SubagentId::from(resume);

            if let Some(existing) = self.tool_use_to_subagent.get(tool_use_id).cloned()
                && existing != target
            {
                self.rebind_internal(&existing, &target);

                if !is_provisional_subagent_id(existing.as_str()) {
                    events.push(ClientEvent::SubagentRebound {
                        from_subagent_id: existing,
                        to_subagent_id: target.clone(),
                    });
                }
            }

            target
        } else if let Some(existing) = self.tool_use_to_subagent.get(tool_use_id) {
            existing.clone()
        } else {
            provisional_id_for_tool_use(tool_use_id)
        };

        self.tool_use_to_subagent
            .insert(tool_use_id.to_string(), subagent_id.clone());

        let entry = self.subagents.entry(subagent_id.clone()).or_default();

        entry.known = true;

        if run_in_background {
            entry.background = true;
        }

        if let Some(ref parent_id) = resolved_parent {
            entry.parent = Some(parent_id.clone());
        }

        if let Some(ref m) = model {
            entry.observed_model = Some(m.clone());
        }

        let label = description.or_else(|| subagent_type.clone());
        let is_provisional = is_provisional_subagent_id(subagent_id.as_str());

        events.push(ClientEvent::SubagentUpserted(SubagentDelta {
            subagent_id: subagent_id.clone(),
            parent_subagent_id: resolved_parent.clone(),
            turn: None,
            label,
            agent_type: subagent_type,
            model,
            effort: None,
            status: Some(SubagentStatus::Running),
            started_at_ms: (!is_resume).then_some(now),
            settled_at_ms: None,
            tokens: None,
            tool_count: None,
            current_operation: FieldPatch::Unchanged,
            last_message: None,
            error: None,
            is_background: run_in_background.then_some(true),
            can_stop: Some(!is_provisional),
            has_transcript: Some(true),
            initial_prompt: (!is_resume).then(|| prompt.clone()).flatten(),
            reopen: is_resume,
        }));

        if is_resume && let Some(follow_up) = prompt {
            events.push(ClientEvent::SubagentTranscript {
                subagent_id,
                parent_subagent_id: resolved_parent,
                event: TranscriptEvent::UserMessage {
                    text: follow_up,
                    images: Vec::new(),
                    created_at_ms: Some(now),
                },
            });
        }

        events
    }

    pub fn on_task_system_event(
        &mut self,
        subtype: &str,
        message: &Value,
        now: u64,
    ) -> TaskSystemDecision {
        let Some(task_id) = message
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return TaskSystemDecision::Ignore;
        };

        let tool_use_id = message
            .get("tool_use_id")
            .or_else(|| message.get("toolUseId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());

        let is_ambient = message
            .get("ambient")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let skip_transcript = message
            .get("skip_transcript")
            .or_else(|| message.get("skipTranscript"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if is_ambient || skip_transcript {
            self.mark_excluded(task_id, tool_use_id);

            return TaskSystemDecision::Ignore;
        }

        let task_type = message
            .get("task_type")
            .or_else(|| message.get("taskType"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");

        if is_non_subagent_task_type(task_type) {
            self.mark_excluded(task_id, tool_use_id);

            return TaskSystemDecision::BackgroundTask;
        }

        if self.excluded_task_ids.contains(task_id) {
            return TaskSystemDecision::BackgroundTask;
        }

        let subagent_type = message
            .get("subagent_type")
            .or_else(|| message.get("subagentType"))
            .or_else(|| message.get("agent_type"))
            .or_else(|| message.get("agentType"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let has_spawn_depth = message
            .get("spawn_depth")
            .or_else(|| message.get("spawnDepth"))
            .is_some_and(|val| !val.is_null());

        let canonical_id = SubagentId::from(task_id);

        let is_known_by_tool = tool_use_id.is_some_and(|tid| {
            self.tool_use_to_subagent.contains_key(tid) && !self.excluded_tool_use_ids.contains(tid)
        });

        let is_subagent = is_subagent_task_type(task_type)
            || subagent_type.is_some()
            || has_spawn_depth
            || self.subagents.get(&canonical_id).is_some_and(|s| s.known)
            || is_known_by_tool;

        if !is_subagent {
            return TaskSystemDecision::BackgroundTask;
        }

        let mut events = Vec::new();

        if let Some(tid) = tool_use_id {
            if let Some(old_id) = self.tool_use_to_subagent.get(tid).cloned()
                && old_id != canonical_id
            {
                self.rebind_internal(&old_id, &canonical_id);

                events.push(ClientEvent::SubagentRebound {
                    from_subagent_id: old_id,
                    to_subagent_id: canonical_id.clone(),
                });
            }

            self.tool_use_to_subagent
                .insert(tid.to_string(), canonical_id.clone());
        }

        self.subagents
            .entry(canonical_id.clone())
            .or_default()
            .known = true;

        let explicit_parent = message
            .get("parent_task_id")
            .or_else(|| message.get("parentTaskId"))
            .or_else(|| message.get("parent_subagent_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(SubagentId::from);

        let parent_subagent_id = explicit_parent
            .or_else(|| {
                tool_use_id
                    .and_then(|tid| self.tool_use_parent.get(tid))
                    .and_then(Clone::clone)
            })
            .or_else(|| {
                self.subagents
                    .get(&canonical_id)
                    .and_then(|s| s.parent.clone())
            });

        if let Some(ref parent_id) = parent_subagent_id
            && parent_id != &canonical_id
        {
            self.subagents
                .entry(canonical_id.clone())
                .or_default()
                .parent = Some(parent_id.clone());
        }

        let raw_status = message
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        let status = map_claude_task_status(&raw_status, subtype);
        let is_terminal = status.is_some_and(SubagentStatus::is_terminal);

        let is_background = message
            .get("is_backgrounded")
            .or_else(|| message.get("isBackgrounded"))
            .or_else(|| message.get("run_in_background"))
            .and_then(Value::as_bool);

        if is_background == Some(true) {
            self.subagents
                .entry(canonical_id.clone())
                .or_default()
                .background = true;
        }

        let tokens = extract_usage_total_tokens(message.get("usage")).or_else(|| {
            message
                .get("total_tokens")
                .or_else(|| message.get("totalTokens"))
                .and_then(Value::as_u64)
        });

        let description = message
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let summary_text = message
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let error_text = message
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let end_time = message
            .get("end_time")
            .or_else(|| message.get("endTime"))
            .and_then(parse_timestamp_ms);

        let last_tool_name = message
            .get("last_tool_name")
            .or_else(|| message.get("lastToolName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        let current_operation = if is_terminal {
            FieldPatch::Clear
        } else if subtype == "task_progress" {
            let op_summary = summary_text
                .clone()
                .or_else(|| description.clone())
                .or_else(|| last_tool_name.clone());

            match op_summary {
                Some(summary) => FieldPatch::Set(SubagentOperation {
                    tool_name: last_tool_name.clone().unwrap_or_else(|| "tool".to_string()),
                    summary: Some(truncate_chars(&summary, MAX_OPERATION_SUMMARY_CHARS)),
                }),
                None => FieldPatch::Unchanged,
            }
        } else {
            FieldPatch::Unchanged
        };

        let label = match subtype {
            "task_started" | "task_updated" => description,
            _ => None,
        };

        let last_message = if subtype == "task_notification" {
            summary_text
                .or_else(|| {
                    message
                        .get("result")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string)
                })
                .map(|text| truncate_chars(&text, MAX_RESULT_PREVIEW_CHARS))
        } else {
            None
        };

        let agent_type = subagent_type.or_else(|| {
            (!task_type.is_empty() && !is_subagent_task_type(task_type))
                .then(|| task_type.to_string())
        });

        let can_stop = if is_terminal {
            Some(false)
        } else if subtype == "task_started" || status == Some(SubagentStatus::Running) {
            Some(true)
        } else {
            None
        };

        let started_at_ms = (subtype == "task_started").then_some(now);
        let settled_at_ms = is_terminal.then(|| end_time.unwrap_or(now));

        events.push(ClientEvent::SubagentUpserted(SubagentDelta {
            subagent_id: canonical_id,
            parent_subagent_id,
            turn: None,
            label,
            agent_type,
            model: message
                .get("model")
                .and_then(Value::as_str)
                .and_then(normalize_claude_model_name),
            effort: None,
            status,
            started_at_ms,
            settled_at_ms,
            tokens,
            tool_count: None,
            current_operation,
            last_message,
            error: error_text,
            is_background,
            can_stop,
            has_transcript: Some(true),
            initial_prompt: None,
            reopen: false,
        }));

        TaskSystemDecision::Subagent(events)
    }

    pub fn on_subagent_tool_result(
        &mut self,
        tool_use_id: &str,
        is_error: bool,
        content: Option<&Value>,
        tool_use_result: Option<&Value>,
        now: u64,
    ) -> Vec<ClientEvent> {
        if tool_use_id.is_empty() {
            return Vec::new();
        }

        let mut events = Vec::new();

        let mut current_id = self
            .tool_use_to_subagent
            .get(tool_use_id)
            .cloned()
            .unwrap_or_else(|| provisional_id_for_tool_use(tool_use_id));

        let structured = tool_use_result.and_then(Value::as_object);

        if let Some(agent_id) = structured
            .and_then(|obj| {
                obj.get("agentId")
                    .or_else(|| obj.get("agent_id"))
                    .or_else(|| obj.get("taskId"))
                    .or_else(|| obj.get("task_id"))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            let target_id = SubagentId::from(agent_id);

            if target_id != current_id {
                self.rebind_internal(&current_id, &target_id);

                events.push(ClientEvent::SubagentRebound {
                    from_subagent_id: current_id,
                    to_subagent_id: target_id.clone(),
                });

                current_id = target_id;
            }
        }

        self.tool_use_to_subagent
            .insert(tool_use_id.to_string(), current_id.clone());

        let is_async = structured.is_some_and(|obj| {
            obj.get("isAsync")
                .or_else(|| obj.get("is_async"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || obj.get("status").and_then(Value::as_str) == Some("async_launched")
        });

        let (stored_parent, is_bg) = {
            let entry = self.subagents.entry(current_id.clone()).or_default();

            entry.known = true;

            if is_async {
                entry.background = true;
            }

            (entry.parent.clone(), entry.background)
        };

        let total_tokens = structured.and_then(|obj| {
            obj.get("totalTokens")
                .or_else(|| obj.get("total_tokens"))
                .and_then(Value::as_u64)
                .or_else(|| extract_usage_total_tokens(obj.get("usage")))
        });

        let parent_subagent_id =
            stored_parent.or_else(|| self.tool_use_parent.get(tool_use_id).and_then(Clone::clone));

        if is_bg && !is_error {
            events.push(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id: current_id.clone(),
                parent_subagent_id,
                turn: None,
                label: None,
                agent_type: None,
                model: None,
                effort: None,
                status: None,
                started_at_ms: None,
                settled_at_ms: None,
                tokens: total_tokens,
                tool_count: None,
                current_operation: FieldPatch::Unchanged,
                last_message: None,
                error: None,
                is_background: Some(true),
                can_stop: Some(!is_provisional_subagent_id(current_id.as_str())),
                has_transcript: Some(true),
                initial_prompt: None,
                reopen: false,
            }));

            return events;
        }

        let output_text = extract_subagent_result_text(content, tool_use_result)
            .map(|text| truncate_chars(&text, MAX_RESULT_PREVIEW_CHARS));

        let status = if is_error {
            SubagentStatus::Failed
        } else {
            SubagentStatus::Completed
        };

        events.push(ClientEvent::SubagentUpserted(SubagentDelta {
            subagent_id: current_id,
            parent_subagent_id,
            turn: None,
            label: None,
            agent_type: None,
            model: None,
            effort: None,
            status: Some(status),
            started_at_ms: None,
            settled_at_ms: Some(now),
            tokens: total_tokens,
            tool_count: None,
            current_operation: FieldPatch::Clear,
            last_message: (!is_error).then(|| output_text.clone()).flatten(),
            error: is_error.then_some(output_text).flatten(),
            is_background: None,
            can_stop: Some(false),
            has_transcript: Some(true),
            initial_prompt: None,
            reopen: false,
        }));

        events
    }

    pub fn observe_subagent_model(
        &mut self,
        subagent_id: &SubagentId,
        raw_model: Option<&str>,
    ) -> Option<ClientEvent> {
        let model = raw_model.and_then(normalize_claude_model_name)?;

        let entry = self.subagents.entry(subagent_id.clone()).or_default();

        if entry.observed_model.as_ref() == Some(&model) {
            return None;
        }

        entry.observed_model = Some(model.clone());

        let parent_subagent_id = entry.parent.clone();

        Some(ClientEvent::SubagentUpserted(SubagentDelta {
            subagent_id: subagent_id.clone(),
            parent_subagent_id,
            model: Some(model),
            ..SubagentDelta::default()
        }))
    }

    fn mark_excluded(&mut self, task_id: &str, tool_use_id: Option<&str>) {
        self.excluded_task_ids.insert(task_id.to_string());

        if let Some(tid) = tool_use_id {
            self.excluded_tool_use_ids.insert(tid.to_string());
        }
    }

    fn rebind_internal(&mut self, from: &SubagentId, to: &SubagentId) {
        if from == to {
            return;
        }

        for mapped in self.tool_use_to_subagent.values_mut() {
            if mapped == from {
                *mapped = to.clone();
            }
        }

        for parent in self.tool_use_parent.values_mut() {
            if parent.as_ref() == Some(from) {
                *parent = Some(to.clone());
            }
        }

        for owner in self.tool_call_owner.values_mut() {
            if owner == from {
                *owner = to.clone();
            }
        }

        for subagent in self.subagents.values_mut() {
            if subagent.parent.as_ref() == Some(from) {
                subagent.parent = Some(to.clone());
            }
        }

        if let Some(old) = self.subagents.remove(from) {
            let entry = self.subagents.entry(to.clone()).or_default();

            entry.known |= old.known;
            entry.background |= old.background;

            if entry.parent.is_none()
                && let Some(parent) = old.parent
                && &parent != to
            {
                entry.parent = Some(parent);
            }

            if entry.observed_model.is_none() {
                entry.observed_model = old.observed_model;
            }

            if entry.stream.current_message_id.is_none() {
                entry.stream.current_message_id = old.stream.current_message_id;
            }

            for (k, v) in old.stream.streamed_text_by_msg {
                *entry.stream.streamed_text_by_msg.entry(k).or_insert(0) += v;
            }

            for (k, v) in old.stream.streamed_thinking_by_msg {
                *entry.stream.streamed_thinking_by_msg.entry(k).or_insert(0) += v;
            }

            for (k, v) in old.stream.tool_names_by_id {
                entry.stream.tool_names_by_id.entry(k).or_insert(v);
            }

            entry
                .stream
                .announced_tool_ids
                .extend(old.stream.announced_tool_ids);
        }
    }
}

/// Loads a Claude Code subagent's local JSONL transcript directly from disk without spawning Node.
pub fn load_claude_subagent_history(
    config_dir_override: Option<&str>,
    env_overrides: &BTreeMap<String, String>,
    session_id: &str,
    subagent_id: &SubagentId,
) -> Option<LoadedSubagentHistory> {
    let clean_session = session_id.trim();
    let clean_subagent = subagent_id.as_str().trim();

    if !is_safe_path_segment(clean_session)
        || !is_safe_path_segment(clean_subagent)
        || is_provisional_subagent_id(clean_subagent)
    {
        return None;
    }

    let path = find_claude_subagent_jsonl(
        config_dir_override,
        env_overrides,
        clean_session,
        clean_subagent,
    )?;

    parse_claude_subagent_jsonl(&path, subagent_id)
}

pub fn parse_claude_subagent_jsonl(
    path: &Path,
    subagent_id: &SubagentId,
) -> Option<LoadedSubagentHistory> {
    let mut events = Vec::new();
    let mut tool_names_by_id: HashMap<String, String> = HashMap::new();
    let mut observed_model: Option<String> = None;
    let mut latest_tokens: Option<u64> = None;
    let mut last_assistant_text: Option<String> = None;
    let mut line_count: usize = 0;

    let _ = for_each_jsonl_line(path, None, |line, _| {
        if line_count >= MAX_SUBAGENT_HISTORY_LINES {
            return false;
        }

        line_count += 1;

        let Some(record) = parse_jsonl_bytes(line) else {
            return true;
        };

        if record.get("isMeta").and_then(Value::as_bool) == Some(true) {
            return true;
        }

        let created_at_ms = record.get("timestamp").and_then(parse_timestamp_ms);
        let record_type = record.get("type").and_then(Value::as_str).unwrap_or("");

        match record_type {
            "user" => {
                let tool_use_result = record
                    .get("toolUseResult")
                    .or_else(|| record.get("tool_use_result"));

                if let Some(content) = record.get("message").and_then(|msg| msg.get("content")) {
                    match content {
                        Value::String(text) => {
                            let trimmed = text.trim();

                            if !trimmed.is_empty() {
                                events.push(TranscriptEvent::UserMessage {
                                    text: trimmed.to_string(),
                                    images: Vec::new(),
                                    created_at_ms,
                                });
                            }
                        }
                        Value::Array(blocks) => {
                            let mut text_parts = Vec::new();
                            let mut images = Vec::new();

                            for block in blocks {
                                let Some(obj) = block.as_object() else {
                                    continue;
                                };

                                match obj.get("type").and_then(Value::as_str) {
                                    Some("tool_result") => {
                                        let Some(tool_id) =
                                            obj.get("tool_use_id").and_then(Value::as_str)
                                        else {
                                            continue;
                                        };

                                        let tool_name = tool_names_by_id
                                            .remove(tool_id)
                                            .unwrap_or_else(|| "tool".to_string());

                                        if is_claude_subagent_tool_name(&tool_name) {
                                            continue;
                                        }

                                        let extracted = extract_claude_tool_output(
                                            &tool_name,
                                            obj.get("content"),
                                            tool_use_result,
                                        );

                                        let is_error = obj
                                            .get("is_error")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);

                                        events.push(TranscriptEvent::ToolCallUpdated(
                                            ToolCallUpdateData {
                                                tool_call_id: ToolCallId::from(tool_id),
                                                name: Some(tool_name),
                                                title: None,
                                                tool_type: None,
                                                status: Some(if is_error {
                                                    ToolCallStatus::Failed
                                                } else {
                                                    ToolCallStatus::Completed
                                                }),
                                                locations: Vec::new(),
                                                diffs: extracted.diffs,
                                                images: extracted.images,
                                                input_text: None,
                                                output_text: extracted.output_text,
                                                exit_code: extracted.exit_code,
                                            },
                                        ));
                                    }
                                    Some("text") => {
                                        if let Some(text) = obj.get("text").and_then(Value::as_str)
                                            && !text.trim().is_empty()
                                        {
                                            text_parts.push(text.trim().to_string());
                                        }
                                    }
                                    Some("image") => {
                                        if let Some(img) =
                                            extract_inline_image_from_block(Some(block))
                                        {
                                            images.push(img);
                                        }
                                    }
                                    _ => {}
                                }
                            }

                            if !text_parts.is_empty() || !images.is_empty() {
                                events.push(TranscriptEvent::UserMessage {
                                    text: text_parts.join("\n"),
                                    images,
                                    created_at_ms,
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            "assistant" => {
                let Some(inner) = record.get("message").and_then(Value::as_object) else {
                    return true;
                };

                if let Some(model) = inner
                    .get("model")
                    .and_then(Value::as_str)
                    .and_then(normalize_claude_model_name)
                {
                    observed_model = Some(model);
                }

                if let Some(tokens) = extract_usage_total_tokens(inner.get("usage")) {
                    latest_tokens = Some(latest_tokens.map_or(tokens, |prev| prev.max(tokens)));
                }

                let Some(blocks) = inner.get("content").and_then(Value::as_array) else {
                    return true;
                };

                for block in blocks {
                    let Some(obj) = block.as_object() else {
                        continue;
                    };

                    match obj.get("type").and_then(Value::as_str) {
                        Some("thinking") => {
                            if let Some(thinking) = obj.get("thinking").and_then(Value::as_str)
                                && !thinking.is_empty()
                            {
                                events
                                    .push(TranscriptEvent::ThoughtTextDelta(thinking.to_string()));
                            }
                        }
                        Some("text") => {
                            if let Some(text) = obj.get("text").and_then(Value::as_str)
                                && !text.is_empty()
                            {
                                last_assistant_text = Some(text.to_string());

                                events.push(TranscriptEvent::AssistantTextDelta(text.to_string()));
                            }
                        }
                        Some("image") => {
                            if let Some(img) = extract_inline_image_from_block(Some(block)) {
                                events.push(TranscriptEvent::AssistantImage(img));
                            }
                        }
                        Some("tool_use") => {
                            let Some(tool_id) = obj.get("id").and_then(Value::as_str) else {
                                continue;
                            };

                            let tool_name =
                                obj.get("name").and_then(Value::as_str).unwrap_or("tool");

                            if is_claude_subagent_tool_name(tool_name) {
                                continue;
                            }

                            let input = obj.get("input");

                            tool_names_by_id.insert(tool_id.to_string(), tool_name.to_string());

                            events.push(TranscriptEvent::ToolCallStarted {
                                tool_call_id: ToolCallId::from(tool_id),
                                name: tool_name.to_string(),
                                title: format_claude_tool_title(tool_name, input),
                                tool_kind: classify_claude_tool_kind(tool_name),
                                status: ToolCallStatus::InProgress,
                                locations: extract_claude_tool_locations(input),
                                input_text: extract_claude_tool_input_text(tool_name, input),
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }

        true
    });

    if events.is_empty() && observed_model.is_none() && latest_tokens.is_none() {
        return None;
    }

    let summary_patch =
        (observed_model.is_some() || latest_tokens.is_some() || last_assistant_text.is_some())
            .then(|| SubagentDelta {
                subagent_id: subagent_id.clone(),
                model: observed_model,
                tokens: latest_tokens,
                last_message: last_assistant_text
                    .map(|text| truncate_chars(text.trim(), MAX_RESULT_PREVIEW_CHARS)),
                has_transcript: Some(true),
                ..SubagentDelta::default()
            });

    Some(LoadedSubagentHistory {
        events,
        summary_patch,
        refresh_on_reopen: false,
    })
}

fn find_claude_subagent_jsonl(
    config_dir_override: Option<&str>,
    env_overrides: &BTreeMap<String, String>,
    session_id: &str,
    subagent_id: &str,
) -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();

    let mut push_root = |path: PathBuf| {
        if !roots.iter().any(|existing| existing == &path) {
            roots.push(path);
        }
    };

    if let Some(dir) = config_dir_override
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        push_root(PathBuf::from(dir));
    }

    if let Some(dir) = get_env_value(env_overrides, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        push_root(PathBuf::from(dir));
    }

    if let Ok(dir) = env::var("CLAUDE_CONFIG_DIR")
        && !dir.trim().is_empty()
    {
        push_root(PathBuf::from(dir.trim()));
    }

    if let Some(home) =
        resolve_home_dir_from_lookup(|key| get_env_value(env_overrides, key).map(str::to_string))
    {
        push_root(home.join(".claude"));
    }

    if let Some(home) = default_home_dir() {
        push_root(home.join(".claude"));
    }

    let candidate_names = if subagent_id.starts_with("agent-") {
        vec![format!("{subagent_id}.jsonl")]
    } else {
        vec![
            format!("agent-{subagent_id}.jsonl"),
            format!("{subagent_id}.jsonl"),
        ]
    };

    for root in roots {
        let projects_dir = root.join("projects");

        let Ok(buckets) = fs::read_dir(&projects_dir) else {
            continue;
        };

        for bucket in buckets.flatten() {
            let subagents_dir = bucket.path().join(session_id).join("subagents");

            for name in &candidate_names {
                let candidate = subagents_dir.join(name);

                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

fn provisional_id_for_tool_use(tool_use_id: &str) -> SubagentId {
    SubagentId::from(format!("{PROVISIONAL_SUBAGENT_PREFIX}{tool_use_id}"))
}

fn is_subagent_task_type(task_type: &str) -> bool {
    matches!(
        task_type,
        "local_agent" | "remote_agent" | "in_process_teammate"
    )
}

fn is_non_subagent_task_type(task_type: &str) -> bool {
    matches!(
        task_type,
        "local_bash"
            | "remote_bash"
            | "bash"
            | "shell"
            | "command"
            | "local_command"
            | "workflow"
            | "cron"
            | "monitor"
            | "dream"
    )
}

fn map_claude_task_status(raw_status: &str, subtype: &str) -> Option<SubagentStatus> {
    match raw_status {
        "completed" | "done" | "succeeded" => Some(SubagentStatus::Completed),
        "failed" | "error" => Some(SubagentStatus::Failed),
        "stopped" | "killed" | "cancelled" | "canceled" | "aborted" => {
            Some(SubagentStatus::Stopped)
        }
        "paused" | "idle" => Some(SubagentStatus::Idle),
        "pending" => Some(SubagentStatus::Pending),
        "running" | "in_progress" => Some(SubagentStatus::Running),
        "" => match subtype {
            "task_started" | "task_progress" => Some(SubagentStatus::Running),
            "task_notification" => Some(SubagentStatus::Completed),
            _ => None,
        },
        _ => None,
    }
}

fn normalize_claude_model_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();

    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("inherit")
        || trimmed.eq_ignore_ascii_case("<synthetic>")
    {
        return None;
    }

    Some(trimmed.to_string())
}

fn extract_usage_total_tokens(usage: Option<&Value>) -> Option<u64> {
    let obj = usage?.as_object()?;

    if let Some(total) = obj
        .get("total_tokens")
        .or_else(|| obj.get("totalTokens"))
        .and_then(Value::as_u64)
        .filter(|&val| val > 0)
    {
        return Some(total);
    }

    let input = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);

    let cache_creation = obj
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let cache_read = obj
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let output = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let sum = input
        .saturating_add(cache_creation)
        .saturating_add(cache_read)
        .saturating_add(output);

    (sum > 0).then_some(sum)
}

fn extract_subagent_result_text(
    content: Option<&Value>,
    tool_use_result: Option<&Value>,
) -> Option<String> {
    if let Some(obj) = tool_use_result.and_then(Value::as_object) {
        if let Some(text) = extract_text_from_value(obj.get("content")) {
            return Some(text);
        }

        for key in ["result", "summary", "text", "error"] {
            if let Some(text) = obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            {
                return Some(text.to_string());
            }
        }
    }

    extract_text_from_value(content)
}

fn extract_text_from_value(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => {
            let trimmed = text.trim();

            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();

            for block in blocks {
                if let Some(obj) = block.as_object()
                    && obj.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = obj.get("text").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    parts.push(text.trim().to_string());
                }
            }

            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

fn is_safe_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 160
        && !segment.contains('/')
        && !segment.contains('\\')
        && !segment.contains("..")
}
