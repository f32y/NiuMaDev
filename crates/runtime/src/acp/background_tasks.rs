use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, ToolCallKind, ToolCallStatus,
};
use nmd_protocol::id::{BackgroundTaskId, SubagentId, ToolCallId};
use serde_json::{Map, Value};

use crate::acp::subagent_loader::is_valid_antigravity_id;
use crate::active_chat::now_ms;
use crate::agent_client::ClientEvent;
use crate::external_sessions::jsonl::parse_jsonl_bytes;
use crate::mcp_approvals::{extract_mcp_target_from_acp_fields, parse_mcp_tool_name};

const MAX_TRACKED_BG_TOOLS: usize = 128;
const MAX_IGNORED_CALL_IDS: usize = 512;
const MAX_ANNOUNCEMENT_LINES: usize = 24;
const SESSION_LOG_TAIL_BYTES: u64 = 128 * 1024;

#[derive(Clone, Debug)]
struct TrackedAgyTool {
    tool_call_id: String,
    tool_name: String,
    task_kind: BackgroundTaskKind,
    command: Option<String>,
    cwd: Option<String>,
    label: Option<String>,
    is_daemon: bool,
    in_progress: bool,
    promoted: bool,
    task_id: Option<String>,
    log_file_name: Option<String>,
    started_at_ms: u64,
}

#[derive(Clone, Debug)]
struct TrackedManageTask {
    action: Option<String>,
    task_id: Option<String>,
}

/// Observes Antigravity ACP `session/update` notifications to detect backgrounded commands,
/// workflows, scheduled timers, in-turn handoffs, `manage_task` settlements, and completion
/// notification messages.
#[derive(Default)]
pub struct AntigravityBackgroundTaskObserver {
    tools_by_call_id: HashMap<String, TrackedAgyTool>,
    manage_tasks_by_call_id: HashMap<String, TrackedManageTask>,
    ignored_call_ids: HashSet<String>,
    known_tasks: HashMap<String, BackgroundTask>,
    active_task_ids: HashSet<String>,
}

impl AntigravityBackgroundTaskObserver {
    pub fn clear(&mut self) {
        self.tools_by_call_id.clear();
        self.manage_tasks_by_call_id.clear();
        self.ignored_call_ids.clear();
        self.known_tasks.clear();
        self.active_task_ids.clear();
    }

    pub fn has_active_awaited_tasks(&self) -> bool {
        self.known_tasks
            .values()
            .any(BackgroundTask::is_active_awaited)
    }

    /// Processes a raw ACP `session/update` payload alongside its normalized events.
    /// Returns `(before_events, after_events)` so promoted in-turn background cards precede
    /// the assistant text chunk that triggered promotion instead of splitting live text.
    pub fn observe_session_update(
        &mut self,
        update: &Map<String, Value>,
        normalized_events: &[ClientEvent],
        is_replay: bool,
    ) -> (Vec<ClientEvent>, Vec<ClientEvent>) {
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return (Vec::new(), Vec::new());
        };

        let mut before = Vec::new();
        let mut after = Vec::new();

        match kind {
            "agent_message_chunk" if !is_replay => {
                for task in self.observe_model_activity() {
                    before.push(ClientEvent::BackgroundTaskUpserted(task));
                }
            }
            "user_message_chunk" => {
                let text = extract_notification_text(update);

                if !text.is_empty() {
                    for task in self.observe_notification_text(&text) {
                        after.push(ClientEvent::BackgroundTaskUpserted(task));
                    }
                }
            }
            "notice" => {
                if let Some(message) = update
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    for task in self.observe_notification_text(message) {
                        after.push(ClientEvent::BackgroundTaskUpserted(task));
                    }
                }
            }
            "tool_call" | "tool_call_update" => {
                after.extend(self.observe_tool_update(update, normalized_events));
            }
            _ => {}
        }

        (before, after)
    }

    /// Promotes any still-running command or workflow tool call when the assistant starts
    /// replying before the tool reports completion (in-turn background handoff).
    pub fn observe_model_activity(&mut self) -> Vec<BackgroundTask> {
        let mut promoted_tasks = Vec::new();

        let candidate_ids: Vec<String> = self
            .tools_by_call_id
            .iter()
            .filter_map(|(id, tracked)| {
                let promotable = matches!(
                    tracked.task_kind,
                    BackgroundTaskKind::Command | BackgroundTaskKind::Workflow
                );

                (tracked.in_progress
                    && !tracked.promoted
                    && tracked.tool_name != "manage_task"
                    && promotable)
                    .then(|| id.clone())
            })
            .collect();

        for call_id in candidate_ids {
            let Some(tracked) = self.tools_by_call_id.get_mut(&call_id) else {
                continue;
            };

            tracked.promoted = true;
            tracked.task_id = Some(tracked.tool_call_id.clone());

            let task = BackgroundTask {
                task_id: BackgroundTaskId::from(tracked.tool_call_id.clone()),
                group_id: "default".to_string(),
                turn: 0,
                task_kind: tracked.task_kind,
                label: tracked
                    .label
                    .clone()
                    .or_else(|| tracked.command.clone())
                    .unwrap_or_else(|| "Background task".to_string()),
                command: tracked.command.clone(),
                cwd: tracked.cwd.clone(),
                status: BackgroundTaskStatus::Running,
                started_at_ms: tracked.started_at_ms,
                settled_at_ms: None,
                duration_ms: None,
                exit_code: None,
                progress: None,
                summary: None,
                error: None,
                output_preview: None,
                output_file: tracked.log_file_name.clone(),
                resource_links: None,
                parent_tool_call_id: Some(ToolCallId::from(tracked.tool_call_id.clone())),
                parent_subagent_id: None,
                can_stop: Some(false),
                has_output: Some(tracked.log_file_name.is_some()),
                is_daemon: Some(tracked.is_daemon),
            };

            self.record_task(task.clone());
            promoted_tasks.push(task);
        }

        promoted_tasks
    }

    pub fn observe_notification_text(&mut self, text: &str) -> Vec<BackgroundTask> {
        if text.is_empty() || self.known_tasks.is_empty() {
            return Vec::new();
        }

        let mut updates = Vec::new();

        let now = now_ms();

        if contains_ascii_case_insensitive(
            text,
            "all your subagents and background tasks have been stopped",
        ) && !self.active_task_ids.is_empty()
        {
            let active_ids: Vec<String> = self.active_task_ids.drain().collect();

            for task_id in active_ids {
                if let Some(updated) =
                    self.settle_known_task(&task_id, BackgroundTaskStatus::Stopped, None, now)
                {
                    updates.push(updated);
                }
            }
        }

        for (task_id, status, exit_code) in parse_task_settlement_notifications(text) {
            if !self.known_tasks.contains_key(&task_id) {
                continue;
            }

            if let Some(updated) = self.settle_known_task(&task_id, status, exit_code, now) {
                updates.push(updated);
            }
        }

        updates
    }

    fn observe_tool_update(
        &mut self,
        update: &Map<String, Value>,
        normalized_events: &[ClientEvent],
    ) -> Vec<ClientEvent> {
        let Some(tool_call_id) = update
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
        else {
            return Vec::new();
        };

        let NormalizedToolFields {
            name: norm_name,
            kind: norm_kind,
            status: norm_status,
            output: norm_output,
            exit_code: norm_exit,
        } = extract_normalized_tool_fields(normalized_events, &tool_call_id);

        let is_terminal_tool = matches!(
            norm_status,
            Some(ToolCallStatus::Completed | ToolCallStatus::Failed | ToolCallStatus::Cancelled)
        );

        let existing_name = self
            .tools_by_call_id
            .get(&tool_call_id)
            .map(|entry| entry.tool_name.clone());

        let raw_input = update.get("rawInput");
        let raw_output = update.get("rawOutput");

        let effective_name = norm_name
            .or_else(|| extract_raw_tool_name(update))
            .or(existing_name)
            .unwrap_or_default();

        let lower_name = effective_name.trim().to_ascii_lowercase();

        if lower_name == "manage_task"
            || is_manage_task_input(raw_input)
            || self.manage_tasks_by_call_id.contains_key(&tool_call_id)
        {
            return self.handle_manage_task(
                &tool_call_id,
                raw_input,
                norm_status,
                norm_output.as_deref(),
                raw_output,
            );
        }

        if self.ignored_call_ids.contains(&tool_call_id) {
            if is_terminal_tool {
                self.ignored_call_ids.remove(&tool_call_id);
            }

            return Vec::new();
        }

        let combined_text = stringify_payload_text(norm_output.as_deref(), raw_output);
        let announcement_text = announcement_prefix(&combined_text);
        let raw_out_obj = raw_output.and_then(Value::as_object);

        let structured_task_id = raw_out_obj.and_then(|obj| {
            non_empty_str(obj.get("taskId")).or_else(|| non_empty_str(obj.get("task_id")))
        });

        let extracted_task_id = structured_task_id
            .clone()
            .or_else(|| extract_task_id_from_text(announcement_text));

        let extracted_log_name = raw_out_obj
            .and_then(extract_log_name_from_obj)
            .or_else(|| extract_validated_log_name(announcement_text));

        let has_explicit_bg_phrase = has_background_announcement_phrase(announcement_text);
        let has_sync_exit = norm_exit.is_some() || parse_sync_exit_code(&combined_text).is_some();

        let is_already_tracked = self.tools_by_call_id.contains_key(&tool_call_id);

        if !is_already_tracked {
            if is_non_background_tool_kind(norm_kind)
                || is_known_non_background_tool_name(&lower_name)
                || is_mcp_tool_call(update, &lower_name, raw_input)
            {
                if !is_terminal_tool {
                    self.record_ignored_call(tool_call_id);
                }

                return Vec::new();
            }

            let is_bg_capable = is_antigravity_bg_tool_name(&lower_name)
                || is_background_capable_input(raw_input)
                || norm_kind == Some(ToolCallKind::Execute);

            let is_strict_unnamed_bg = lower_name.is_empty()
                && norm_kind.is_none()
                && !has_sync_exit
                && (structured_task_id.is_some()
                    || (has_explicit_bg_phrase && extracted_task_id.is_some()));

            if !is_bg_capable && !is_strict_unnamed_bg {
                if !is_terminal_tool {
                    self.record_ignored_call(tool_call_id);
                }

                return Vec::new();
            }
        }

        self.ensure_tracked_tool(&tool_call_id, &lower_name, raw_input, norm_status);

        let daemon_announced = has_daemon_announcement_phrase(announcement_text);

        let (tracked_is_daemon, tracked_promoted, tracked_task_id, tracked_tool_name) = {
            let Some(tracked) = self.tools_by_call_id.get_mut(&tool_call_id) else {
                return Vec::new();
            };

            if is_terminal_tool {
                tracked.in_progress = false;
            }

            if daemon_announced {
                tracked.is_daemon = true;
            }

            if let Some(log_name) = &extracted_log_name {
                tracked.log_file_name = Some(log_name.clone());
            }

            (
                tracked.is_daemon,
                tracked.promoted,
                tracked.task_id.clone(),
                tracked.tool_name.clone(),
            )
        };

        let is_schedule_tool = lower_name == "schedule" || tracked_tool_name == "schedule";

        let has_explicit_announcement = !has_sync_exit
            && (structured_task_id.is_some()
                || has_explicit_bg_phrase
                || (extracted_task_id.is_some() && extracted_log_name.is_some()));

        let has_bg_announcement = has_explicit_announcement
            || (!has_sync_exit && is_terminal_tool && (tracked_is_daemon || is_schedule_tool));

        if has_bg_announcement {
            return self.promote_explicit_background_task(
                &tool_call_id,
                extracted_task_id,
                norm_status,
                norm_exit,
                norm_output,
            );
        }

        if tracked_promoted
            && let Some(task_id) = tracked_task_id
            && is_terminal_tool
        {
            let settled_status = map_tool_status_to_task_status(norm_status, norm_exit)
                .unwrap_or(BackgroundTaskStatus::Completed);

            return self
                .settle_known_task(&task_id, settled_status, norm_exit, now_ms())
                .into_iter()
                .map(ClientEvent::BackgroundTaskUpserted)
                .collect();
        }

        Vec::new()
    }

    fn record_ignored_call(&mut self, tool_call_id: String) {
        if self.ignored_call_ids.len() >= MAX_IGNORED_CALL_IDS
            && let Some(oldest) = self.ignored_call_ids.iter().next().cloned()
        {
            self.ignored_call_ids.remove(&oldest);
        }

        self.ignored_call_ids.insert(tool_call_id);
    }

    fn ensure_tracked_tool(
        &mut self,
        tool_call_id: &str,
        lower_name: &str,
        raw_input: Option<&Value>,
        status: Option<ToolCallStatus>,
    ) {
        let input_obj = raw_input.and_then(Value::as_object);

        let command = input_obj.and_then(|obj| {
            non_empty_str(obj.get("CommandLine"))
                .or_else(|| non_empty_str(obj.get("command")))
                .or_else(|| non_empty_str(obj.get("ScriptPath")))
        });

        let cwd = input_obj.and_then(|obj| {
            non_empty_str(obj.get("Cwd")).or_else(|| non_empty_str(obj.get("cwd")))
        });

        let description = input_obj.and_then(|obj| {
            non_empty_str(obj.get("toolSummary"))
                .or_else(|| non_empty_str(obj.get("Description")))
                .or_else(|| non_empty_str(obj.get("Prompt")))
        });

        let is_daemon = input_obj
            .and_then(|obj| obj.get("IsDaemon"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if let Some(tracked) = self.tools_by_call_id.get_mut(tool_call_id) {
            if tracked.command.is_none() {
                tracked.command = command;
            }

            if tracked.cwd.is_none() {
                tracked.cwd = cwd;
            }

            if tracked.label.is_none() {
                tracked.label = description;
            }

            if is_daemon {
                tracked.is_daemon = true;
            }

            return;
        }

        if self.tools_by_call_id.len() >= MAX_TRACKED_BG_TOOLS
            && let Some(oldest) = self.tools_by_call_id.keys().next().cloned()
        {
            self.tools_by_call_id.remove(&oldest);
        }

        let in_progress = matches!(
            status,
            None | Some(ToolCallStatus::Pending | ToolCallStatus::InProgress)
        );

        let task_kind = resolve_task_kind(lower_name, input_obj);

        self.tools_by_call_id.insert(
            tool_call_id.to_string(),
            TrackedAgyTool {
                tool_call_id: tool_call_id.to_string(),
                tool_name: lower_name.to_string(),
                task_kind,
                label: description.or_else(|| command.clone()),
                command,
                cwd,
                is_daemon,
                in_progress,
                promoted: false,
                task_id: None,
                log_file_name: None,
                started_at_ms: now_ms(),
            },
        );
    }

    fn promote_explicit_background_task(
        &mut self,
        tool_call_id: &str,
        extracted_task_id: Option<String>,
        status: Option<ToolCallStatus>,
        exit_code: Option<i32>,
        output_text: Option<String>,
    ) -> Vec<ClientEvent> {
        let Some(tracked) = self.tools_by_call_id.get_mut(tool_call_id) else {
            return Vec::new();
        };

        let prev_task_id = tracked.promoted.then(|| tracked.task_id.clone()).flatten();

        let task_id = extracted_task_id
            .or_else(|| tracked.task_id.clone())
            .unwrap_or_else(|| tracked.tool_call_id.clone());

        tracked.promoted = true;
        tracked.task_id = Some(task_id.clone());

        let next_status = match status {
            Some(ToolCallStatus::Cancelled) => BackgroundTaskStatus::Stopped,
            Some(ToolCallStatus::Failed) => BackgroundTaskStatus::Failed,
            _ => BackgroundTaskStatus::Running,
        };

        let settled_at_ms = (!is_active_status(next_status)).then_some(now_ms());

        let task = BackgroundTask {
            task_id: BackgroundTaskId::from(task_id.clone()),
            group_id: "default".to_string(),
            turn: 0,
            task_kind: tracked.task_kind,
            label: tracked
                .label
                .clone()
                .or_else(|| tracked.command.clone())
                .unwrap_or_else(|| "Background task".to_string()),
            command: tracked.command.clone(),
            cwd: tracked.cwd.clone(),
            status: next_status,
            started_at_ms: tracked.started_at_ms,
            settled_at_ms,
            duration_ms: settled_at_ms.map(|end| end.saturating_sub(tracked.started_at_ms)),
            exit_code,
            progress: None,
            summary: None,
            error: None,
            output_preview: output_text.clone(),
            output_file: tracked.log_file_name.clone(),
            resource_links: None,
            parent_tool_call_id: Some(ToolCallId::from(tracked.tool_call_id.clone())),
            parent_subagent_id: None,
            can_stop: Some(false),
            has_output: Some(tracked.log_file_name.is_some() || output_text.is_some()),
            is_daemon: Some(tracked.is_daemon),
        };

        let mut events = Vec::new();

        if let Some(old_id) = prev_task_id
            && old_id != task_id
        {
            self.known_tasks.remove(&old_id);
            self.active_task_ids.remove(&old_id);

            events.push(ClientEvent::BackgroundTaskRebound {
                from_task_id: BackgroundTaskId::from(old_id),
                to_task_id: BackgroundTaskId::from(task_id),
            });
        }

        self.record_task(task.clone());
        events.push(ClientEvent::BackgroundTaskUpserted(task));

        events
    }

    fn handle_manage_task(
        &mut self,
        tool_call_id: &str,
        raw_input: Option<&Value>,
        status: Option<ToolCallStatus>,
        output_text: Option<&str>,
        raw_output: Option<&Value>,
    ) -> Vec<ClientEvent> {
        let input_obj = raw_input.and_then(Value::as_object);

        let parsed_action = input_obj
            .and_then(|obj| non_empty_str(obj.get("Action").or_else(|| obj.get("action"))))
            .map(|val| val.to_ascii_lowercase());

        let parsed_task_id = input_obj.and_then(|obj| {
            non_empty_str(
                obj.get("TaskId")
                    .or_else(|| obj.get("taskId"))
                    .or_else(|| obj.get("task_id")),
            )
        });

        let entry = self
            .manage_tasks_by_call_id
            .entry(tool_call_id.to_string())
            .or_insert_with(|| TrackedManageTask {
                action: None,
                task_id: None,
            });

        if parsed_action.is_some() {
            entry.action = parsed_action;
        }

        if parsed_task_id.is_some() {
            entry.task_id = parsed_task_id;
        }

        let tracked = entry.clone();

        let is_terminal = matches!(
            status,
            Some(ToolCallStatus::Completed | ToolCallStatus::Failed | ToolCallStatus::Cancelled)
        );

        if is_terminal {
            self.manage_tasks_by_call_id.remove(tool_call_id);
        }

        if status != Some(ToolCallStatus::Completed) {
            return Vec::new();
        }

        let combined = stringify_payload_text(output_text, raw_output);
        let now = now_ms();

        match tracked.action.as_deref() {
            Some("kill") => {
                if let Some(task_id) = tracked.task_id.as_deref() {
                    return self
                        .settle_known_task(task_id, BackgroundTaskStatus::Stopped, None, now)
                        .into_iter()
                        .map(ClientEvent::BackgroundTaskUpserted)
                        .collect();
                }

                return self
                    .observe_notification_text(&combined)
                    .into_iter()
                    .map(ClientEvent::BackgroundTaskUpserted)
                    .collect();
            }
            Some("status") => {
                if let Some(task_id) = tracked.task_id.as_deref()
                    && self.known_tasks.contains_key(task_id)
                    && (parse_sync_exit_code(&combined).is_some()
                        || has_terminal_status_word(&combined))
                {
                    let (parsed_status, exit_code) = parse_completion_from_snippet(&combined);

                    return self
                        .settle_known_task(task_id, parsed_status, exit_code, now)
                        .into_iter()
                        .map(ClientEvent::BackgroundTaskUpserted)
                        .collect();
                }
            }
            Some("list") => {
                if let Some(running_ids) = parse_running_task_ids_from_list(&combined) {
                    let to_settle: Vec<String> = self
                        .active_task_ids
                        .iter()
                        .filter(|id| {
                            !running_ids.contains(*id)
                                && self
                                    .known_tasks
                                    .get(*id)
                                    .is_some_and(BackgroundTask::is_active_awaited)
                        })
                        .cloned()
                        .collect();

                    let mut out = Vec::new();

                    for task_id in to_settle {
                        if let Some(settled) = self.settle_known_task(
                            &task_id,
                            BackgroundTaskStatus::Completed,
                            None,
                            now,
                        ) {
                            out.push(ClientEvent::BackgroundTaskUpserted(settled));
                        }
                    }

                    return out;
                }
            }
            _ => {
                return self
                    .observe_notification_text(&combined)
                    .into_iter()
                    .map(ClientEvent::BackgroundTaskUpserted)
                    .collect();
            }
        }

        Vec::new()
    }

    fn record_task(&mut self, task: BackgroundTask) {
        let task_id = task.task_id.as_str().to_string();

        if self.known_tasks.len() >= MAX_TRACKED_BG_TOOLS
            && !self.known_tasks.contains_key(&task_id)
            && let Some(oldest) = self
                .known_tasks
                .keys()
                .find(|key| !self.active_task_ids.contains(*key))
                .or_else(|| self.known_tasks.keys().next())
                .cloned()
        {
            self.known_tasks.remove(&oldest);
            self.active_task_ids.remove(&oldest);
        }

        if is_active_status(task.status) {
            self.active_task_ids.insert(task_id.clone());
        } else {
            self.active_task_ids.remove(&task_id);
        }

        self.known_tasks.insert(task_id, task);
    }

    fn settle_known_task(
        &mut self,
        task_id: &str,
        status: BackgroundTaskStatus,
        exit_code: Option<i32>,
        now: u64,
    ) -> Option<BackgroundTask> {
        self.active_task_ids.remove(task_id);

        let existing = self.known_tasks.get_mut(task_id)?;

        if !is_active_status(existing.status) {
            return None;
        }

        existing.status = status;
        existing.settled_at_ms = Some(now);
        existing.duration_ms = Some(now.saturating_sub(existing.started_at_ms));
        existing.can_stop = Some(false);

        if exit_code.is_some() {
            existing.exit_code = exit_code;
        }

        Some(existing.clone())
    }
}

/// Normalizes summary-only generic ACP background task `sessionUpdate` variants.
pub fn normalize_summary_only_acp_background_task(
    update: &Map<String, Value>,
) -> Option<BackgroundTask> {
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;

    let default_status = match kind {
        "background_task_started" | "background_task_update" | "background_task_upsert" => {
            BackgroundTaskStatus::Running
        }
        "background_task_completed" => BackgroundTaskStatus::Completed,
        "background_task_failed" => BackgroundTaskStatus::Failed,
        "background_task_stopped" => BackgroundTaskStatus::Stopped,
        _ => return None,
    };

    let task_id =
        non_empty_str(update.get("taskId")).or_else(|| non_empty_str(update.get("task_id")))?;

    let status = update
        .get("status")
        .and_then(Value::as_str)
        .map(BackgroundTaskStatus::parse)
        .unwrap_or(default_status);

    let now = now_ms();

    let started_at_ms = update
        .get("startedAtMs")
        .and_then(Value::as_u64)
        .unwrap_or(now);

    let settled_at_ms = update
        .get("settledAtMs")
        .and_then(Value::as_u64)
        .or_else(|| (!is_active_status(status)).then_some(now));

    let task_kind = update
        .get("taskKind")
        .or_else(|| update.get("kind"))
        .and_then(Value::as_str)
        .map(BackgroundTaskKind::parse)
        .unwrap_or(BackgroundTaskKind::Command);

    let label = non_empty_str(update.get("label"))
        .or_else(|| non_empty_str(update.get("title")))
        .or_else(|| non_empty_str(update.get("command")))
        .unwrap_or_else(|| task_id.clone());

    Some(BackgroundTask {
        task_id: BackgroundTaskId::from(task_id),
        group_id: non_empty_str(update.get("groupId")).unwrap_or_else(|| "default".to_string()),
        turn: update
            .get("turn")
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok())
            .unwrap_or(0),
        task_kind,
        label,
        command: non_empty_str(update.get("command")),
        cwd: non_empty_str(update.get("cwd")),
        status,
        started_at_ms,
        settled_at_ms,
        duration_ms: settled_at_ms.map(|end| end.saturating_sub(started_at_ms)),
        exit_code: update
            .get("exitCode")
            .and_then(Value::as_i64)
            .and_then(|val| i32::try_from(val).ok()),
        progress: non_empty_str(update.get("progress")),
        summary: non_empty_str(update.get("summary")),
        error: non_empty_str(update.get("error")),
        output_preview: non_empty_str(update.get("outputPreview")),
        output_file: non_empty_str(update.get("outputFile")),
        resource_links: None,
        parent_tool_call_id: non_empty_str(update.get("parentToolCallId")).map(ToolCallId::from),
        parent_subagent_id: non_empty_str(update.get("parentSubagentId")).map(SubagentId::from),
        can_stop: update.get("canStop").and_then(Value::as_bool),
        has_output: update.get("hasOutput").and_then(Value::as_bool),
        is_daemon: update.get("isDaemon").and_then(Value::as_bool),
    })
}

fn is_active_status(status: BackgroundTaskStatus) -> bool {
    matches!(
        status,
        BackgroundTaskStatus::Pending
            | BackgroundTaskStatus::Running
            | BackgroundTaskStatus::Stopping
    )
}

fn is_antigravity_bg_tool_name(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "run_command" | "run_workflow" | "schedule" | "manage_task"
    )
}

fn is_non_background_tool_kind(kind: Option<ToolCallKind>) -> bool {
    matches!(
        kind,
        Some(
            ToolCallKind::Read
                | ToolCallKind::Edit
                | ToolCallKind::Delete
                | ToolCallKind::Move
                | ToolCallKind::Search
                | ToolCallKind::Think
                | ToolCallKind::Fetch
                | ToolCallKind::SwitchMode
        )
    )
}

fn is_known_non_background_tool_name(lower_name: &str) -> bool {
    let bare = lower_name.rsplit(':').next().unwrap_or(lower_name);

    matches!(
        bare,
        "read_file"
            | "view_file"
            | "write_file"
            | "edit_file"
            | "grep_search"
            | "find_by_name"
            | "list_dir"
            | "search_web"
            | "invoke_subagent"
            | "define_subagent"
            | "manage_subagents"
            | "send_message"
            | "swarm"
            | "ask_question"
            | "update_steps"
            | "call_mcp_tool"
            | "mcp_call"
            | "list_resources"
            | "read_resource"
    )
}

fn is_mcp_tool_call(
    update: &Map<String, Value>,
    lower_name: &str,
    raw_input: Option<&Value>,
) -> bool {
    if parse_mcp_tool_name(lower_name).is_some() {
        return true;
    }

    if extract_mcp_target_from_acp_fields(Some(update), None).is_some() {
        return true;
    }

    raw_input.and_then(Value::as_object).is_some_and(|obj| {
        obj.contains_key("ServerName")
            || obj.contains_key("serverName")
            || obj.contains_key("server_name")
    })
}

fn is_manage_task_input(raw_input: Option<&Value>) -> bool {
    let Some(obj) = raw_input.and_then(Value::as_object) else {
        return false;
    };

    let Some(action) = non_empty_str(obj.get("Action").or_else(|| obj.get("action"))) else {
        return false;
    };

    let lower_action = action.to_ascii_lowercase();

    if lower_action == "list" {
        return !obj.contains_key("CommandLine")
            && !obj.contains_key("ScriptPath")
            && !obj.contains_key("ServerName")
            && !obj.contains_key("serverName")
            && !obj.contains_key("server_name");
    }

    matches!(lower_action.as_str(), "kill" | "status" | "send_input")
        && non_empty_str(
            obj.get("TaskId")
                .or_else(|| obj.get("taskId"))
                .or_else(|| obj.get("task_id")),
        )
        .is_some()
}

fn is_background_capable_input(raw_input: Option<&Value>) -> bool {
    let Some(obj) = raw_input.and_then(Value::as_object) else {
        return false;
    };

    obj.contains_key("CommandLine")
        || obj.contains_key("ScriptPath")
        || obj.contains_key("DurationSeconds")
        || obj.contains_key("CronExpression")
}

fn resolve_task_kind(
    lower_name: &str,
    input_obj: Option<&Map<String, Value>>,
) -> BackgroundTaskKind {
    if lower_name == "run_workflow"
        || input_obj.is_some_and(|obj| obj.contains_key("ScriptPath") || obj.contains_key("Script"))
    {
        return BackgroundTaskKind::Workflow;
    }

    if lower_name == "schedule"
        || input_obj.is_some_and(|obj| {
            obj.contains_key("DurationSeconds") || obj.contains_key("CronExpression")
        })
    {
        return BackgroundTaskKind::Monitor;
    }

    BackgroundTaskKind::Command
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_raw_tool_name(update: &Map<String, Value>) -> Option<String> {
    for key in ["name", "toolName"] {
        if let Some(val) = non_empty_str(update.get(key)) {
            return Some(val);
        }
    }

    if let Some(meta) = update.get("_meta").and_then(Value::as_object) {
        for key in ["toolName", "name"] {
            if let Some(val) = non_empty_str(meta.get(key)) {
                return Some(val);
            }
        }
    }

    None
}

#[derive(Default)]
struct NormalizedToolFields {
    name: Option<String>,
    kind: Option<ToolCallKind>,
    status: Option<ToolCallStatus>,
    output: Option<String>,
    exit_code: Option<i32>,
}

fn extract_normalized_tool_fields(
    events: &[ClientEvent],
    tool_call_id: &str,
) -> NormalizedToolFields {
    let mut fields = NormalizedToolFields::default();

    for event in events {
        match event {
            ClientEvent::ToolCallStarted {
                tool_call_id: id,
                name: started_name,
                tool_kind,
                status: started_status,
                ..
            } if id.as_str() == tool_call_id => {
                fields.name = Some(started_name.clone());
                fields.kind = Some(*tool_kind);
                fields.status = Some(*started_status);
            }
            ClientEvent::ToolCallUpdated(data) if data.tool_call_id.as_str() == tool_call_id => {
                if data.name.is_some() {
                    fields.name = data.name.clone();
                }

                if data.tool_kind.is_some() {
                    fields.kind = data.tool_kind;
                }

                if data.status.is_some() {
                    fields.status = data.status;
                }

                if data.output_text.is_some() {
                    fields.output = data.output_text.clone();
                }

                if data.exit_code.is_some() {
                    fields.exit_code = data.exit_code;
                }
            }
            _ => {}
        }
    }

    fields
}

fn extract_notification_text(update: &Map<String, Value>) -> String {
    if let Some(content) = update.get("content") {
        if let Some(text) = content.as_str() {
            return text.to_string();
        }

        if let Some(text) = content.get("text").and_then(Value::as_str) {
            return text.to_string();
        }
    }

    update
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn stringify_payload_text(output_text: Option<&str>, raw_output: Option<&Value>) -> String {
    let mut parts = Vec::new();

    if let Some(text) = output_text
        && !text.is_empty()
    {
        parts.push(text.to_string());
    }

    if let Some(raw) = raw_output {
        match raw {
            Value::String(s) if Some(s.as_str()) != output_text && !s.is_empty() => {
                parts.push(s.clone());
            }
            Value::Object(obj) => {
                for key in ["message", "output", "text", "stdout", "stderr", "result"] {
                    if let Some(text) = obj.get(key).and_then(Value::as_str)
                        && !text.is_empty()
                        && Some(text) != output_text
                    {
                        parts.push(text.to_string());
                    }
                }

                if let Ok(serialized) = serde_json::to_string(raw) {
                    parts.push(serialized);
                }
            }
            Value::Array(_) => {
                if let Ok(serialized) = serde_json::to_string(raw) {
                    parts.push(serialized);
                }
            }
            _ => {}
        }
    }

    parts.join("\n")
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

fn announcement_prefix(text: &str) -> &str {
    let lower = text.to_ascii_lowercase();

    if lower.starts_with("command output:") {
        return "";
    }

    if let Some(idx) = lower.find("\ncommand output:") {
        return &text[..idx];
    }

    text
}

const BG_ANNOUNCEMENT_PHRASES: &[&str] = &[
    "running as a background task",
    "running in the background",
    "running in background",
    "continuing in the background",
    "continuing running in the background",
    "continues in the background",
    "continues running in the background",
    "daemon started",
];

// Real harness announcements begin with prose lines near the top of tool output,
// not line-numbered slices, diffs, JSON fields, or source statements.
fn is_announcement_prose_line(trimmed: &str) -> bool {
    let Some(first) = trimmed.chars().next() else {
        return false;
    };

    if !first.is_ascii_alphabetic() {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase();

    ![
        "let ", "const ", "var ", "fn ", "pub ", "assert", "format!", "json!", "expect(", "return ",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn is_outside_quotes(prefix: &str) -> bool {
    let mut in_double = false;
    let mut in_single = false;
    let mut in_backtick = false;
    let mut escaped = false;
    let mut prev_alnum = false;
    let mut chars = prefix.chars().peekable();

    while let Some(ch) = chars.next() {
        if escaped {
            escaped = false;
            prev_alnum = false;

            continue;
        }

        if ch == '\\' && (in_double || in_single) {
            escaped = true;
            prev_alnum = false;

            continue;
        }

        match ch {
            '"' if !in_single && !in_backtick => in_double = !in_double,
            '\'' if !in_double && !in_backtick => {
                let next_alnum = chars.peek().is_some_and(char::is_ascii_alphanumeric);

                if !(prev_alnum && next_alnum) {
                    in_single = !in_single;
                }
            }
            '`' if !in_double && !in_single => in_backtick = !in_backtick,
            _ => {}
        }

        prev_alnum = ch.is_ascii_alphanumeric();
    }

    !in_double && !in_single && !in_backtick
}

fn announcement_prose_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(MAX_ANNOUNCEMENT_LINES)
        .filter(|line| is_announcement_prose_line(line))
}

fn line_has_unquoted_phrase(trimmed: &str, phrase: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();

    let mut offset = 0;

    while let Some(pos) = lower[offset..].find(phrase) {
        let abs = offset + pos;

        if trimmed.is_char_boundary(abs) && is_outside_quotes(&trimmed[..abs]) {
            return true;
        }

        offset = abs + phrase.len();
    }

    false
}

fn has_background_announcement_phrase(text: &str) -> bool {
    announcement_prose_lines(text).any(|trimmed| {
        BG_ANNOUNCEMENT_PHRASES
            .iter()
            .any(|phrase| line_has_unquoted_phrase(trimmed, phrase))
    })
}

fn has_daemon_announcement_phrase(text: &str) -> bool {
    announcement_prose_lines(text)
        .any(|trimmed| line_has_unquoted_phrase(trimmed, "daemon started"))
}

fn is_valid_task_id_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '/' | '-')
}

fn extract_task_id_from_text(text: &str) -> Option<String> {
    for trimmed in announcement_prose_lines(text) {
        let lower = trimmed.to_ascii_lowercase();
        let bytes = lower.as_bytes();

        let mut offset = 0;

        while let Some(pos) = lower[offset..].find("task") {
            let abs = offset + pos;
            let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();

            if prev_ok && trimmed.is_char_boundary(abs) && is_outside_quotes(&trimmed[..abs]) {
                let after_task = &trimmed[abs + 4..];

                // CamelCase identifiers such as `taskId:e` in source code must not match.
                let separated = after_task.strip_prefix('_').or_else(|| {
                    let rest = after_task.trim_start();

                    (rest.len() < after_task.len()).then_some(rest)
                });

                if let Some(rest) = separated
                    && rest.len() >= 2
                    && rest[..2].eq_ignore_ascii_case("id")
                {
                    let after_id = rest[2..].trim_start();

                    if let Some(after_sep) = after_id
                        .strip_prefix(':')
                        .or_else(|| after_id.strip_prefix('='))
                    {
                        let candidate: String = after_sep
                            .trim_start()
                            .chars()
                            .take_while(|ch| is_valid_task_id_char(*ch))
                            .take(160)
                            .collect();

                        if !candidate.is_empty() {
                            return Some(candidate);
                        }
                    }
                }
            }

            offset = abs + 4;
        }
    }

    None
}

fn extract_log_name_from_obj(obj: &Map<String, Value>) -> Option<String> {
    let candidate =
        non_empty_str(obj.get("logFile")).or_else(|| non_empty_str(obj.get("outputFile")))?;

    if is_valid_log_filename(&candidate) {
        return Some(candidate);
    }

    extract_log_name_from_path(&candidate)
}

fn is_valid_log_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.ends_with(".log")
        && !name.contains("..")
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn extract_log_name_from_path(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();

    for marker in [".system_generated/tasks/", ".system_generated\\tasks\\"] {
        if let Some(idx) = lower.find(marker) {
            let rest = &text[idx + marker.len()..];

            let candidate: String = rest
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(*ch, '.' | '_' | '-'))
                .take(128)
                .collect();

            if is_valid_log_filename(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

fn extract_validated_log_name(text: &str) -> Option<String> {
    for trimmed in announcement_prose_lines(text) {
        let lower = trimmed.to_ascii_lowercase();

        for marker in [".system_generated/tasks/", ".system_generated\\tasks\\"] {
            if let Some(idx) = lower.find(marker)
                && trimmed.is_char_boundary(idx)
                && is_outside_quotes(&trimmed[..idx])
                && let Some(name) = extract_log_name_from_path(&trimmed[idx..])
            {
                return Some(name);
            }
        }
    }

    None
}

fn parse_sync_exit_code(text: &str) -> Option<i32> {
    let prefix = announcement_prefix(text);
    let lower = prefix.to_ascii_lowercase();

    for marker in [
        "command exited with code ",
        "command exited with status ",
        "process exited with code ",
        "exit code: ",
    ] {
        if let Some(idx) = lower.find(marker) {
            let rest = prefix[idx + marker.len()..].trim_start();

            let digits: String = rest
                .chars()
                .enumerate()
                .take_while(|(i, ch)| ch.is_ascii_digit() || (*i == 0 && *ch == '-'))
                .map(|(_, ch)| ch)
                .collect();

            if let Ok(code) = digits.parse::<i32>() {
                return Some(code);
            }
        }
    }

    None
}

fn map_tool_status_to_task_status(
    status: Option<ToolCallStatus>,
    exit_code: Option<i32>,
) -> Option<BackgroundTaskStatus> {
    match status? {
        ToolCallStatus::Cancelled => Some(BackgroundTaskStatus::Stopped),
        ToolCallStatus::Failed => Some(BackgroundTaskStatus::Failed),
        ToolCallStatus::Completed => {
            if exit_code.is_some_and(|code| code != 0) {
                Some(BackgroundTaskStatus::Failed)
            } else {
                Some(BackgroundTaskStatus::Completed)
            }
        }
        ToolCallStatus::Pending | ToolCallStatus::InProgress => None,
    }
}

fn has_terminal_status_word(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();

    [
        "finished",
        "completed",
        "stopped",
        "killed",
        "exited",
        "failed",
        "canceled",
        "cancelled",
        "terminated",
        "done",
    ]
    .iter()
    .any(|word| contains_word(&lower, word))
}

fn parse_running_task_ids_from_list(text: &str) -> Option<HashSet<String>> {
    let lower = text.to_ascii_lowercase();

    if lower.contains("0 background task")
        || lower.contains("no running")
        || lower.contains("no active background")
        || lower.contains("no background task")
    {
        return Some(HashSet::new());
    }

    let start = text.find('[')?;
    let end = text.rfind(']')?;

    if end < start {
        return None;
    }

    let parsed: Value = serde_json::from_str(&text[start..=end]).ok()?;
    let items = parsed.as_array()?;

    if items.is_empty() {
        return Some(HashSet::new());
    }

    let mut running_ids = HashSet::new();

    for item in items {
        let obj = item.as_object()?;

        let id = non_empty_str(
            obj.get("taskId")
                .or_else(|| obj.get("task_id"))
                .or_else(|| obj.get("id")),
        )?;

        running_ids.insert(id);
    }

    Some(running_ids)
}

fn contains_word(lower_text: &str, word: &str) -> bool {
    let bytes = lower_text.as_bytes();

    let mut offset = 0;

    while let Some(pos) = lower_text[offset..].find(word) {
        let abs = offset + pos;
        let end = abs + word.len();
        let start_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let end_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();

        if start_ok && end_ok {
            return true;
        }

        offset = abs + word.len();
    }

    false
}

fn parse_completion_from_snippet(snippet: &str) -> (BackgroundTaskStatus, Option<i32>) {
    if let Some(code) = parse_sync_exit_code(snippet) {
        let status = if code == 0 {
            BackgroundTaskStatus::Completed
        } else {
            BackgroundTaskStatus::Failed
        };

        return (status, Some(code));
    }

    let lower = snippet.to_ascii_lowercase();

    for word in ["stopped", "killed", "cancelled", "canceled", "terminated"] {
        if contains_word(&lower, word) {
            return (BackgroundTaskStatus::Stopped, None);
        }
    }

    for word in ["failed", "error"] {
        if contains_word(&lower, word) {
            return (BackgroundTaskStatus::Failed, None);
        }
    }

    (BackgroundTaskStatus::Completed, None)
}

fn match_settlement_verb(after_ws_lower: &str) -> Option<(usize, Option<BackgroundTaskStatus>)> {
    for (verb, forced) in [
        ("finished", None),
        ("completed", None),
        ("exited", None),
        ("succeeded", Some(BackgroundTaskStatus::Completed)),
        ("ended", None),
        ("was canceled", Some(BackgroundTaskStatus::Stopped)),
        ("was cancelled", Some(BackgroundTaskStatus::Stopped)),
        ("was killed", Some(BackgroundTaskStatus::Stopped)),
        ("was stopped", Some(BackgroundTaskStatus::Stopped)),
        ("was terminated", Some(BackgroundTaskStatus::Stopped)),
        ("canceled", Some(BackgroundTaskStatus::Stopped)),
        ("cancelled", Some(BackgroundTaskStatus::Stopped)),
        ("killed", Some(BackgroundTaskStatus::Stopped)),
        ("stopped", Some(BackgroundTaskStatus::Stopped)),
        ("terminated", Some(BackgroundTaskStatus::Stopped)),
        ("failed", Some(BackgroundTaskStatus::Failed)),
        ("timed out", Some(BackgroundTaskStatus::Failed)),
    ] {
        if let Some(rest) = after_ws_lower.strip_prefix(verb)
            && (rest.is_empty() || !rest.as_bytes()[0].is_ascii_alphanumeric())
        {
            return Some((verb.len(), forced));
        }
    }

    None
}

fn parse_task_settlement_notifications(
    text: &str,
) -> Vec<(String, BackgroundTaskStatus, Option<i32>)> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();

    let mut results = Vec::new();

    for (marker, require_quote) in [("task id ", false), ("task \"", true)] {
        let mut offset = 0;

        while let Some(pos) = lower[offset..].find(marker) {
            let abs = offset + pos;
            let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();

            offset = abs + marker.len();

            if !prev_ok {
                continue;
            }

            let after_prefix = &text[offset..];

            let unquoted = if require_quote {
                after_prefix
            } else {
                let trimmed = after_prefix.trim_start();

                trimmed.strip_prefix('"').unwrap_or(trimmed)
            };

            let task_id: String = unquoted
                .chars()
                .take_while(|ch| is_valid_task_id_char(*ch))
                .take(160)
                .collect();

            if task_id.is_empty() {
                continue;
            }

            let after_id = &unquoted[task_id.len()..];

            let after_quote = if require_quote {
                let Some(rest) = after_id.strip_prefix('"') else {
                    continue;
                };

                rest
            } else {
                after_id.strip_prefix('"').unwrap_or(after_id)
            };

            let after_ws = after_quote.trim_start();
            let after_ws_lower = after_ws.to_ascii_lowercase();

            let Some((matched_len, forced_status)) = match_settlement_verb(&after_ws_lower) else {
                continue;
            };

            let snippet_start = &after_ws[matched_len..];
            let snippet: String = snippet_start.chars().take(600).collect();

            let (status, exit_code) = match forced_status {
                Some(status) => (status, parse_sync_exit_code(&snippet)),
                None => parse_completion_from_snippet(&snippet),
            };

            results.push((task_id, status, exit_code));
        }
    }

    results
}

/// Reads recent `SYSTEM_MESSAGE` and task-control settlement entries from the tail of an
/// Antigravity session's `transcript.jsonl` (falling back to `transcript_full.jsonl`) so tasks
/// that settled without an ACP `user_message_chunk` notification are still reconciled.
pub fn read_antigravity_session_notification_texts(
    roots: &[PathBuf],
    session_id: &str,
) -> Vec<String> {
    let sid = session_id.trim();

    if !is_valid_antigravity_id(sid) {
        return Vec::new();
    }

    let Some(log_path) = find_antigravity_session_log(roots, sid) else {
        return Vec::new();
    };

    let Ok(mut file) = File::open(&log_path) else {
        return Vec::new();
    };

    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };

    let file_len = meta.len();

    if file_len == 0 {
        return Vec::new();
    }

    let seek_pos = file_len.saturating_sub(SESSION_LOG_TAIL_BYTES);

    if file.seek(SeekFrom::Start(seek_pos)).is_err() {
        return Vec::new();
    }

    let mut tail_buf = Vec::new();

    if file.read_to_end(&mut tail_buf).is_err() {
        return Vec::new();
    }

    let tail_slice = if seek_pos > 0 {
        match tail_buf.iter().position(|&b| b == b'\n') {
            Some(nl) => &tail_buf[nl + 1..],
            None => &tail_buf[..],
        }
    } else {
        &tail_buf[..]
    };

    let mut notifications = Vec::new();

    for raw_line in tail_slice.split(|&b| b == b'\n') {
        if raw_line.is_empty() {
            continue;
        }

        let Some(rec) = parse_jsonl_bytes(raw_line) else {
            continue;
        };

        let record_type = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let source = rec.get("source").and_then(Value::as_str).unwrap_or("");

        let is_system = record_type == "SYSTEM_MESSAGE" || source == "SYSTEM";
        let is_generic = record_type == "GENERIC" || record_type == "TOOL_RESULT";

        if !is_system && !is_generic {
            continue;
        }

        let Some(content) = rec
            .get("content")
            .or_else(|| rec.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        if is_system {
            notifications.push(content.to_string());
        } else {
            let lower = content.to_ascii_lowercase();

            if (lower.contains("task \"") || lower.contains("task id "))
                && !lower.contains("showing lines ")
            {
                notifications.push(content.to_string());
            }
        }
    }

    notifications
}

fn find_antigravity_session_log(roots: &[PathBuf], session_id: &str) -> Option<PathBuf> {
    for root in roots {
        let logs_dir = root
            .join("brain")
            .join(session_id)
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

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::acp::normalize::normalize_session_update_params;

    fn run_update(
        observer: &mut AntigravityBackgroundTaskObserver,
        payload: Value,
        is_replay: bool,
    ) -> (Vec<ClientEvent>, Vec<ClientEvent>) {
        let normalized = normalize_session_update_params(&payload);
        let update = payload.get("update").and_then(Value::as_object).unwrap();

        observer.observe_session_update(update, &normalized, is_replay)
    }

    #[test]
    fn antigravity_observer_tracks_explicit_background_task_and_settlement() {
        let mut observer = AntigravityBackgroundTaskObserver::default();

        let (before, after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-1",
                    "name": "run_command",
                    "title": "Run tests",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": {
                        "CommandLine": "cargo test -p nmd_app",
                        "toolSummary": "Run unit tests"
                    }
                }
            }),
            false,
        );

        assert!(before.is_empty());
        assert!(after.is_empty());

        let (_, after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-1",
                    "status": "completed",
                    "rawOutput": "Tool is running as a background task with task id: conv-1/task-854\nTask logs are available at: C:/brain/conv-1/.system_generated/tasks/task-854.log"
                }
            }),
            false,
        );

        assert_eq!(after.len(), 1);

        match &after[0] {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.task_id.as_str(), "conv-1/task-854");
                assert_eq!(task.status, BackgroundTaskStatus::Running);
                assert_eq!(task.is_daemon, Some(false));
                assert!(task.is_active_awaited());
                assert_eq!(task.output_file.as_deref(), Some("task-854.log"));
            }
            _ => panic!("expected BackgroundTaskUpserted"),
        }

        let (_, settled) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {
                        "type": "text",
                        "text": "<SYSTEM_MESSAGE>\nTask id \"conv-1/task-854\" finished with result:\nDuration: 17s\nCommand exited with code 0.\n</SYSTEM_MESSAGE>"
                    }
                }
            }),
            false,
        );

        assert_eq!(settled.len(), 1);

        match &settled[0] {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.task_id.as_str(), "conv-1/task-854");
                assert_eq!(task.status, BackgroundTaskStatus::Completed);
                assert_eq!(task.exit_code, Some(0));
                assert!(!task.is_active_awaited());
            }
            _ => panic!("expected settled BackgroundTaskUpserted"),
        }
    }

    #[test]
    fn antigravity_observer_marks_daemons_and_skips_sync_exits() {
        let mut observer = AntigravityBackgroundTaskObserver::default();

        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-daemon",
                    "name": "run_command",
                    "status": "in_progress",
                    "rawInput": {
                        "CommandLine": "pnpm dev",
                        "IsDaemon": true,
                        "toolSummary": "Dev server"
                    }
                }
            }),
            false,
        );

        let (_, after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-daemon",
                    "status": "completed",
                    "rawOutput": "Tool is running as a background task with task id: conv-1/task-dev"
                }
            }),
            false,
        );

        assert_eq!(after.len(), 1);

        match &after[0] {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.status, BackgroundTaskStatus::Running);
                assert_eq!(task.is_daemon, Some(true));
                assert!(!task.is_active_awaited());
            }
            _ => panic!("expected daemon BackgroundTaskUpserted"),
        }

        // Synchronous exit mentioning background text must not be promoted.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-sync",
                    "name": "run_command",
                    "status": "in_progress",
                    "rawInput": { "CommandLine": "cargo test" }
                }
            }),
            false,
        );

        let (_, sync_after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-sync",
                    "status": "completed",
                    "rawOutput": "Command exited with code 0.\nTest checked running as a background task."
                }
            }),
            false,
        );

        assert!(sync_after.is_empty());
    }

    #[test]
    fn antigravity_observer_promotes_in_turn_handoff_before_assistant_chunk() {
        let mut observer = AntigravityBackgroundTaskObserver::default();

        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-handoff",
                    "name": "run_command",
                    "title": "Run full suite",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": { "CommandLine": "cargo test --workspace" }
                }
            }),
            false,
        );

        let (before, after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Waiting for tests to finish..." }
                }
            }),
            false,
        );

        assert_eq!(before.len(), 1);
        assert!(after.is_empty());

        match &before[0] {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.task_id.as_str(), "tc-handoff");
                assert_eq!(task.status, BackgroundTaskStatus::Running);
                assert!(task.is_active_awaited());
            }
            _ => panic!("expected promoted BackgroundTaskUpserted"),
        }

        // Later tool completion settles the promoted task.
        let (_, settled) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-handoff",
                    "status": "completed",
                    "rawOutput": "Command exited with code 0."
                }
            }),
            false,
        );

        assert_eq!(settled.len(), 1);

        match &settled[0] {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.task_id.as_str(), "tc-handoff");
                assert_eq!(task.status, BackgroundTaskStatus::Completed);
                assert!(!task.is_active_awaited());
            }
            _ => panic!("expected settled BackgroundTaskUpserted"),
        }
    }

    #[test]
    fn antigravity_observer_only_settles_known_tasks_on_manage_task_kill() {
        let mut observer = AntigravityBackgroundTaskObserver::default();

        // Killing a task ID that was never promoted into `known_tasks` must not
        // fabricate a synthetic transcript card using the raw internal task ID.
        let (_, unknown_kill) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-kill-unknown",
                    "name": "manage_task",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": "4f49a5b0-b8a8-448d-be58-9f3ff146c3b8/task-2"
                    }
                }
            }),
            false,
        );

        assert!(unknown_kill.is_empty());

        // Killing a tracked background task updates its status while preserving its label.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-bg",
                    "name": "run_command",
                    "status": "in_progress",
                    "rawInput": {
                        "CommandLine": "pnpm dev",
                        "toolSummary": "Run dev server"
                    }
                }
            }),
            false,
        );

        let (_, promoted) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-bg",
                    "status": "completed",
                    "rawOutput": "Tool is running as a background task with task id: conv-1/task-9"
                }
            }),
            false,
        );

        assert_eq!(promoted.len(), 1);

        let (_, known_kill) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-kill-known",
                    "name": "manage_task",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": "conv-1/task-9"
                    }
                }
            }),
            false,
        );

        assert_eq!(known_kill.len(), 1);

        match &known_kill[0] {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.task_id.as_str(), "conv-1/task-9");
                assert_eq!(task.label, "Run dev server");
                assert_eq!(task.status, BackgroundTaskStatus::Stopped);
                assert!(!task.is_active_awaited());
            }
            _ => panic!("expected stopped BackgroundTaskUpserted"),
        }
    }

    #[test]
    fn antigravity_observer_ignores_non_background_tools_with_code_and_bg_phrases() {
        let mut observer = AntigravityBackgroundTaskObserver::default();

        // 1. Reading a source file (e.g. main.js or background_tasks.rs) that mentions
        // `taskId:e`, "running in the background", and even a literal Antigravity announcement
        // must never fabricate a running background task.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-read-mainjs",
                    "title": "Read main.js",
                    "kind": "read",
                    "status": "in_progress",
                    "rawInput": { "Path": "C:/project/main.js" }
                }
            }),
            false,
        );

        let (_, read_after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-read-mainjs",
                    "status": "completed",
                    "rawOutput": "const x={taskId:e,label:\"running in the background\"};\nTool is running as a background task with task id: conv-1/task-854\nTask logs are available at: C:/brain/conv-1/.system_generated/tasks/task-854.log"
                }
            }),
            false,
        );

        assert!(
            read_after.is_empty(),
            "read_file output must never be promoted into a background task"
        );
        assert!(!observer.has_active_awaited_tasks());

        // 2. Search/grep tools mentioning camelCase `taskId:t` or background text must be ignored.
        let (_, search_after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-grep-1",
                    "name": "grep_search",
                    "kind": "search",
                    "status": "completed",
                    "rawOutput": "main.js:20935: backgroundTaskView({taskId:t, msg:\"running in background\"})"
                }
            }),
            false,
        );

        assert!(search_after.is_empty());
        assert!(!observer.has_active_awaited_tasks());

        // 3. Even an execute tool whose output contains camelCase `taskId:e` without a real
        // background announcement must not be promoted.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-exec-code",
                    "name": "run_command",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": { "CommandLine": "node -e console.log('taskId:e')" }
                }
            }),
            false,
        );

        let (_, exec_after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-exec-code",
                    "status": "completed",
                    "rawOutput": "Command output:\nconst row = { taskId:e };"
                }
            }),
            false,
        );

        assert!(exec_after.is_empty());
        assert!(!observer.has_active_awaited_tasks());
    }

    #[test]
    fn antigravity_observer_rebinds_in_turn_handoff_to_canonical_task_id() {
        let mut observer = AntigravityBackgroundTaskObserver::default();

        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-handoff-rebind",
                    "name": "run_command",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": { "CommandLine": "cargo test --workspace" }
                }
            }),
            false,
        );

        let (before, _) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Running tests..." }
                }
            }),
            false,
        );

        assert_eq!(before.len(), 1);
        assert!(observer.has_active_awaited_tasks());

        let (_, rebound_events) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-handoff-rebind",
                    "status": "completed",
                    "rawOutput": "Tool is running as a background task with task id: conv-1/task-77"
                }
            }),
            false,
        );

        assert_eq!(rebound_events.len(), 2);
        assert!(matches!(
            &rebound_events[0],
            ClientEvent::BackgroundTaskRebound { from_task_id, to_task_id }
                if from_task_id.as_str() == "tc-handoff-rebind"
                    && to_task_id.as_str() == "conv-1/task-77"
        ));
        assert!(matches!(
            &rebound_events[1],
            ClientEvent::BackgroundTaskUpserted(task)
                if task.task_id.as_str() == "conv-1/task-77"
                    && task.status == BackgroundTaskStatus::Running
        ));

        let (_, settled) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {
                        "type": "text",
                        "text": "<SYSTEM_MESSAGE>\nTask id \"conv-1/task-77\" finished with result:\nCommand exited with code 0.\n</SYSTEM_MESSAGE>"
                    }
                }
            }),
            false,
        );

        assert_eq!(settled.len(), 1);
        assert!(
            !observer.has_active_awaited_tasks(),
            "old provisional tool_call_id must not remain orphaned as an active background task"
        );
    }

    #[test]
    fn antigravity_observer_tracks_split_manage_task_kill_and_list() {
        let mut observer = AntigravityBackgroundTaskObserver::default();

        // Start two real background tasks.
        for (call_id, task_id) in [("tc-a", "conv-1/task-10"), ("tc-b", "conv-1/task-11")] {
            run_update(
                &mut observer,
                json!({
                    "sessionId": "agy-1",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": call_id,
                        "name": "run_command",
                        "status": "in_progress",
                        "rawInput": { "CommandLine": "cargo test" }
                    }
                }),
                false,
            );

            run_update(
                &mut observer,
                json!({
                    "sessionId": "agy-1",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call_id,
                        "status": "completed",
                        "rawOutput": format!("Tool is running as a background task with task id: {task_id}")
                    }
                }),
                false,
            );
        }

        assert!(observer.has_active_awaited_tasks());

        // Split ACP manage_task(kill): rawInput only on `tool_call`, completion on `tool_call_update`
        // without repeating `name` or `rawInput`.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-kill-split",
                    "name": "manage_task",
                    "status": "in_progress",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": "conv-1/task-10"
                    }
                }
            }),
            false,
        );

        let (_, kill_after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-kill-split",
                    "status": "completed",
                    "rawOutput": "Task \"conv-1/task-10\" cancelled."
                }
            }),
            false,
        );

        assert_eq!(kill_after.len(), 1);
        assert!(matches!(
            &kill_after[0],
            ClientEvent::BackgroundTaskUpserted(task)
                if task.task_id.as_str() == "conv-1/task-10"
                    && task.status == BackgroundTaskStatus::Stopped
        ));
        assert!(observer.has_active_awaited_tasks());

        // An empty manage_task(list) response settles the remaining active background job.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-list-split",
                    "name": "manage_task",
                    "status": "in_progress",
                    "rawInput": { "Action": "list" }
                }
            }),
            false,
        );

        let (_, list_after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-list-split",
                    "status": "completed",
                    "rawOutput": "You have 0 background task(s) currently running:\n[]"
                }
            }),
            false,
        );

        assert_eq!(list_after.len(), 1);
        assert!(matches!(
            &list_after[0],
            ClientEvent::BackgroundTaskUpserted(task)
                if task.task_id.as_str() == "conv-1/task-11"
                    && task.status == BackgroundTaskStatus::Completed
        ));
        assert!(!observer.has_active_awaited_tasks());
    }

    #[test]
    fn antigravity_transcript_reconciliation_settles_tasks_idempotently() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();

        let logs_dir = root
            .join("brain")
            .join("parent-conv-99")
            .join(".system_generated")
            .join("logs");

        fs::create_dir_all(&logs_dir).expect("create logs dir");

        let jsonl = [
            json!({
                "step_index": 11,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "content": "Created At: 2026-12-09T10:07:40+08:00\nCompleted At: 2026-12-09T10:07:41+08:00\nTask \"parent-conv-99/task-3\" cancelled."
            })
            .to_string(),
            json!({
                "step_index": 14,
                "source": "SYSTEM",
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "<SYSTEM_MESSAGE>\n[Message] sender=parent-conv-99/task-2 content=Task id \"parent-conv-99/task-2\" finished with result:\nCommand exited with code 0.\n</SYSTEM_MESSAGE>"
            })
            .to_string(),
        ]
        .join("\n");

        fs::write(logs_dir.join("transcript.jsonl"), jsonl).expect("write transcript");

        let mut observer = AntigravityBackgroundTaskObserver::default();

        for (call_id, task_id) in [
            ("tc-2", "parent-conv-99/task-2"),
            ("tc-3", "parent-conv-99/task-3"),
        ] {
            run_update(
                &mut observer,
                json!({
                    "sessionId": "parent-conv-99",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": call_id,
                        "name": "run_command",
                        "status": "in_progress",
                        "rawInput": { "CommandLine": "rg foo" }
                    }
                }),
                false,
            );

            run_update(
                &mut observer,
                json!({
                    "sessionId": "parent-conv-99",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call_id,
                        "status": "completed",
                        "rawOutput": format!("Tool is running as a background task with task id: {task_id}")
                    }
                }),
                false,
            );
        }

        assert!(observer.has_active_awaited_tasks());

        let texts = read_antigravity_session_notification_texts(&[root], "parent-conv-99");

        assert_eq!(texts.len(), 2);

        let mut settled = Vec::new();

        for text in &texts {
            settled.extend(observer.observe_notification_text(text));
        }

        assert_eq!(settled.len(), 2);
        assert!(!observer.has_active_awaited_tasks());

        // Re-feeding the same transcript tail must be idempotent and emit no duplicate updates.
        let mut second_pass = Vec::new();

        for text in &texts {
            second_pass.extend(observer.observe_notification_text(text));
        }

        assert!(second_pass.is_empty());
    }

    #[test]
    fn antigravity_observer_ignores_mcp_execute_tools_and_quoted_code_output() {
        let mut observer = AntigravityBackgroundTaskObserver::default();

        // 1. MCP tools reported with `kind: "execute"` (e.g. `call_mcp_tool` for `fastsh`)
        // must never trigger in-turn handoff or explicit background promotion when slicing
        // source code containing test background announcements.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-mcp-slice",
                    "name": "call_mcp_tool",
                    "title": "MCP Tool run_batch",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": {
                        "ServerName": "fastsh",
                        "ToolName": "run_batch",
                        "Arguments": { "cmds": ["slice background_tasks.rs:1635-1655"] }
                    }
                }
            }),
            false,
        );

        let (before_chunk, _) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Checking files..." }
                }
            }),
            false,
        );

        assert!(
            before_chunk.is_empty(),
            "in-flight MCP tool must not trigger in-turn background handoff"
        );

        let (_, mcp_after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-mcp-slice",
                    "status": "completed",
                    "rawOutput": "==> background_tasks.rs:1635-1655 <==\n1642: \"rawOutput\": \"Tool is running as a background task with task id: conv-1/task-854\\nTask logs are available at: C:/tmp/conv-1/.system_generated/tasks/task-854.log\""
                }
            }),
            false,
        );

        assert!(
            mcp_after.is_empty(),
            "MCP tool output slicing test fixtures must never promote a background task"
        );
        assert!(!observer.has_active_awaited_tasks());

        // 2. Unnamed MCP tool_call with only `ServerName`/`ToolName` + `kind: "execute"`
        // must also be ignored.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-mcp-unnamed",
                    "title": "MCP Tool run",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": {
                        "ServerName": "fastsh",
                        "ToolName": "run",
                        "Arguments": { "cmd": "rg task" }
                    }
                }
            }),
            false,
        );

        let (_, unnamed_mcp_after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-mcp-unnamed",
                    "status": "completed",
                    "rawOutput": "Tool is running as a background task with task id: conv-1/task-999"
                }
            }),
            false,
        );

        assert!(unnamed_mcp_after.is_empty());
        assert!(!observer.has_active_awaited_tasks());

        // 3. Even a real `run_command` printing diffs or quoted source lines without a sync
        // exit footer must not be promoted into a phantom background task.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-cmd-diff",
                    "name": "run_command",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": { "CommandLine": "git diff" }
                }
            }),
            false,
        );

        let (_, diff_after) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-cmd-diff",
                    "status": "completed",
                    "rawOutput": "+    let line = \"Tool is running as a background task with task id: conv-1/task-700\";\n1642: \"rawOutput\": \"Tool is running as a background task with task id: conv-1/task-854\""
                }
            }),
            false,
        );

        assert!(diff_after.is_empty());
        assert!(!observer.has_active_awaited_tasks());
    }

    #[test]
    fn antigravity_observer_recognizes_unnamed_manage_task_list_settlement() {
        let mut observer = AntigravityBackgroundTaskObserver::default();

        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-real-bg",
                    "name": "run_command",
                    "status": "in_progress",
                    "rawInput": { "CommandLine": "cargo test" }
                }
            }),
            false,
        );

        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-real-bg",
                    "status": "completed",
                    "rawOutput": "Tool is running as a background task with task id: conv-1/task-42"
                }
            }),
            false,
        );

        assert!(observer.has_active_awaited_tasks());

        // Split manage_task(list) without `name` and without `TaskId` must still settle tasks.
        run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-list-unnamed",
                    "title": "List background tasks",
                    "status": "in_progress",
                    "rawInput": { "Action": "list" }
                }
            }),
            false,
        );

        let (_, settled) = run_update(
            &mut observer,
            json!({
                "sessionId": "agy-1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc-list-unnamed",
                    "status": "completed",
                    "rawOutput": "No background tasks are currently running."
                }
            }),
            false,
        );

        assert_eq!(settled.len(), 1);
        assert!(matches!(
            &settled[0],
            ClientEvent::BackgroundTaskUpserted(task)
                if task.task_id.as_str() == "conv-1/task-42"
                    && task.status == BackgroundTaskStatus::Completed
        ));
        assert!(!observer.has_active_awaited_tasks());
    }
}
