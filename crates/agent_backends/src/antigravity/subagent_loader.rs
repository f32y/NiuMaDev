pub(crate) use crate::antigravity::paths::{is_valid_antigravity_id, resolve_antigravity_roots};

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use nmd_agent_core::agent_client::{
    ClientEvent, LoadedSubagentHistory, SubagentDelta, normalize_chat_title,
};
use nmd_agent_core::jsonl::{for_each_jsonl_line, for_each_jsonl_tail_line, parse_jsonl_bytes};
use nmd_agent_core::time::{now_ms, parse_timestamp_ms};
use nmd_agent_core::utils::{extract_str_any, extract_str_ref_any};
use nmd_base::FieldUpdate;
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::SubagentId;
use nmd_protocol::chat::SubagentStatus;
use serde_json::{Map, Value};

use crate::antigravity::session_log::{
    AgDecodeState, AgLogMode, decode_antigravity_record, extract_ag_timestamp_ms,
};
use crate::shared::session_log::{DecodeDetail, LogRecord, PlannerTailState, SubagentHistorySink};

const MAX_DESCRIPTOR_BYTES: u64 = 256 * 1024;
const MAX_DISCOVERED_SUBAGENTS: usize = 128;
const MAX_DISCOVERY_DEPTH: usize = 4;
const MAX_SUBAGENT_LOG_LINES: usize = 5_000;
const MAX_PREVIEW_CHARS: usize = 4_000;
const LOG_TAIL_ENRICH_BYTES: u64 = 64 * 1024;

const CONVERSATION_ID_KEYS: &[&str] = &["conversationId", "conversation_id", "subagentId"];
const KILL_ID_KEYS: &[&str] = &["ConversationIds", "conversationIds", "conversation_ids"];
const SPEC_CONTAINER_KEYS: &[&str] = &["subagentDescriptor", "descriptor", "spec"];

/// Reads an Antigravity session's generated title from `cache/conversation_metadata.json` or
/// `conversations/<id>.meta` as a fallback when the CLI does not emit ACP `session_info_update`.
pub fn read_antigravity_cached_session_title(
    roots: &[PathBuf],
    session_id: &str,
) -> Option<String> {
    if !is_valid_antigravity_id(session_id) {
        return None;
    }

    for root in roots {
        let cache_path = root.join("cache").join("conversation_metadata.json");

        if let Ok(raw) = fs::read_to_string(&cache_path)
            && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
            && let Some(entry) = parsed
                .get("conversations")
                .and_then(Value::as_object)
                .or_else(|| parsed.as_object())
                .and_then(|map| map.get(session_id))
            && let Some(title) =
                extract_antigravity_non_placeholder_title(entry.get("summary").unwrap_or(entry))
        {
            return Some(title);
        }

        let meta_path = root
            .join("conversations")
            .join(format!("{session_id}.meta"));

        if let Ok(raw) = fs::read_to_string(&meta_path)
            && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
            && let Some(title) = extract_antigravity_non_placeholder_title(&parsed)
        {
            return Some(title);
        }
    }

    None
}

fn extract_antigravity_non_placeholder_title(value: &Value) -> Option<String> {
    let raw = value
        .as_object()
        .and_then(|obj| extract_str_ref_any(obj, &["Title", "title"]))?;
    let clean = normalize_chat_title(raw);

    (!clean.is_empty() && !matches!(clean.as_str(), "New Chat" | "Antigravity Session"))
        .then_some(clean)
}

#[derive(Clone, Debug, Default)]
struct TrackedSubagentTool {
    tool_name: String,
    action: Option<String>,
    kill_ids: Vec<String>,
    role: Option<String>,
    agent_type: Option<String>,
    model: Option<String>,
    prompt: Option<String>,
}

/// Observes Antigravity ACP tool calls (`invoke_subagent`, `swarm`, `manage_subagents`,
/// `send_message`) to emit immediate subagent metadata and signal brain-directory rescans.
#[derive(Default)]
pub struct AntigravitySubagentObserver {
    tools_by_id: HashMap<String, TrackedSubagentTool>,
}

#[derive(Default)]
pub struct ObservedAntigravityUpdate {
    pub events: Vec<ClientEvent>,
    pub should_scan_brain: bool,
    pub suppress_tool_call: bool,
}

impl AntigravitySubagentObserver {
    pub fn clear(&mut self) {
        self.tools_by_id.clear();
    }

    pub fn observe_session_update(
        &mut self,
        update: &Map<String, Value>,
    ) -> ObservedAntigravityUpdate {
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");

        if !matches!(kind, "tool_call" | "tool_call_update") {
            return ObservedAntigravityUpdate::default();
        }
        let Some(tool_call_id) = update
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return ObservedAntigravityUpdate::default();
        };

        let explicit_name = extract_str_ref_any(update, &["name", "toolName"])
            .or_else(|| {
                update
                    .get("_meta")
                    .and_then(Value::as_object)
                    .and_then(|meta| extract_str_ref_any(meta, &["toolName", "name"]))
            })
            .or_else(|| extract_str_ref_any(update, &["title"]));

        let tool_name = explicit_name
            .map(str::to_string)
            .or_else(|| {
                self.tools_by_id
                    .get(tool_call_id)
                    .map(|t| t.tool_name.clone())
            })
            .unwrap_or_default();

        if !is_antigravity_subagent_tool(&tool_name) {
            return ObservedAntigravityUpdate::default();
        }

        let tracked = self
            .tools_by_id
            .entry(tool_call_id.to_string())
            .or_insert_with(|| TrackedSubagentTool {
                tool_name: tool_name.clone(),
                ..TrackedSubagentTool::default()
            });

        if let Some(input) = update.get("rawInput").and_then(Value::as_object) {
            if let Some(action) = extract_str_any(input, &["Action", "action"]) {
                tracked.action = Some(action.to_ascii_lowercase());
            }

            if let Some(ids) = KILL_ID_KEYS
                .iter()
                .find_map(|key| input.get(*key).and_then(Value::as_array))
            {
                let parsed: Vec<String> = ids
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|id| is_valid_antigravity_id(id))
                    .map(str::to_string)
                    .collect();

                if !parsed.is_empty() {
                    tracked.kill_ids = parsed;
                }
            }

            if let Some(role) = extract_str_any(input, &["Role", "role", "name", "label"]) {
                tracked.role = Some(role);
            }
            if let Some(agent_type) = extract_str_any(input, &["TypeName", "typeName", "agentType"])
            {
                tracked.agent_type = Some(agent_type);
            }

            if let Some(model) = extract_str_any(input, &["Model", "model"])
                .filter(|val| !val.eq_ignore_ascii_case("inherit"))
            {
                tracked.model = Some(model);
            }

            if let Some(prompt) = extract_str_any(input, &["Prompt", "prompt", "brief"]) {
                tracked.prompt = Some(prompt);
            }
        }

        let tracked_snapshot = tracked.clone();
        let status_str = update.get("status").and_then(Value::as_str).unwrap_or("");
        let is_settled = matches!(status_str, "completed" | "failed" | "cancelled");

        if is_settled {
            self.tools_by_id.remove(tool_call_id);
        }

        let mut events = Vec::new();
        let lower_tool = tool_name.trim().to_ascii_lowercase();
        let bare_tool = lower_tool.rsplit(':').next().unwrap_or(&lower_tool);

        if bare_tool == "manage_subagents"
            && status_str == "completed"
            && tracked_snapshot.action.as_deref() == Some("kill")
            && !tracked_snapshot.kill_ids.is_empty()
        {
            let now = now_ms();

            for id in &tracked_snapshot.kill_ids {
                events.push(ClientEvent::SubagentUpserted(
                    SubagentDelta::new(id.clone()).settle(SubagentStatus::Stopped, now),
                ));
            }

            return ObservedAntigravityUpdate {
                events,
                should_scan_brain: true,
                suppress_tool_call: false,
            };
        }

        let is_invoke_subagent = bare_tool == "invoke_subagent";
        let is_swarm_add =
            bare_tool == "swarm" && tracked_snapshot.action.as_deref() == Some("add");
        let is_spawn_tool = is_invoke_subagent
            || (bare_tool == "swarm"
                && matches!(tracked_snapshot.action.as_deref(), None | Some("add")));
        let is_failed_or_cancelled = matches!(status_str, "failed" | "cancelled");

        let extracted_conv_id = is_spawn_tool
            .then(|| {
                extract_conversation_id_from_tool_payload(
                    update.get("rawOutput"),
                    update.get("content"),
                )
            })
            .flatten()
            .filter(|id| is_valid_antigravity_id(id));

        if let Some(conv_id) = extracted_conv_id {
            let label = tracked_snapshot
                .role
                .clone()
                .or_else(|| tracked_snapshot.agent_type.clone());

            let status = match SubagentStatus::parse_known(status_str) {
                Some(s @ (SubagentStatus::Failed | SubagentStatus::Stopped)) => s,
                _ => SubagentStatus::Running,
            };

            events.push(ClientEvent::SubagentUpserted(
                SubagentDelta::new(conv_id)
                    .with_label(label)
                    .with_agent_type(tracked_snapshot.agent_type)
                    .with_model(tracked_snapshot.model)
                    .with_status(status)
                    .with_started_at(Some(now_ms()))
                    .with_can_stop(false)
                    .with_has_transcript(true)
                    .with_initial_prompt(tracked_snapshot.prompt),
            ));

            return ObservedAntigravityUpdate {
                events,
                should_scan_brain: is_settled,
                suppress_tool_call: true,
            };
        }

        if is_invoke_subagent {
            if is_failed_or_cancelled {
                let now = now_ms();

                let terminal = if status_str == "cancelled" {
                    SubagentStatus::Stopped
                } else {
                    SubagentStatus::Failed
                };

                let label = tracked_snapshot
                    .role
                    .clone()
                    .or_else(|| tracked_snapshot.agent_type.clone());
                let error = (terminal == SubagentStatus::Failed).then(|| {
                    extract_tool_payload_text(update.get("rawOutput"), update.get("content"))
                        .unwrap_or_else(|| "Subagent launch failed".to_string())
                });

                events.push(ClientEvent::SubagentUpserted(
                    SubagentDelta::new(format!("failed-spawn:{tool_call_id}"))
                        .with_label(label)
                        .with_agent_type(tracked_snapshot.agent_type)
                        .with_model(tracked_snapshot.model)
                        .with_started_at(Some(now))
                        .settle(terminal, now)
                        .with_error(error)
                        .with_can_stop(false)
                        .with_has_transcript(false)
                        .with_initial_prompt(tracked_snapshot.prompt),
                ));
            }

            return ObservedAntigravityUpdate {
                events,
                should_scan_brain: is_settled && !is_failed_or_cancelled,
                suppress_tool_call: true,
            };
        }

        if is_swarm_add && !is_failed_or_cancelled {
            return ObservedAntigravityUpdate {
                events,
                should_scan_brain: is_settled,
                suppress_tool_call: true,
            };
        }

        ObservedAntigravityUpdate {
            events,
            should_scan_brain: is_settled,
            suppress_tool_call: false,
        }
    }
}

/// Breadth-first walker over `<ag_root>/brain/<parentId>/.system_generated/subagents/*.json`,
/// bounded by `MAX_DISCOVERY_DEPTH` and `MAX_DISCOVERED_SUBAGENTS`.
fn walk_antigravity_brain_subagents<F>(roots: &[PathBuf], parent_session_id: &str, mut visit: F)
where
    F: FnMut(
        &fs::DirEntry,
        Option<&SubagentId>,
        &mut HashSet<String>,
    ) -> ControlFlow<(), Option<String>>,
{
    if !is_valid_antigravity_id(parent_session_id) {
        return;
    }

    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, Option<SubagentId>, usize)> = VecDeque::new();
    let mut discovered_count = 0usize;
    visited.insert(parent_session_id.to_string());
    queue.push_back((parent_session_id.to_string(), None, 0));

    while let Some((current_parent, parent_subagent_id, depth)) = queue.pop_front() {
        if depth >= MAX_DISCOVERY_DEPTH || discovered_count >= MAX_DISCOVERED_SUBAGENTS {
            break;
        }

        for root in roots {
            let subagents_dir = root
                .join("brain")
                .join(&current_parent)
                .join(".system_generated")
                .join("subagents");

            let Ok(entries) = fs::read_dir(&subagents_dir) else {
                continue;
            };

            for entry in entries.flatten() {
                if discovered_count >= MAX_DISCOVERED_SUBAGENTS {
                    break;
                }
                if entry.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }

                match visit(&entry, parent_subagent_id.as_ref(), &mut visited) {
                    ControlFlow::Continue(Some(child_id)) => {
                        discovered_count += 1;
                        let child_subagent_id = SubagentId::from(child_id.clone());
                        queue.push_back((child_id, Some(child_subagent_id), depth + 1));
                    }
                    ControlFlow::Continue(None) => {}
                    ControlFlow::Break(()) => return,
                }
            }
        }
    }
}

fn read_antigravity_descriptor_entry(
    entry: &fs::DirEntry,
    parent: Option<&SubagentId>,
    visited: &mut HashSet<String>,
) -> Option<(String, SubagentDelta)> {
    let path = entry.path();
    let meta = entry.metadata().ok()?;

    if !meta.is_file() || meta.len() > MAX_DESCRIPTOR_BYTES {
        return None;
    }

    let raw = fs::read_to_string(&path).ok()?;
    let parsed = serde_json::from_str::<Value>(&raw).ok()?;
    let delta = parse_antigravity_descriptor(&parsed, &path, parent.cloned())?;
    let child_id = delta.subagent_id.as_str().to_string();

    if !is_valid_antigravity_id(&child_id) || !visited.insert(child_id.clone()) {
        return None;
    }

    Some((child_id, delta))
}

/// Fast scan returning pre-existing subagent IDs under `<ag_root>/brain/<parentId>/.system_generated/subagents/`.
pub fn discover_antigravity_brain_subagent_ids(
    roots: &[PathBuf],
    parent_session_id: &str,
) -> HashSet<String> {
    let mut ids = HashSet::new();

    walk_antigravity_brain_subagents(roots, parent_session_id, |entry, _parent, visited| {
        let path = entry.path();

        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            return ControlFlow::Continue(None);
        };

        if !is_valid_antigravity_id(stem) || !visited.insert(stem.to_string()) {
            return ControlFlow::Continue(None);
        }

        ids.insert(stem.to_string());

        ControlFlow::Continue(Some(stem.to_string()))
    });

    ids
}

/// Scans `<ag_root>/brain/<parentId>/.system_generated/subagents/*.json` breadth-first
/// (bounded by depth 4 and 128 subagents) and converts descriptors into `SubagentDelta`s.
pub fn discover_antigravity_brain_subagents(
    roots: &[PathBuf],
    parent_session_id: &str,
) -> Vec<SubagentDelta> {
    let mut deltas = Vec::new();

    walk_antigravity_brain_subagents(roots, parent_session_id, |entry, parent, visited| {
        let Some((child_id, mut delta)) = read_antigravity_descriptor_entry(entry, parent, visited)
        else {
            return ControlFlow::Continue(None);
        };

        enrich_delta_from_subagent_log(roots, &child_id, &mut delta);
        deltas.push(delta);

        ControlFlow::Continue(Some(child_id))
    });

    deltas
}

/// Loads an Antigravity subagent's transcript from
/// `<ag_root>/brain/<subagentId>/.system_generated/logs/transcript_full.jsonl`
/// (with fallback to `transcript.jsonl`) and merges descriptor metadata.
pub fn load_antigravity_subagent_history(
    roots: &[PathBuf],
    parent_session_id: &str,
    subagent_id: &SubagentId,
) -> Option<LoadedSubagentHistory> {
    let sid = subagent_id.as_str().trim();

    if !is_valid_antigravity_id(sid) {
        return None;
    }

    let descriptor = find_antigravity_descriptor(roots, parent_session_id, sid);
    let log_path = find_antigravity_brain_log(roots, sid, true);
    let mut decode_state = AgDecodeState::default();
    let mut sink = SubagentHistorySink::default();
    let mut records = Vec::new();
    let mut line_count: usize = 0;

    if let Some(ref path) = log_path {
        let _ = for_each_jsonl_line(path, None, |line, _| {
            if line_count >= MAX_SUBAGENT_LOG_LINES {
                return false;
            }

            line_count += 1;

            let Some(record) = parse_jsonl_bytes(line) else {
                return true;
            };

            records.clear();

            decode_antigravity_record(
                &record,
                AgLogMode::Subagent,
                DecodeDetail::Full,
                &mut decode_state,
                &mut records,
            );

            sink.apply(records.drain(..));

            true
        });
    }

    if sink.events.is_empty() && descriptor.is_none() {
        return None;
    }

    let base_descriptor = descriptor.unwrap_or_else(|| SubagentDelta::new(subagent_id.clone()));
    sink.into_loaded_history(subagent_id, Some(base_descriptor), MAX_PREVIEW_CHARS, true)
}

pub(crate) fn find_antigravity_brain_log(
    roots: &[PathBuf],
    id: &str,
    prefer_full: bool,
) -> Option<PathBuf> {
    let filenames = if prefer_full {
        ["transcript_full.jsonl", "transcript.jsonl"]
    } else {
        ["transcript.jsonl", "transcript_full.jsonl"]
    };

    for root in roots {
        let logs_dir = root
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs");

        for filename in filenames {
            let candidate = logs_dir.join(filename);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn find_antigravity_descriptor(
    roots: &[PathBuf],
    parent_session_id: &str,
    subagent_id: &str,
) -> Option<SubagentDelta> {
    let mut found = None;

    walk_antigravity_brain_subagents(roots, parent_session_id, |entry, parent, visited| {
        let Some((child_id, delta)) = read_antigravity_descriptor_entry(entry, parent, visited)
        else {
            return ControlFlow::Continue(None);
        };

        if child_id == subagent_id {
            found = Some(delta);
            return ControlFlow::Break(());
        }

        ControlFlow::Continue(Some(child_id))
    });

    let mut delta = found?;
    enrich_delta_from_subagent_log(roots, subagent_id, &mut delta);

    Some(delta)
}

fn first_str_in(objs: &[Option<&Map<String, Value>>], keys: &[&str]) -> Option<String> {
    objs.iter()
        .flatten()
        .find_map(|obj| extract_str_any(obj, keys))
}

fn first_timestamp_ms(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| obj.get(*key).and_then(parse_timestamp_ms))
}

fn parse_antigravity_descriptor(
    value: &Value,
    path: &Path,
    parent_subagent_id: Option<SubagentId>,
) -> Option<SubagentDelta> {
    let obj = value.as_object()?;
    let spec = SPEC_CONTAINER_KEYS
        .iter()
        .find_map(|key| obj.get(*key).and_then(Value::as_object));
    let result = obj.get("result").and_then(Value::as_object);
    let obj_spec = [Some(obj), spec];
    let all = [Some(obj), result, spec];

    let id = first_str_in(
        &[Some(obj), result],
        &["conversationId", "conversation_id", "subagentId", "id"],
    )
    .or_else(|| path.file_stem()?.to_str().map(str::to_string))?;

    let label = first_str_in(&obj_spec, &["role", "Role", "label", "name", "title"]);
    let agent_type = first_str_in(
        &obj_spec,
        &["typeName", "TypeName", "agentType", "agent_type"],
    );
    let model = first_str_in(&obj_spec, &["model", "Model"])
        .filter(|val| !val.eq_ignore_ascii_case("inherit"));
    let prompt = first_str_in(&obj_spec, &["prompt", "Prompt", "brief"]);

    let running = all
        .iter()
        .flatten()
        .find_map(|m| m.get("running").and_then(Value::as_bool));

    let status = first_str_in(&all, &["status", "state"])
        .map(|raw| SubagentStatus::parse(&raw))
        .or_else(|| {
            running.map(|is_running| {
                if is_running {
                    SubagentStatus::Running
                } else {
                    SubagentStatus::Completed
                }
            })
        });
    let is_terminal = status.is_some_and(SubagentStatus::is_terminal);

    let started_at_ms =
        first_timestamp_ms(obj, &["startedAt", "started_at", "createdAt", "created_at"]);

    let settled_at_ms = first_timestamp_ms(
        obj,
        &["settledAt", "settled_at", "completedAt", "updatedAt"],
    )
    .or_else(|| is_terminal.then(now_ms));

    let error = extract_str_any(obj, &["error", "errorMessage"])
        .map(|val| truncate_chars_plain(&val, MAX_PREVIEW_CHARS));
    let last_message = extract_str_any(obj, &["lastMessage", "summary", "finalMessage"])
        .map(|val| truncate_chars_plain(&val, MAX_PREVIEW_CHARS));

    Some(
        SubagentDelta::new(id)
            .with_parent(parent_subagent_id)
            .with_label(label)
            .with_agent_type(agent_type)
            .with_model(model)
            .with_opt_status(status)
            .with_started_at(started_at_ms)
            .with_settled_at(settled_at_ms)
            .with_tokens(obj.get("tokens").and_then(Value::as_u64))
            .with_operation(FieldUpdate::clear_if(is_terminal))
            .with_last_message(last_message)
            .with_error(error)
            .with_can_stop(false)
            .with_has_transcript(true)
            .with_initial_prompt(prompt),
    )
}

fn enrich_delta_from_subagent_log(roots: &[PathBuf], subagent_id: &str, delta: &mut SubagentDelta) {
    let Some(log_path) = find_antigravity_brain_log(roots, subagent_id, false) else {
        return;
    };

    if delta.started_at_ms.is_none() {
        let _ = for_each_jsonl_line(&log_path, None, |line, _| {
            if let Some(rec) = parse_jsonl_bytes(line) {
                delta.started_at_ms = extract_ag_timestamp_ms(&rec);
            }
            false
        });
    }

    let mut decode_state = AgDecodeState::default();
    let mut records = Vec::new();
    let mut last_model: Option<String> = None;
    let mut max_tokens: Option<u64> = None;
    let mut last_text: Option<String> = None;
    let mut last_send_msg: Option<String> = None;
    let mut last_ts: Option<u64> = None;
    let mut tail_state = PlannerTailState::Reset;

    let _ = for_each_jsonl_tail_line(&log_path, LOG_TAIL_ENRICH_BYTES, |raw_line| {
        let Some(rec) = parse_jsonl_bytes(raw_line) else {
            return true;
        };

        records.clear();

        decode_antigravity_record(
            &rec,
            AgLogMode::Subagent,
            DecodeDetail::SummaryOnly,
            &mut decode_state,
            &mut records,
        );

        for item in &records {
            match item {
                LogRecord::Timestamp(ts) => last_ts = Some(*ts),
                LogRecord::AssistantMessage { text, .. } if !text.is_empty() => {
                    last_text = Some(text.clone());
                }
                LogRecord::Meta(meta) => {
                    if let Some(model) = &meta.model {
                        last_model = Some(model.clone());
                    }
                    if let Some(tokens) = meta.tokens {
                        max_tokens = Some(max_tokens.map_or(tokens, |prev| prev.max(tokens)));
                    }
                    if let Some(msg) = &meta.last_send_message {
                        last_send_msg = Some(msg.clone());
                    }
                    if let Some(state) = meta.planner_tail {
                        tail_state = state;
                    }
                }
                _ => {}
            }
        }

        true
    });

    if delta.model.is_none() {
        delta.model = last_model;
    }
    if let Some(tokens) = max_tokens {
        delta.tokens = Some(delta.tokens.map_or(tokens, |prev| prev.max(tokens)));
    }

    if delta.last_message.is_none() {
        delta.last_message = last_text
            .or(last_send_msg)
            .map(|text| truncate_chars_plain(text.trim(), MAX_PREVIEW_CHARS));
    }

    if matches!(delta.status, Some(SubagentStatus::Idle) | None) {
        match tail_state {
            PlannerTailState::Running => delta.status = Some(SubagentStatus::Running),
            PlannerTailState::DoneWithoutTools => delta.status = Some(SubagentStatus::Completed),
            PlannerTailState::Reset => {}
        }
    }

    if delta.status.is_some_and(SubagentStatus::is_terminal) && delta.settled_at_ms.is_none() {
        delta.settled_at_ms = last_ts;
        delta.current_operation = FieldUpdate::Clear;
    }
}

fn is_antigravity_subagent_tool(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "invoke_subagent" | "swarm" | "manage_subagents" | "send_message"
    ) || lower.ends_with(":invoke_subagent")
        || lower.ends_with(":swarm")
}

fn content_entry_text(entry: &Value) -> Option<&str> {
    entry.get("text").and_then(Value::as_str).or_else(|| {
        entry
            .get("content")
            .and_then(|inner| inner.get("text"))
            .and_then(Value::as_str)
    })
}

fn extract_tool_payload_text(
    raw_output: Option<&Value>,
    content: Option<&Value>,
) -> Option<String> {
    if let Some(obj) = raw_output.and_then(Value::as_object)
        && let Some(msg) = extract_str_any(obj, &["error", "message", "shortError", "detail"])
    {
        return Some(truncate_chars_plain(&msg, MAX_PREVIEW_CHARS));
    }

    if let Some(text) = raw_output
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(truncate_chars_plain(text, MAX_PREVIEW_CHARS));
    }

    content
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries.iter().find_map(|entry| {
                content_entry_text(entry)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        })
        .map(|text| truncate_chars_plain(text, MAX_PREVIEW_CHARS))
}

fn extract_conversation_id_from_tool_payload(
    raw_output: Option<&Value>,
    content: Option<&Value>,
) -> Option<String> {
    if let Some(obj) = raw_output.and_then(Value::as_object)
        && let Some(id) = extract_str_any(obj, CONVERSATION_ID_KEYS)
    {
        return Some(id);
    }
    if let Some(text) = raw_output.and_then(Value::as_str)
        && let Some(id) = scan_conversation_id_in_text(text)
    {
        return Some(id);
    }

    content
        .and_then(Value::as_array)?
        .iter()
        .find_map(|entry| scan_conversation_id_in_text(content_entry_text(entry)?))
}

fn scan_conversation_id_in_text(text: &str) -> Option<String> {
    if let Ok(parsed) = serde_json::from_str::<Value>(text)
        && let Some(obj) = parsed.as_object()
        && let Some(id) = extract_str_any(obj, CONVERSATION_ID_KEYS)
    {
        return Some(id);
    }

    for marker in ["\"conversationId\"", "conversationId:", "conversation_id:"] {
        if let Some(idx) = text.find(marker) {
            let trimmed = text[idx + marker.len()..].trim_start_matches([':', ' ', '"', '\'']);
            let token: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();

            if !token.is_empty() && token.len() <= 128 {
                return Some(token);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::slice;

    use nmd_agent_core::agent_client::TranscriptEvent;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn antigravity_parses_real_subagent_descriptor_and_planner_generic_jsonl() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();

        let parent_sub_dir = root
            .join("brain")
            .join("parent-real-1")
            .join(".system_generated")
            .join("subagents");
        fs::create_dir_all(&parent_sub_dir).expect("create subagents dir");

        fs::write(
            parent_sub_dir.join("child-real-1.json"),
            serde_json::to_string(&json!({
                "conversationId": "child-real-1",
                "subagentDescriptor": {
                    "typeName": "research",
                    "role": "Terminal Remote Usage Auditor"
                },
                "state": "SUBAGENT_STATE_ALIVE",
                "spawnStepIndex": 20,
                "workspaceUris": ["file:///C:/Projects/Demo"]
            }))
            .unwrap(),
        )
        .unwrap();

        let child_logs = root
            .join("brain")
            .join("child-real-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&child_logs).expect("create child logs dir");

        let jsonl = [
            json!({
                "step_index": 0,
                "source": "SYSTEM",
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "created_at": "2026-12-08T02:40:26Z",
                "content": "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-08T02:40:26Z content=Compare v2 vs v3 terminal code.\n</SYSTEM_MESSAGE>"
            })
            .to_string(),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-08T02:40:27Z",
                "model": "gemini-4-neon-high",
                "input_tokens": 5000,
                "cache_read_tokens": 0,
                "output_tokens": 300,
                "thinking": "Mapping v2 and v3 files.",
                "tool_calls": [{
                    "name": "run_command",
                    "args": { "CommandLine": "\"git ls-tree origin/v2\"" }
                }]
            })
            .to_string(),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-08T02:40:33Z",
                "content": "Command exited with code 0."
            })
            .to_string(),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-08T02:44:29Z",
                "model": "gemini-4-neon-high",
                "input_tokens": 6565,
                "cache_read_tokens": 179848,
                "output_tokens": 24,
                "content": "Audit complete and detailed report sent to the caller agent."
            })
            .to_string(),
        ]
        .join("\n");
        fs::write(child_logs.join("transcript.jsonl"), jsonl).unwrap();

        let ids = discover_antigravity_brain_subagent_ids(slice::from_ref(&root), "parent-real-1");
        assert!(ids.contains("child-real-1"));

        let discovered =
            discover_antigravity_brain_subagents(slice::from_ref(&root), "parent-real-1");

        assert_eq!(discovered.len(), 1);
        assert_eq!(
            discovered[0].label.as_deref(),
            Some("Terminal Remote Usage Auditor")
        );
        assert_eq!(discovered[0].agent_type.as_deref(), Some("research"));
        assert_eq!(discovered[0].status, Some(SubagentStatus::Completed));
        assert_eq!(discovered[0].model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(discovered[0].tokens, Some(6565 + 179848 + 24));
        assert_eq!(
            discovered[0].last_message.as_deref(),
            Some("Audit complete and detailed report sent to the caller agent.")
        );
        assert!(discovered[0].started_at_ms.is_some());
        assert!(discovered[0].settled_at_ms.is_some());

        let history = load_antigravity_subagent_history(
            slice::from_ref(&root),
            "parent-real-1",
            &SubagentId::from("child-real-1"),
        )
        .expect("loaded real history");

        assert_eq!(history.events.len(), 5);
        assert!(matches!(
            &history.events[0],
            TranscriptEvent::UserMessage { text, .. } if text == "Compare v2 vs v3 terminal code."
        ));
        assert!(matches!(
            &history.events[1],
            TranscriptEvent::ThoughtTextDelta(t) if t == "Mapping v2 and v3 files."
        ));
        assert!(matches!(
            &history.events[2],
            TranscriptEvent::ToolCallStarted { name, .. } if name == "run_command"
        ));
        assert!(matches!(
            &history.events[3],
            TranscriptEvent::ToolCallUpdated(update)
                if update.output_text.as_deref() == Some("Command exited with code 0.")
        ));
        assert!(matches!(
            &history.events[4],
            TranscriptEvent::AssistantTextDelta(text)
                if text == "Audit complete and detailed report sent to the caller agent."
        ));
    }

    #[test]
    fn antigravity_subagent_observer_suppresses_spawn_tools_and_preserves_failures() {
        let mut observer = AntigravitySubagentObserver::default();

        // 1. Live `invoke_subagent` start suppresses raw ToolCall without emitting a premature card.
        let start_1 = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-1",
            "name": "invoke_subagent",
            "status": "in_progress",
            "rawInput": {
                "Role": "UI Auditor",
                "TypeName": "research",
                "Prompt": "Audit UI tests"
            }
        });
        let out_start_1 = observer.observe_session_update(start_1.as_object().unwrap());

        assert!(out_start_1.suppress_tool_call);
        assert!(out_start_1.events.is_empty());
        assert!(!out_start_1.should_scan_brain);

        // 2. Completion returns conversationId: still suppresses ToolCall and emits SubagentUpserted.
        let done_1 = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-1",
            "status": "completed",
            "rawOutput": { "conversationId": "conv-sub-1" }
        });
        let out_done_1 = observer.observe_session_update(done_1.as_object().unwrap());

        assert!(out_done_1.suppress_tool_call);
        assert!(out_done_1.should_scan_brain);
        assert_eq!(out_done_1.events.len(), 1);
        assert!(matches!(
            &out_done_1.events[0],
            ClientEvent::SubagentUpserted(delta)
                if delta.subagent_id.as_str() == "conv-sub-1"
                    && delta.label.as_deref() == Some("UI Auditor")
                    && delta.agent_type.as_deref() == Some("research")
                    && delta.status == Some(SubagentStatus::Running)
        ));

        // 3. Failed `invoke_subagent` without conversationId surfaces a failed subagent entry.
        let fail_start = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-fail",
            "name": "default_api:invoke_subagent",
            "status": "in_progress",
            "rawInput": { "Role": "Broken Auditor", "TypeName": "research" }
        });
        let out_fail_start = observer.observe_session_update(fail_start.as_object().unwrap());
        assert!(out_fail_start.suppress_tool_call);

        let fail_done = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-fail",
            "status": "failed",
            "rawOutput": { "error": "quota exceeded" }
        });
        let out_fail_done = observer.observe_session_update(fail_done.as_object().unwrap());

        assert!(out_fail_done.suppress_tool_call);
        assert_eq!(out_fail_done.events.len(), 1);
        assert!(matches!(
            &out_fail_done.events[0],
            ClientEvent::SubagentUpserted(delta)
                if delta.subagent_id.as_str() == "failed-spawn:tc-fail"
                    && delta.status == Some(SubagentStatus::Failed)
                    && delta.error.as_deref() == Some("quota exceeded")
                    && delta.has_transcript == Some(false)
        ));

        // 4. `swarm` add suppresses raw ToolCall, while `swarm` status stays visible.
        let swarm_add = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-swarm-add",
            "name": "swarm",
            "status": "in_progress",
            "rawInput": { "action": "add", "name": "worker-a" }
        });

        assert!(
            observer
                .observe_session_update(swarm_add.as_object().unwrap())
                .suppress_tool_call
        );

        let swarm_status = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-swarm-status",
            "name": "swarm",
            "status": "completed",
            "rawInput": { "action": "status" }
        });

        assert!(
            !observer
                .observe_session_update(swarm_status.as_object().unwrap())
                .suppress_tool_call
        );
    }

    #[test]
    fn antigravity_subagent_and_main_logs_decode_full_outputs_errors_and_task_settlements() {
        use nmd_protocol::chat::ToolCallStatus;

        use crate::antigravity::session_log::{
            AgDecodeState, AgLogMode, decode_antigravity_record,
        };
        use crate::shared::session_log::{DecodeDetail, LogRecord};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();

        let logs_dir = root
            .join("brain")
            .join("child-full-1")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).unwrap();

        // Compact log omits full output; `load_antigravity_subagent_history` must prefer `transcript_full.jsonl`.
        fs::write(
            logs_dir.join("transcript.jsonl"),
            json!({
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "content": "compact only"
            })
            .to_string(),
        )
        .unwrap();

        let full_jsonl = [
            json!({
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "content": "<USER_REQUEST>\nRun checks.\n</USER_REQUEST>"
            })
            .to_string(),
            json!({
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [
                    { "name": "run_command", "args": { "CommandLine": "cargo test" } },
                    { "name": "read_file", "args": { "Path": "missing.rs" } }
                ]
            })
            .to_string(),
            json!({
                "source": "MODEL",
                "type": "GENERIC",
                "status": "RUNNING",
                "content": "Tool is running as a background task with task id: child-full-1/task-9\nTask logs are available at: /tmp/.system_generated/tasks/task-9.log"
            })
            .to_string(),
            json!({
                "source": "MODEL",
                "type": "GENERIC",
                "status": "ERROR",
                "error": "file not found: missing.rs"
            })
            .to_string(),
            json!({
                "source": "SYSTEM",
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "<SYSTEM_MESSAGE>\nTask id \"child-full-1/task-9\" finished with result:\nCommand exited with code 1.\nCommand output:\nfailing assertion at line 42\n</SYSTEM_MESSAGE>"
            })
            .to_string(),
        ]
        .join("\n");
        fs::write(logs_dir.join("transcript_full.jsonl"), &full_jsonl).unwrap();

        let history = load_antigravity_subagent_history(
            slice::from_ref(&root),
            "parent-1",
            &SubagentId::from("child-full-1"),
        )
        .expect("load full subagent history");

        // Must have loaded from `transcript_full.jsonl` and matched `<SYSTEM_MESSAGE>` settlement
        // onto `run_command` instead of emitting a spurious second UserMessage.
        assert_eq!(
            history
                .events
                .iter()
                .filter(|ev| matches!(ev, TranscriptEvent::UserMessage { .. }))
                .count(),
            1
        );

        assert!(history.events.iter().any(|ev| matches!(
            ev,
            TranscriptEvent::ToolCallUpdated(update)
                if update.name.as_deref() == Some("read_file")
                    && update.status == Some(ToolCallStatus::Failed)
                    && update.output_text.as_deref() == Some("file not found: missing.rs")
        )));

        assert!(history.events.iter().any(|ev| matches!(
            ev,
            TranscriptEvent::ToolCallUpdated(update)
                if update.name.as_deref() == Some("run_command")
                    && update.status == Some(ToolCallStatus::Failed)
                    && update.exit_code == Some(1)
                    && update
                        .output_text
                        .as_deref()
                        .is_some_and(|text| text.contains("failing assertion at line 42"))
        )));

        // MainSession decoder must also pair `PLANNER_RESPONSE` tool_calls with `GENERIC` results
        // and settle background tasks via `<SYSTEM_MESSAGE>`.
        let mut main_state = AgDecodeState::default();
        let mut main_records = Vec::new();

        for line in full_jsonl.lines() {
            let val: serde_json::Value = serde_json::from_str(line).unwrap();

            decode_antigravity_record(
                &val,
                AgLogMode::MainSession,
                DecodeDetail::Full,
                &mut main_state,
                &mut main_records,
            );
        }

        assert!(main_records.iter().any(|rec| matches!(
            rec,
            LogRecord::ToolResult(res)
                if res.name.as_deref() == Some("read_file")
                    && res.status == Some(ToolCallStatus::Failed)
                    && res.output_text.as_deref() == Some("file not found: missing.rs")
        )));
        assert!(main_records.iter().any(|rec| matches!(
            rec,
            LogRecord::ToolResult(res)
                if res.name.as_deref() == Some("run_command")
                    && res.status == Some(ToolCallStatus::Failed)
                    && res.exit_code == Some(1)
                    && res
                        .output_text
                        .as_deref()
                        .is_some_and(|text| text.contains("failing assertion at line 42"))
        )));
    }
}
