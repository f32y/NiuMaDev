use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use nmd_protocol::chat::{SubagentStatus, ToolCallStatus};
use nmd_protocol::id::{SubagentId, ToolCallId};
use serde_json::{Map, Value};

use crate::active_chat::now_ms;
use crate::agent_client::{
    ClientEvent, LoadedSubagentHistory, SubagentDelta, ToolCallUpdateData, TranscriptEvent,
    normalize_chat_title,
};
use crate::external_sessions::jsonl::{for_each_jsonl_line, parse_jsonl_bytes};
use crate::external_sessions::paths::{
    default_home_dir, extract_tool_input_text, extract_tool_locations, infer_tool_kind_and_title,
    parse_timestamp_ms,
};

const MAX_DESCRIPTOR_BYTES: u64 = 256 * 1024;
const MAX_DISCOVERED_SUBAGENTS: usize = 128;
const MAX_DISCOVERY_DEPTH: usize = 4;
const MAX_SUBAGENT_LOG_LINES: usize = 5_000;
const MAX_PREVIEW_CHARS: usize = 4_000;
const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;
const LOG_TAIL_ENRICH_BYTES: u64 = 64 * 1024;

/// Returns candidate Antigravity data roots (both CLI and Desktop directories).
pub fn resolve_antigravity_roots(env_overrides: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let mut roots = Vec::new();

    let mut push_unique = |path: PathBuf| {
        if !roots.iter().any(|existing| existing == &path) {
            roots.push(path);
        }
    };

    for key in ["AG_HOME", "ANTIGRAVITY_HOME"] {
        if let Some(val) = env_overrides
            .get(key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            push_unique(PathBuf::from(val));
        }

        if let Ok(val) = env::var(key)
            && !val.trim().is_empty()
        {
            push_unique(PathBuf::from(val.trim()));
        }
    }

    if let Some(home) = env_overrides
        .get("HOME")
        .or_else(|| env_overrides.get("USERPROFILE"))
        .map(String::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let home_path = PathBuf::from(home);

        push_unique(home_path.join(".gemini").join("antigravity-cli"));
        push_unique(home_path.join(".gemini").join("antigravity"));
    }

    if let Some(home) = default_home_dir() {
        push_unique(home.join(".gemini").join("antigravity-cli"));
        push_unique(home.join(".gemini").join("antigravity"));
    }

    roots
}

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
        {
            let summary = entry.get("summary").unwrap_or(entry);

            if let Some(title) = extract_antigravity_non_placeholder_title(summary) {
                return Some(title);
            }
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
        .get("Title")
        .or_else(|| value.get("title"))
        .and_then(Value::as_str)?;

    let clean = normalize_chat_title(raw);

    if clean.is_empty() || clean == "New Chat" || clean == "Antigravity Session" {
        return None;
    }

    Some(clean)
}

pub fn is_valid_antigravity_id(id: &str) -> bool {
    let len = id.len();

    len > 0
        && len <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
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

pub struct ObservedAntigravityUpdate {
    pub events: Vec<ClientEvent>,
    pub should_scan_brain: bool,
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
            return ObservedAntigravityUpdate {
                events: Vec::new(),
                should_scan_brain: false,
            };
        }

        let Some(tool_call_id) = update
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return ObservedAntigravityUpdate {
                events: Vec::new(),
                should_scan_brain: false,
            };
        };

        let explicit_name = update
            .get("name")
            .or_else(|| update.get("toolName"))
            .or_else(|| {
                update
                    .get("_meta")
                    .and_then(Value::as_object)
                    .and_then(|meta| meta.get("toolName").or_else(|| meta.get("name")))
            })
            .or_else(|| update.get("title"))
            .and_then(Value::as_str);

        let tool_name = explicit_name
            .map(str::to_string)
            .or_else(|| {
                self.tools_by_id
                    .get(tool_call_id)
                    .map(|t| t.tool_name.clone())
            })
            .unwrap_or_default();

        if !is_antigravity_subagent_tool(&tool_name) {
            return ObservedAntigravityUpdate {
                events: Vec::new(),
                should_scan_brain: false,
            };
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

            if let Some(ids) = input
                .get("ConversationIds")
                .or_else(|| input.get("conversationIds"))
                .or_else(|| input.get("conversation_ids"))
                .and_then(Value::as_array)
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
                events.push(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id: SubagentId::from(id.clone()),
                    status: Some(SubagentStatus::Stopped),
                    settled_at_ms: Some(now),
                    current_operation: Some(None),
                    can_stop: Some(false),
                    ..SubagentDelta::default()
                }));
            }

            return ObservedAntigravityUpdate {
                events,
                should_scan_brain: true,
            };
        }

        let is_spawn_tool = bare_tool == "invoke_subagent"
            || (bare_tool == "swarm"
                && matches!(tracked_snapshot.action.as_deref(), None | Some("add")));

        if is_spawn_tool
            && let Some(conv_id) = extract_conversation_id_from_tool_payload(
                update.get("rawOutput"),
                update.get("content"),
            )
            && is_valid_antigravity_id(&conv_id)
        {
            let now = now_ms();

            let label = tracked_snapshot
                .role
                .clone()
                .or_else(|| tracked_snapshot.agent_type.clone());

            let status = match status_str {
                "failed" => Some(SubagentStatus::Failed),
                "cancelled" => Some(SubagentStatus::Stopped),
                _ => Some(SubagentStatus::Running),
            };

            events.push(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id: SubagentId::from(conv_id),
                parent_subagent_id: None,
                label,
                agent_type: tracked_snapshot.agent_type,
                model: tracked_snapshot.model,
                status,
                started_at_ms: Some(now),
                can_stop: Some(false),
                has_transcript: Some(true),
                initial_prompt: tracked_snapshot.prompt,
                ..SubagentDelta::default()
            }));
        }

        ObservedAntigravityUpdate {
            events,
            should_scan_brain: is_settled,
        }
    }
}

/// Fast scan returning pre-existing subagent IDs under `<ag_root>/brain/<parentId>/.system_generated/subagents/`.
pub fn discover_antigravity_brain_subagent_ids(
    roots: &[PathBuf],
    parent_session_id: &str,
) -> HashSet<String> {
    if !is_valid_antigravity_id(parent_session_id) {
        return HashSet::new();
    }

    let mut ids = HashSet::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();

    visited.insert(parent_session_id.to_string());
    queue.push_back((parent_session_id.to_string(), 0));

    while let Some((current_parent, depth)) = queue.pop_front() {
        if depth >= MAX_DISCOVERY_DEPTH || ids.len() >= MAX_DISCOVERED_SUBAGENTS {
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
                if ids.len() >= MAX_DISCOVERED_SUBAGENTS {
                    break;
                }

                let path = entry.path();

                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }

                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };

                if !is_valid_antigravity_id(stem) || !visited.insert(stem.to_string()) {
                    continue;
                }

                ids.insert(stem.to_string());
                queue.push_back((stem.to_string(), depth + 1));
            }
        }
    }

    ids
}

/// Scans `<ag_root>/brain/<parentId>/.system_generated/subagents/*.json` breadth-first
/// (bounded by depth 4 and 128 subagents) and converts descriptors into `SubagentDelta`s.
pub fn discover_antigravity_brain_subagents(
    roots: &[PathBuf],
    parent_session_id: &str,
) -> Vec<SubagentDelta> {
    if !is_valid_antigravity_id(parent_session_id) {
        return Vec::new();
    }

    let mut deltas = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, Option<SubagentId>, usize)> = VecDeque::new();

    visited.insert(parent_session_id.to_string());
    queue.push_back((parent_session_id.to_string(), None, 0));

    while let Some((current_parent, parent_subagent_id, depth)) = queue.pop_front() {
        if depth >= MAX_DISCOVERY_DEPTH || deltas.len() >= MAX_DISCOVERED_SUBAGENTS {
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
                if deltas.len() >= MAX_DISCOVERED_SUBAGENTS {
                    break;
                }

                let path = entry.path();

                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }

                let Ok(meta) = entry.metadata() else {
                    continue;
                };

                if !meta.is_file() || meta.len() > MAX_DESCRIPTOR_BYTES {
                    continue;
                }

                let Ok(raw) = fs::read_to_string(&path) else {
                    continue;
                };

                let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };

                let Some(mut delta) =
                    parse_antigravity_descriptor(&parsed, &path, parent_subagent_id.clone())
                else {
                    continue;
                };

                let child_id = delta.subagent_id.as_str().to_string();

                if !is_valid_antigravity_id(&child_id) || !visited.insert(child_id.clone()) {
                    continue;
                }

                enrich_delta_from_subagent_log(roots, &child_id, &mut delta);

                queue.push_back((child_id, Some(delta.subagent_id.clone()), depth + 1));
                deltas.push(delta);
            }
        }
    }

    deltas
}

/// Loads an Antigravity subagent's transcript from
/// `<ag_root>/brain/<subagentId>/.system_generated/logs/transcript.jsonl`
/// (with fallback to `transcript_full.jsonl`) and merges descriptor metadata.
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
    let log_path = find_antigravity_subagent_log(roots, sid);

    let mut events = Vec::new();
    let mut pending_fifo_tools: VecDeque<(String, String)> = VecDeque::new();
    let mut tool_names_by_id: HashMap<String, String> = HashMap::new();
    let mut observed_model: Option<String> = None;
    let mut total_tokens: Option<u64> = None;
    let mut last_assistant_text: Option<String> = None;
    let mut last_send_message: Option<String> = None;
    let mut line_count: usize = 0;
    let mut synthetic_tool_seq: u64 = 0;

    if let Some(ref path) = log_path {
        let _ = for_each_jsonl_line(path, None, |line, _| {
            if line_count >= MAX_SUBAGENT_LOG_LINES {
                return false;
            }

            line_count += 1;

            let Some(record) = parse_jsonl_bytes(line) else {
                return true;
            };

            let created_at_ms = record
                .get("created_at")
                .or_else(|| record.get("createdAt"))
                .or_else(|| record.get("timestamp"))
                .and_then(parse_timestamp_ms);

            if let Some(model) = record
                .get("model")
                .or_else(|| record.get("metadata").and_then(|m| m.get("model")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty() && !val.eq_ignore_ascii_case("inherit"))
            {
                observed_model = Some(model.to_string());
            }

            if let Some(tokens) = extract_ag_tokens(&record) {
                total_tokens = Some(total_tokens.map_or(tokens, |prev| prev.max(tokens)));
            }

            let record_type = record.get("type").and_then(Value::as_str).unwrap_or("");

            let source = record
                .get("source")
                .or_else(|| record.get("role"))
                .or_else(|| record.get("author"))
                .and_then(Value::as_str)
                .unwrap_or("");

            let is_tool_result = matches!(record_type, "GENERIC" | "TOOL_RESULT")
                || matches!(source, "GENERIC" | "TOOL" | "tool");

            let is_user_or_system = matches!(record_type, "USER_INPUT" | "SYSTEM_MESSAGE")
                || matches!(source, "USER_EXPLICIT" | "USER" | "user" | "SYSTEM");

            let is_model_turn = record_type == "PLANNER_RESPONSE"
                || (!is_tool_result
                    && !is_user_or_system
                    && matches!(source, "MODEL" | "ASSISTANT" | "model" | "assistant"));

            if is_tool_result {
                let explicit_id = record
                    .get("tool_call_id")
                    .or_else(|| record.get("toolCallId"))
                    .or_else(|| record.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| tool_names_by_id.contains_key(*id))
                    .map(str::to_string);

                let paired = if let Some(id) = explicit_id {
                    let name = tool_names_by_id
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| "tool".to_string());

                    pending_fifo_tools.retain(|(pending_id, _)| pending_id != &id);

                    Some((id, name))
                } else {
                    pending_fifo_tools.pop_front()
                };

                if let Some((call_id, name)) = paired {
                    let output_text = extract_ag_generic_output(&record)
                        .map(|val| truncate_chars(&val, MAX_TOOL_OUTPUT_CHARS));

                    let is_error = record
                        .get("is_error")
                        .or_else(|| record.get("isError"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    events.push(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from(call_id),
                        name: Some(name),
                        title: None,
                        tool_kind: None,
                        status: Some(if is_error {
                            ToolCallStatus::Failed
                        } else {
                            ToolCallStatus::Completed
                        }),
                        locations: Vec::new(),
                        diffs: Vec::new(),
                        images: Vec::new(),
                        input_text: None,
                        output_text,
                        exit_code: None,
                    }));
                }
            } else if is_user_or_system {
                if let Some(text) = extract_ag_user_text(&record) {
                    events.push(TranscriptEvent::UserMessage {
                        text,
                        images: Vec::new(),
                        created_at_ms,
                    });
                }
            } else if is_model_turn {
                if let Some(thought) = extract_ag_thought(&record) {
                    events.push(TranscriptEvent::ThoughtTextDelta(thought));
                }

                if let Some(calls) = record
                    .get("tool_calls")
                    .or_else(|| record.get("toolCalls"))
                    .and_then(Value::as_array)
                {
                    for call in calls {
                        let Some(name) = call.get("name").and_then(Value::as_str) else {
                            continue;
                        };

                        let normalized_args = call
                            .get("args")
                            .or_else(|| call.get("arguments"))
                            .map(normalize_ag_tool_args);

                        let args_ref = normalized_args.as_ref();

                        if name == "send_message"
                            && let Some(msg) = args_ref.and_then(Value::as_object).and_then(|obj| {
                                extract_str_any(obj, &["Message", "message", "content"])
                            })
                        {
                            last_send_message = Some(msg);
                        }

                        let call_id = call
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                synthetic_tool_seq += 1;

                                format!("ag-sub-tool-{synthetic_tool_seq}")
                            });

                        let (tool_kind, title) = infer_tool_kind_and_title(name, args_ref);
                        let locations = extract_tool_locations(args_ref);

                        tool_names_by_id.insert(call_id.clone(), name.to_string());
                        pending_fifo_tools.push_back((call_id.clone(), name.to_string()));

                        events.push(TranscriptEvent::ToolCallStarted {
                            tool_call_id: ToolCallId::from(call_id),
                            name: name.to_string(),
                            title,
                            tool_kind,
                            status: ToolCallStatus::InProgress,
                            locations,
                            input_text: extract_tool_input_text(name, args_ref),
                        });
                    }
                }

                if let Some(text) = extract_ag_model_text(&record) {
                    last_assistant_text = Some(text.clone());

                    events.push(TranscriptEvent::AssistantTextDelta(text));
                }
            }

            true
        });
    }

    if events.is_empty() && descriptor.is_none() {
        return None;
    }

    let mut summary_patch = descriptor.unwrap_or_else(|| SubagentDelta::new(subagent_id.clone()));

    summary_patch.subagent_id = subagent_id.clone();
    summary_patch.has_transcript = Some(true);

    if summary_patch.model.is_none() {
        summary_patch.model = observed_model;
    }

    if let Some(tokens) = total_tokens {
        summary_patch.tokens = Some(summary_patch.tokens.map_or(tokens, |prev| prev.max(tokens)));
    }

    if summary_patch.last_message.is_none() {
        summary_patch.last_message = last_assistant_text
            .or(last_send_message)
            .map(|text| truncate_chars(text.trim(), MAX_PREVIEW_CHARS));
    }

    let is_terminal = summary_patch
        .status
        .is_some_and(SubagentStatus::is_terminal);

    Some(LoadedSubagentHistory {
        events,
        summary_patch: Some(summary_patch),
        refresh_on_reopen: !is_terminal,
    })
}

fn find_antigravity_subagent_log(roots: &[PathBuf], subagent_id: &str) -> Option<PathBuf> {
    for root in roots {
        let logs_dir = root
            .join("brain")
            .join(subagent_id)
            .join(".system_generated")
            .join("logs");

        let compact = logs_dir.join("transcript.jsonl");

        if compact.is_file() {
            return Some(compact);
        }

        let full = logs_dir.join("transcript_full.jsonl");

        if full.is_file() {
            return Some(full);
        }
    }

    None
}

fn find_antigravity_descriptor(
    roots: &[PathBuf],
    parent_session_id: &str,
    subagent_id: &str,
) -> Option<SubagentDelta> {
    if is_valid_antigravity_id(parent_session_id) {
        let discovered = discover_antigravity_brain_subagents(roots, parent_session_id);

        if let Some(found) = discovered
            .into_iter()
            .find(|delta| delta.subagent_id.as_str() == subagent_id)
        {
            return Some(found);
        }
    }

    None
}

fn parse_antigravity_descriptor(
    value: &Value,
    path: &Path,
    parent_subagent_id: Option<SubagentId>,
) -> Option<SubagentDelta> {
    let obj = value.as_object()?;

    let spec = obj
        .get("subagentDescriptor")
        .or_else(|| obj.get("descriptor"))
        .or_else(|| obj.get("spec"))
        .and_then(Value::as_object);

    let result = obj.get("result").and_then(Value::as_object);

    let id = extract_str_any(
        obj,
        &["conversationId", "conversation_id", "subagentId", "id"],
    )
    .or_else(|| {
        result.and_then(|res| extract_str_any(res, &["conversationId", "conversation_id", "id"]))
    })
    .or_else(|| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_string)
    })?;

    let label = extract_str_any(obj, &["role", "Role", "label", "name", "title"])
        .or_else(|| spec.and_then(|s| extract_str_any(s, &["role", "Role", "label", "name"])));

    let agent_type = extract_str_any(obj, &["typeName", "TypeName", "agentType", "agent_type"])
        .or_else(|| spec.and_then(|s| extract_str_any(s, &["typeName", "TypeName", "agentType"])));

    let model = extract_str_any(obj, &["model", "Model"])
        .or_else(|| spec.and_then(|s| extract_str_any(s, &["model", "Model"])))
        .filter(|val| !val.eq_ignore_ascii_case("inherit"));

    let prompt = extract_str_any(obj, &["prompt", "Prompt", "brief"])
        .or_else(|| spec.and_then(|s| extract_str_any(s, &["prompt", "Prompt", "brief"])));

    let running = obj
        .get("running")
        .and_then(Value::as_bool)
        .or_else(|| result.and_then(|r| r.get("running").and_then(Value::as_bool)))
        .or_else(|| spec.and_then(|s| s.get("running").and_then(Value::as_bool)));

    let status = extract_str_any(obj, &["status", "state"])
        .or_else(|| result.and_then(|r| extract_str_any(r, &["status", "state"])))
        .or_else(|| spec.and_then(|s| extract_str_any(s, &["status", "state"])))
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

    let started_at_ms = obj
        .get("startedAt")
        .or_else(|| obj.get("started_at"))
        .or_else(|| obj.get("createdAt"))
        .or_else(|| obj.get("created_at"))
        .and_then(parse_timestamp_ms);

    let settled_at_ms = obj
        .get("settledAt")
        .or_else(|| obj.get("settled_at"))
        .or_else(|| obj.get("completedAt"))
        .or_else(|| obj.get("updatedAt"))
        .and_then(parse_timestamp_ms)
        .or_else(|| is_terminal.then(now_ms));

    let error = extract_str_any(obj, &["error", "errorMessage"])
        .map(|val| truncate_chars(&val, MAX_PREVIEW_CHARS));

    let last_message = extract_str_any(obj, &["lastMessage", "summary", "finalMessage"])
        .map(|val| truncate_chars(&val, MAX_PREVIEW_CHARS));

    Some(SubagentDelta {
        subagent_id: SubagentId::from(id),
        parent_subagent_id,
        label,
        agent_type,
        model,
        status,
        started_at_ms,
        settled_at_ms,
        tokens: obj.get("tokens").and_then(Value::as_u64),
        current_operation: is_terminal.then_some(None),
        last_message,
        error,
        can_stop: Some(false),
        has_transcript: Some(true),
        initial_prompt: prompt,
        ..SubagentDelta::default()
    })
}

fn enrich_delta_from_subagent_log(roots: &[PathBuf], subagent_id: &str, delta: &mut SubagentDelta) {
    let Some(log_path) = find_antigravity_subagent_log(roots, subagent_id) else {
        return;
    };

    let Ok(mut file) = File::open(&log_path) else {
        return;
    };

    let Ok(meta) = file.metadata() else {
        return;
    };

    let file_len = meta.len();

    if file_len == 0 {
        return;
    }

    if delta.started_at_ms.is_none() {
        let mut reader = BufReader::new(&file);
        let mut first_line = String::new();

        if reader.read_line(&mut first_line).is_ok()
            && let Some(rec) = parse_jsonl_bytes(first_line.as_bytes())
        {
            delta.started_at_ms = rec
                .get("created_at")
                .or_else(|| rec.get("createdAt"))
                .or_else(|| rec.get("timestamp"))
                .and_then(parse_timestamp_ms);
        }
    }

    let seek_pos = file_len.saturating_sub(LOG_TAIL_ENRICH_BYTES);

    if file.seek(SeekFrom::Start(seek_pos)).is_err() {
        return;
    }

    let mut tail_buf = Vec::new();

    if file.read_to_end(&mut tail_buf).is_err() {
        return;
    }

    let tail_slice = if seek_pos > 0 {
        match tail_buf.iter().position(|&b| b == b'\n') {
            Some(nl) => &tail_buf[nl + 1..],
            None => &tail_buf[..],
        }
    } else {
        &tail_buf[..]
    };

    let mut last_model: Option<String> = None;
    let mut max_tokens: Option<u64> = None;
    let mut last_text: Option<String> = None;
    let mut last_send_msg: Option<String> = None;
    let mut last_ts: Option<u64> = None;
    let mut last_planner_done_without_tools = false;
    let mut last_record_running = false;

    for raw_line in tail_slice.split(|&b| b == b'\n') {
        if raw_line.is_empty() {
            continue;
        }

        let Some(rec) = parse_jsonl_bytes(raw_line) else {
            continue;
        };

        if let Some(ts) = rec
            .get("created_at")
            .or_else(|| rec.get("createdAt"))
            .or_else(|| rec.get("timestamp"))
            .and_then(parse_timestamp_ms)
        {
            last_ts = Some(ts);
        }

        if let Some(model) = rec
            .get("model")
            .or_else(|| rec.get("metadata").and_then(|m| m.get("model")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty() && !val.eq_ignore_ascii_case("inherit"))
        {
            last_model = Some(model.to_string());
        }

        if let Some(tokens) = extract_ag_tokens(&rec) {
            max_tokens = Some(max_tokens.map_or(tokens, |prev| prev.max(tokens)));
        }

        let record_type = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let source = rec.get("source").and_then(Value::as_str).unwrap_or("");
        let rec_status = rec.get("status").and_then(Value::as_str).unwrap_or("");

        let is_tool_result =
            matches!(record_type, "GENERIC" | "TOOL_RESULT") || source == "GENERIC";

        if !is_tool_result && (record_type == "PLANNER_RESPONSE" || source == "MODEL") {
            let tool_calls = rec
                .get("tool_calls")
                .or_else(|| rec.get("toolCalls"))
                .and_then(Value::as_array);

            let has_tools = tool_calls.is_some_and(|calls| !calls.is_empty());

            if let Some(calls) = tool_calls {
                for call in calls {
                    if call.get("name").and_then(Value::as_str) == Some("send_message")
                        && let Some(args) = call
                            .get("args")
                            .or_else(|| call.get("arguments"))
                            .map(normalize_ag_tool_args)
                        && let Some(msg) = args.as_object().and_then(|obj| {
                            extract_str_any(obj, &["Message", "message", "content"])
                        })
                    {
                        last_send_msg = Some(msg);
                    }
                }
            }

            if let Some(text) = extract_ag_model_text(&rec) {
                last_text = Some(text);
            }

            last_record_running = matches!(rec_status, "RUNNING" | "IN_PROGRESS" | "PENDING");

            last_planner_done_without_tools =
                !has_tools && matches!(rec_status, "DONE" | "COMPLETED" | "");
        } else if is_tool_result {
            last_planner_done_without_tools = false;
            last_record_running = false;
        }
    }

    if delta.model.is_none() {
        delta.model = last_model;
    }

    if let Some(tokens) = max_tokens {
        delta.tokens = Some(delta.tokens.map_or(tokens, |prev| prev.max(tokens)));
    }

    if delta.last_message.is_none() {
        delta.last_message = last_text
            .or(last_send_msg)
            .map(|text| truncate_chars(text.trim(), MAX_PREVIEW_CHARS));
    }

    if matches!(delta.status, Some(SubagentStatus::Idle) | None) {
        if last_record_running {
            delta.status = Some(SubagentStatus::Running);
        } else if last_planner_done_without_tools {
            delta.status = Some(SubagentStatus::Completed);
        }
    }

    if delta.status.is_some_and(SubagentStatus::is_terminal) && delta.settled_at_ms.is_none() {
        delta.settled_at_ms = last_ts;
        delta.current_operation = Some(None);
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

fn extract_conversation_id_from_tool_payload(
    raw_output: Option<&Value>,
    content: Option<&Value>,
) -> Option<String> {
    if let Some(obj) = raw_output.and_then(Value::as_object)
        && let Some(id) = extract_str_any(obj, &["conversationId", "conversation_id", "subagentId"])
    {
        return Some(id);
    }

    if let Some(text) = raw_output.and_then(Value::as_str)
        && let Some(id) = scan_conversation_id_in_text(text)
    {
        return Some(id);
    }

    if let Some(entries) = content.and_then(Value::as_array) {
        for entry in entries {
            let text = entry.get("text").and_then(Value::as_str).or_else(|| {
                entry
                    .get("content")
                    .and_then(|inner| inner.get("text"))
                    .and_then(Value::as_str)
            });

            if let Some(text) = text
                && let Some(id) = scan_conversation_id_in_text(text)
            {
                return Some(id);
            }
        }
    }

    None
}

fn scan_conversation_id_in_text(text: &str) -> Option<String> {
    if let Ok(parsed) = serde_json::from_str::<Value>(text)
        && let Some(obj) = parsed.as_object()
        && let Some(id) = extract_str_any(obj, &["conversationId", "conversation_id", "subagentId"])
    {
        return Some(id);
    }

    for marker in ["\"conversationId\"", "conversationId:", "conversation_id:"] {
        if let Some(idx) = text.find(marker) {
            let rest = &text[idx + marker.len()..];
            let trimmed = rest.trim_start_matches([':', ' ', '"', '\'']);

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

fn extract_ag_user_text(record: &Value) -> Option<String> {
    let raw = record
        .get("content")
        .or_else(|| record.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())?;

    if let Some(inner) = extract_xml_tag(raw, "USER_REQUEST") {
        let clean = inner.trim();

        if !clean.is_empty() {
            return Some(clean.to_string());
        }
    }

    if let Some(inner) = extract_xml_tag(raw, "SYSTEM_MESSAGE") {
        let clean = inner.trim();

        if let Some(idx) = clean.find("content=") {
            let body = clean[idx + "content=".len()..].trim();

            if !body.is_empty() {
                return Some(body.to_string());
            }
        }

        if !clean.is_empty() {
            return Some(clean.to_string());
        }
    }

    Some(raw.to_string())
}

fn normalize_ag_tool_args(args: &Value) -> Value {
    let Some(map) = args.as_object() else {
        return args.clone();
    };

    let mut out = Map::with_capacity(map.len());

    for (key, val) in map {
        let normalized = match val.as_str() {
            Some(raw) if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 => {
                serde_json::from_str::<String>(raw)
                    .map(Value::String)
                    .unwrap_or_else(|_| val.clone())
            }
            _ => val.clone(),
        };

        out.insert(key.clone(), normalized);
    }

    Value::Object(out)
}

fn extract_ag_model_text(record: &Value) -> Option<String> {
    record
        .get("content")
        .or_else(|| record.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

fn extract_ag_thought(record: &Value) -> Option<String> {
    record
        .get("thinking")
        .or_else(|| record.get("thought"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

fn extract_ag_generic_output(record: &Value) -> Option<String> {
    if let Some(text) = record
        .get("content")
        .or_else(|| record.get("output"))
        .or_else(|| record.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        return Some(text.to_string());
    }

    record
        .get("output")
        .filter(|val| !val.is_null())
        .and_then(|val| serde_json::to_string(val).ok())
}

fn extract_ag_tokens(record: &Value) -> Option<u64> {
    if let Some(usage) = record.get("usage").and_then(Value::as_object) {
        if let Some(total) = usage
            .get("total_tokens")
            .or_else(|| usage.get("totalTokens"))
            .and_then(Value::as_u64)
            .filter(|&val| val > 0)
        {
            return Some(total);
        }

        let input = usage
            .get("input_tokens")
            .or_else(|| usage.get("prompt_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let output = usage
            .get("output_tokens")
            .or_else(|| usage.get("completion_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let sum = input.saturating_add(output);

        if sum > 0 {
            return Some(sum);
        }
    }

    let top_input = record
        .get("input_tokens")
        .or_else(|| record.get("inputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let top_cache_read = record
        .get("cache_read_tokens")
        .or_else(|| record.get("cacheReadTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let top_output = record
        .get("output_tokens")
        .or_else(|| record.get("outputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let top_sum = top_input
        .saturating_add(top_cache_read)
        .saturating_add(top_output);

    if top_sum > 0 {
        return Some(top_sum);
    }

    record
        .get("token_count")
        .or_else(|| record.get("tokenCount"))
        .and_then(Value::as_u64)
        .filter(|&val| val > 0)
}

fn extract_xml_tag<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)?;

    Some(&text[start..start + end])
}

fn extract_str_any(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(val) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(val.to_string());
        }
    }

    None
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use std::slice;

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn antigravity_discovers_nested_descriptors_and_loads_jsonl_history() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();

        let parent_sub_dir = root
            .join("brain")
            .join("parent-conv-1")
            .join(".system_generated")
            .join("subagents");

        fs::create_dir_all(&parent_sub_dir).expect("create parent subagents dir");

        fs::write(
            parent_sub_dir.join("child-conv-1.json"),
            serde_json::to_string(&json!({
                "spec": {
                    "typeName": "research",
                    "role": "Codebase Auditor",
                    "model": "gemini-3-pro",
                    "prompt": "Audit auth"
                },
                "result": {
                    "conversationId": "child-conv-1"
                },
                "running": false
            }))
            .unwrap(),
        )
        .unwrap();

        let child_sub_dir = root
            .join("brain")
            .join("child-conv-1")
            .join(".system_generated")
            .join("subagents");

        fs::create_dir_all(&child_sub_dir).expect("create grandchild subagents dir");

        fs::write(
            child_sub_dir.join("grandchild-conv-1.json"),
            serde_json::to_string(&json!({
                "conversationId": "grandchild-conv-1",
                "role": "Deep Reader",
                "status": "running"
            }))
            .unwrap(),
        )
        .unwrap();

        let child_logs = root
            .join("brain")
            .join("child-conv-1")
            .join(".system_generated")
            .join("logs");

        fs::create_dir_all(&child_logs).expect("create logs dir");

        let jsonl = [
            json!({
                "source": "USER_EXPLICIT",
                "content": "<USER_REQUEST>Audit auth</USER_REQUEST>",
                "created_at": "2026-06-01T00:00:01Z"
            })
            .to_string(),
            json!({
                "source": "MODEL",
                "model": "gemini-3-pro",
                "thinking": "Checking files",
                "tool_calls": [{ "name": "read_file", "args": { "Path": "/src/auth.rs" } }],
                "usage": { "total_tokens": 1200 }
            })
            .to_string(),
            json!({
                "source": "GENERIC",
                "content": "fn check() {}"
            })
            .to_string(),
            json!({
                "source": "MODEL",
                "content": "Auth looks solid."
            })
            .to_string(),
        ]
        .join("\n");

        fs::write(child_logs.join("transcript.jsonl"), jsonl).unwrap();

        let discovered =
            discover_antigravity_brain_subagents(slice::from_ref(&root), "parent-conv-1");

        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].subagent_id.as_str(), "child-conv-1");
        assert_eq!(discovered[0].parent_subagent_id, None);
        assert_eq!(discovered[0].label.as_deref(), Some("Codebase Auditor"));
        assert_eq!(discovered[0].status, Some(SubagentStatus::Completed));

        assert_eq!(discovered[1].subagent_id.as_str(), "grandchild-conv-1");
        assert_eq!(
            discovered[1]
                .parent_subagent_id
                .as_ref()
                .map(SubagentId::as_str),
            Some("child-conv-1")
        );
        assert_eq!(discovered[1].status, Some(SubagentStatus::Running));

        let history = load_antigravity_subagent_history(
            &[root],
            "parent-conv-1",
            &SubagentId::from("child-conv-1"),
        )
        .expect("loaded history");

        assert!(!history.refresh_on_reopen);
        assert_eq!(history.events.len(), 5);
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
            TranscriptEvent::ToolCallStarted { .. }
        ));
        assert!(matches!(
            history.events[3],
            TranscriptEvent::ToolCallUpdated(_)
        ));
        assert!(matches!(
            history.events[4],
            TranscriptEvent::AssistantTextDelta(_)
        ));
        assert_eq!(
            history
                .summary_patch
                .as_ref()
                .and_then(|p| p.last_message.as_deref()),
            Some("Auth looks solid.")
        );
        assert_eq!(
            history.summary_patch.as_ref().and_then(|p| p.tokens),
            Some(1200)
        );
    }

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
    fn antigravity_subagent_observer_handles_manage_subagents_kill_and_ignores_swarm_status() {
        let mut observer = AntigravitySubagentObserver::default();

        // `swarm(action: "status")` mentioning a conversationId must not fabricate Running state.
        let swarm_status = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-swarm-status",
            "name": "swarm",
            "status": "completed",
            "rawInput": { "action": "status" },
            "rawOutput": "{\"conversationId\": \"worker-1\", \"state\": \"waiting\"}"
        });

        let observed_swarm = observer.observe_session_update(swarm_status.as_object().unwrap());

        assert!(observed_swarm.events.is_empty());
        assert!(observed_swarm.should_scan_brain);

        // Split ACP `manage_subagents(Action: "kill")` settles killed subagent IDs to Stopped.
        let kill_start = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-sub-kill",
            "name": "manage_subagents",
            "status": "in_progress",
            "rawInput": {
                "Action": "kill",
                "ConversationIds": ["sub-conv-1"]
            }
        });

        let kill_done = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-sub-kill",
            "status": "completed",
            "rawOutput": "Subagent sub-conv-1 killed."
        });

        let start_out = observer.observe_session_update(kill_start.as_object().unwrap());

        assert!(start_out.events.is_empty());

        let done_out = observer.observe_session_update(kill_done.as_object().unwrap());

        assert_eq!(done_out.events.len(), 1);
        assert!(matches!(
            &done_out.events[0],
            ClientEvent::SubagentUpserted(delta)
                if delta.subagent_id.as_str() == "sub-conv-1"
                    && delta.status == Some(SubagentStatus::Stopped)
        ));
    }

    #[test]
    fn read_antigravity_cached_session_title_reads_metadata_and_skips_placeholders() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("antigravity-cli");

        fs::create_dir_all(root.join("cache")).expect("create cache dir");
        fs::create_dir_all(root.join("conversations")).expect("create conversations dir");

        fs::write(
            root.join("cache").join("conversation_metadata.json"),
            serde_json::to_string(&json!({
                "conversations": {
                    "conv-named": {
                        "summary": { "Title": "Fix WebSocket Reconnect\nLoop" }
                    },
                    "conv-placeholder": {
                        "summary": { "Title": "Antigravity Session" }
                    },
                    "conv-default": {
                        "summary": { "Title": "New Chat" }
                    }
                }
            }))
            .expect("serialize metadata"),
        )
        .expect("write metadata");

        fs::write(
            root.join("conversations").join("conv-meta-only.meta"),
            serde_json::to_string(&json!({ "title": "Meta Fallback Title" }))
                .expect("serialize meta"),
        )
        .expect("write meta");

        let roots = vec![root];

        assert_eq!(
            read_antigravity_cached_session_title(&roots, "conv-named").as_deref(),
            Some("Fix WebSocket Reconnect Loop")
        );
        assert_eq!(
            read_antigravity_cached_session_title(&roots, "conv-placeholder"),
            None
        );
        assert_eq!(
            read_antigravity_cached_session_title(&roots, "conv-default"),
            None
        );
        assert_eq!(
            read_antigravity_cached_session_title(&roots, "conv-meta-only").as_deref(),
            Some("Meta Fallback Title")
        );
    }
}
