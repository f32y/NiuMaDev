//! Antigravity ACP background task observer state machine.

pub use self::session_log::read_antigravity_session_notification_texts;

mod classify;
mod parser;
mod session_log;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, ToolCallKind, ToolCallStatus,
};
use nmd_protocol::id::{BackgroundTaskId, SubagentId, ToolCallId};
use serde_json::{Map, Value};

use self::classify::*;
use self::parser::*;
use crate::agent_client::ClientEvent;
use crate::time::now_ms;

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
