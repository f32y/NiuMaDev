use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::{env, fs};

use nmd_agent_core::agent_client::{
    ClientEvent, LoadedSubagentHistory, SubagentDelta, TranscriptEvent,
};
use nmd_agent_core::jsonl::{for_each_jsonl_line, parse_jsonl_bytes};
use nmd_agent_core::provider_env::get_env_value;
use nmd_agent_core::time::parse_timestamp_ms;
use nmd_agent_core::utils::{extract_str_any, extract_str_ref_any};
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::SubagentId;
use nmd_platform::path::{resolve_home_dir as default_home_dir, resolve_home_dir_from_lookup};
use nmd_protocol::chat::SubagentStatus;
use serde_json::{Map, Value};

use crate::claude::session_log::{
    ClaudeDecodeState, ClaudeLogMode, decode_claude_record, extract_usage_total_tokens,
    normalize_claude_model_name,
};
use crate::shared::session_log::{DecodeDetail, SubagentHistorySink};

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
        if let Some(raw) = extract_str_ref_any(
            request_obj,
            &["agentID", "agent_id", "agentId", "task_id", "taskId"],
        ) {
            return (!self.excluded_task_ids.contains(raw)).then(|| SubagentId::from(raw));
        }

        for key in ["parent_tool_use_id", "parentToolUseId"] {
            if let Some(raw) = extract_str_ref_any(request_obj, &[key])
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
        let resume_id = obj.and_then(|map| extract_str_ref_any(map, &["resume"]));
        let is_resume = resume_id.is_some();
        let description =
            obj.and_then(|map| extract_str_any(map, &["description", "name", "title"]));
        let subagent_type =
            obj.and_then(|map| extract_str_any(map, &["subagent_type", "agent_type"]));
        let model = obj
            .and_then(|map| map.get("model"))
            .and_then(Value::as_str)
            .and_then(normalize_claude_model_name);

        let prompt = obj.and_then(|map| extract_str_any(map, &["prompt"]));
        let run_in_background = obj
            .and_then(|map| get_any(map, &["run_in_background", "runInBackground"]))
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

        let (initial_prompt, follow_up) = if is_resume {
            (None, prompt)
        } else {
            (prompt, None)
        };

        let mut delta = SubagentDelta::new(subagent_id.clone())
            .with_parent(resolved_parent.clone())
            .with_label(label)
            .with_agent_type(subagent_type)
            .with_model(model)
            .with_status(SubagentStatus::Running)
            .with_started_at((!is_resume).then_some(now))
            .with_can_stop(!is_provisional)
            .with_has_transcript(true)
            .with_initial_prompt(initial_prompt)
            .with_reopen(is_resume);

        if run_in_background {
            delta = delta.with_background(true);
        }

        events.push(ClientEvent::SubagentUpserted(delta));

        if let Some(follow_up) = follow_up {
            events.push(ClientEvent::subagent_transcript(
                subagent_id,
                resolved_parent,
                TranscriptEvent::UserMessage {
                    text: follow_up,
                    images: Vec::new(),
                    async_question_replies: None,
                    created_at_ms: Some(now),
                },
            ));
        }

        events
    }

    pub fn on_task_system_event(
        &mut self,
        subtype: &str,
        message: &Value,
        now: u64,
    ) -> TaskSystemDecision {
        let Some(msg) = message.as_object() else {
            return TaskSystemDecision::Ignore;
        };
        let Some(task_id) = extract_str_ref_any(msg, &["task_id", "taskId"]) else {
            return TaskSystemDecision::Ignore;
        };

        let tool_use_id = extract_str_ref_any(msg, &["tool_use_id", "toolUseId"]);
        let is_ambient = msg.get("ambient").and_then(Value::as_bool).unwrap_or(false);
        let skip_transcript = get_any(msg, &["skip_transcript", "skipTranscript"])
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if is_ambient || skip_transcript {
            self.mark_excluded(task_id, tool_use_id);
            return TaskSystemDecision::Ignore;
        }

        let task_type = extract_str_ref_any(msg, &["task_type", "taskType"]).unwrap_or("");

        if is_non_subagent_task_type(task_type) {
            self.mark_excluded(task_id, tool_use_id);
            return TaskSystemDecision::BackgroundTask;
        }
        if self.excluded_task_ids.contains(task_id) {
            return TaskSystemDecision::BackgroundTask;
        }

        let subagent_type = extract_str_any(
            msg,
            &["subagent_type", "subagentType", "agent_type", "agentType"],
        );
        let has_spawn_depth =
            get_any(msg, &["spawn_depth", "spawnDepth"]).is_some_and(|val| !val.is_null());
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

        let explicit_parent = extract_str_ref_any(
            msg,
            &["parent_task_id", "parentTaskId", "parent_subagent_id"],
        )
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

        let raw_status = extract_str_ref_any(msg, &["status"])
            .unwrap_or("")
            .to_ascii_lowercase();
        let status = map_claude_task_status(&raw_status, subtype);

        let is_background = get_any(
            msg,
            &["is_backgrounded", "isBackgrounded", "run_in_background"],
        )
        .and_then(Value::as_bool);

        if is_background == Some(true) {
            self.subagents
                .entry(canonical_id.clone())
                .or_default()
                .background = true;
        }

        let tokens = extract_usage_total_tokens(msg.get("usage"))
            .or_else(|| get_any(msg, &["total_tokens", "totalTokens"]).and_then(Value::as_u64));
        let description = extract_str_any(msg, &["description"]);
        let summary_text = extract_str_any(msg, &["summary"]);
        let error_text = extract_str_any(msg, &["error"]);
        let end_time = get_any(msg, &["end_time", "endTime"]).and_then(parse_timestamp_ms);
        let last_tool_name = extract_str_any(msg, &["last_tool_name", "lastToolName"]);

        let (label, last_message, progress_op) = match subtype {
            "task_started" | "task_updated" => (description, None, None),
            "task_notification" => (
                None,
                summary_text
                    .or_else(|| extract_str_any(msg, &["result"]))
                    .map(|text| truncate_chars_plain(&text, MAX_RESULT_PREVIEW_CHARS)),
                None,
            ),
            "task_progress" => (
                None,
                None,
                summary_text
                    .or(description)
                    .or_else(|| last_tool_name.clone())
                    .map(|summary| {
                        (
                            last_tool_name.unwrap_or_else(|| "tool".to_string()),
                            truncate_chars_plain(&summary, MAX_OPERATION_SUMMARY_CHARS),
                        )
                    }),
            ),
            _ => (None, None, None),
        };

        let agent_type = subagent_type.or_else(|| {
            (!task_type.is_empty() && !is_subagent_task_type(task_type))
                .then(|| task_type.to_string())
        });

        let mut delta = SubagentDelta::new(canonical_id)
            .with_parent(parent_subagent_id)
            .with_label(label)
            .with_agent_type(agent_type)
            .with_model(
                msg.get("model")
                    .and_then(Value::as_str)
                    .and_then(normalize_claude_model_name),
            )
            .with_started_at((subtype == "task_started").then_some(now))
            .with_tokens(tokens)
            .with_last_message(last_message)
            .with_error(error_text)
            .with_has_transcript(true);
        delta.is_background = is_background;

        delta = if let Some(terminal) = status.filter(|s| s.is_terminal()) {
            delta.settle(terminal, end_time.unwrap_or(now))
        } else {
            let mut active = delta.with_opt_status(status);

            if subtype == "task_started" || status == Some(SubagentStatus::Running) {
                active = active.with_can_stop(true);
            }
            if let Some((tool_name, summary)) = progress_op {
                active = active.with_tool_operation(tool_name, Some(summary));
            }

            active
        };

        events.push(ClientEvent::SubagentUpserted(delta));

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
            .and_then(|obj| extract_str_ref_any(obj, &["agentId", "agent_id", "taskId", "task_id"]))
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
            get_any(obj, &["isAsync", "is_async"])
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
            get_any(obj, &["totalTokens", "total_tokens"])
                .and_then(Value::as_u64)
                .or_else(|| extract_usage_total_tokens(obj.get("usage")))
        });

        let parent_subagent_id =
            stored_parent.or_else(|| self.tool_use_parent.get(tool_use_id).and_then(Clone::clone));

        let can_stop_bg = !is_provisional_subagent_id(current_id.as_str());
        let base = SubagentDelta::new(current_id)
            .with_parent(parent_subagent_id)
            .with_tokens(total_tokens)
            .with_has_transcript(true);

        let delta = if is_bg && !is_error {
            base.with_background(true).with_can_stop(can_stop_bg)
        } else {
            let output_text = extract_subagent_result_text(content, tool_use_result)
                .map(|text| truncate_chars_plain(&text, MAX_RESULT_PREVIEW_CHARS));

            if is_error {
                base.settle(SubagentStatus::Failed, now)
                    .with_error(output_text)
            } else {
                base.settle(SubagentStatus::Completed, now)
                    .with_last_message(output_text)
            }
        };

        events.push(ClientEvent::SubagentUpserted(delta));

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

        Some(ClientEvent::SubagentUpserted(
            SubagentDelta::new(subagent_id.clone())
                .with_parent(parent_subagent_id)
                .with_model(Some(model)),
        ))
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
    let mut decode_state = ClaudeDecodeState::default();
    let mut sink = SubagentHistorySink::default();
    let mut records = Vec::new();
    let mut line_count: usize = 0;

    let _ = for_each_jsonl_line(path, None, |line, _| {
        if line_count >= MAX_SUBAGENT_HISTORY_LINES {
            return false;
        }

        line_count += 1;

        let Some(record) = parse_jsonl_bytes(line) else {
            return true;
        };

        records.clear();

        decode_claude_record(
            &record,
            ClaudeLogMode::Subagent,
            DecodeDetail::Full,
            &mut decode_state,
            &mut records,
        );

        sink.apply(records.drain(..));

        true
    });

    sink.into_loaded_history(subagent_id, None, MAX_RESULT_PREVIEW_CHARS, false)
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

    for dir in [
        config_dir_override,
        get_env_value(env_overrides, "CLAUDE_CONFIG_DIR"),
    ]
    .into_iter()
    .flatten()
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
    if raw_status.trim().is_empty() {
        return match subtype {
            "task_started" | "task_progress" => Some(SubagentStatus::Running),
            "task_notification" => Some(SubagentStatus::Completed),
            _ => None,
        };
    }

    SubagentStatus::parse_known(raw_status)
}

fn get_any<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| obj.get(*key))
}

fn extract_subagent_result_text(
    content: Option<&Value>,
    tool_use_result: Option<&Value>,
) -> Option<String> {
    tool_use_result
        .and_then(Value::as_object)
        .and_then(|obj| {
            extract_text_from_value(obj.get("content"))
                .or_else(|| extract_str_any(obj, &["result", "summary", "text", "error"]))
        })
        .or_else(|| extract_text_from_value(content))
}

fn extract_text_from_value(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(Value::Array(blocks)) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(|block| {
                    let obj = block.as_object()?;
                    (obj.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| extract_str_ref_any(obj, &["text"]))?
                })
                .collect();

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
