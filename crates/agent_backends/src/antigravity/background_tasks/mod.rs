//! Antigravity ACP background task observer state machine.

pub use self::session_log::read_antigravity_session_notification_texts;

pub(crate) use self::parser::{
    announcement_prefix, extract_log_name_anywhere, extract_task_id_from_text,
    has_background_announcement_phrase, parse_task_settlement_notifications,
};

mod classify;
mod parser;
mod session_log;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use nmd_agent_core::agent_client::ClientEvent;
use nmd_agent_core::time::now_ms;
use nmd_agent_core::utils::extract_str_any;
use nmd_base::id::{BackgroundTaskId, ToolCallId};
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskStatus, BackgroundTaskType, ToolCallStatus, ToolCallType,
};
use serde_json::{Map, Value};

use self::classify::{
    NormalizedToolFields, extract_normalized_tool_fields, extract_notification_text,
    extract_raw_tool_name, is_antigravity_bg_tool_name, is_background_capable_input,
    is_known_non_background_tool_name, is_manage_task_input, is_mcp_tool_call,
    is_non_background_tool_kind, resolve_task_kind, stringify_payload_text,
};
use self::parser::{
    clean_launch_output_preview, contains_ascii_case_insensitive, extract_log_name_from_obj,
    extract_validated_log_name, format_schedule_summary, has_daemon_announcement_phrase,
    has_terminal_status_word, is_one_shot_schedule_input, is_still_running_notice,
    map_tool_status_to_task_status, parse_completion_from_snippet,
    parse_running_task_ids_from_list, parse_sender_message_notifications, parse_sync_exit_code,
};

const MAX_TRACKED_BG_TOOLS: usize = 128;
const MAX_IGNORED_CALL_IDS: usize = 512;
const MAX_ANNOUNCEMENT_LINES: usize = 24;
const SESSION_LOG_TAIL_BYTES: u64 = 128 * 1024;

fn has_non_empty_text(text: Option<&str>) -> bool {
    text.is_some_and(|s| !s.trim().is_empty())
}

#[derive(Clone, Debug)]
struct TrackedAgyTool {
    tool_call_id: String,
    tool_name: String,
    task_type: BackgroundTaskType,
    command: Option<String>,
    cwd: Option<String>,
    label: Option<String>,
    summary: Option<String>,
    is_daemon: bool,
    is_one_shot_timer: bool,
    in_progress: bool,
    promoted: bool,
    task_id: Option<String>,
    log_file_name: Option<String>,
    started_at_ms: u64,
}

impl TrackedAgyTool {
    fn to_background_task(
        &self,
        task_id: String,
        status: BackgroundTaskStatus,
        settled_at_ms: Option<u64>,
        exit_code: Option<i32>,
        output_preview: Option<String>,
    ) -> BackgroundTask {
        let has_output = self.log_file_name.is_some()
            || has_non_empty_text(output_preview.as_deref())
            || has_non_empty_text(self.summary.as_deref());

        BackgroundTask {
            task_id: BackgroundTaskId::from(task_id),
            group_id: "default".to_string(),
            task_type: self.task_type,
            label: self
                .label
                .clone()
                .or_else(|| self.command.clone())
                .unwrap_or_else(|| "Background task".to_string()),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            status,
            started_at_ms: self.started_at_ms,
            settled_at_ms,
            duration_ms: settled_at_ms.map(|end| end.saturating_sub(self.started_at_ms)),
            exit_code,
            summary: self.summary.clone(),
            output_preview,
            output_file: self.log_file_name.clone(),
            parent_tool_call_id: Some(ToolCallId::from(self.tool_call_id.clone())),
            can_stop: Some(false),
            has_output: Some(has_output),
            is_daemon: Some(self.is_daemon),
            ..BackgroundTask::default()
        }
    }
}

#[derive(Clone, Debug, Default)]
struct TrackedManageTask {
    action: Option<String>,
    task_id: Option<String>,
}

struct TrackedBackgroundTask {
    task: BackgroundTask,
    is_one_shot_timer: bool,
}

#[derive(Default)]
struct SettlementDetails {
    exit_code: Option<i32>,
    output_preview: Option<String>,
    output_file: Option<String>,
}

/// Observes Antigravity ACP `session/update` notifications to detect backgrounded commands,
/// workflows, scheduled timers, in-turn handoffs, `manage_task` settlements, and completion
/// notification messages.
#[derive(Default)]
pub struct AntigravityBackgroundTaskObserver {
    tools_by_call_id: HashMap<String, TrackedAgyTool>,
    manage_tasks_by_call_id: HashMap<String, TrackedManageTask>,
    ignored_call_ids: HashSet<String>,
    known_tasks: HashMap<String, TrackedBackgroundTask>,
}

impl AntigravityBackgroundTaskObserver {
    pub fn clear(&mut self) {
        self.tools_by_call_id.clear();
        self.manage_tasks_by_call_id.clear();
        self.ignored_call_ids.clear();
        self.known_tasks.clear();
    }

    pub fn has_active_tasks(&self) -> bool {
        self.known_tasks
            .values()
            .any(|entry| entry.task.status.is_active())
    }

    #[cfg(test)]
    pub fn has_active_awaited_tasks(&self) -> bool {
        self.known_tasks
            .values()
            .any(|entry| entry.task.is_active_awaited())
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
                before.extend(
                    self.observe_model_activity()
                        .into_iter()
                        .map(ClientEvent::BackgroundTaskUpserted),
                );
            }
            "user_message_chunk" => {
                let text = extract_notification_text(update);

                if !text.is_empty() {
                    after.extend(
                        self.observe_notification_text(&text)
                            .into_iter()
                            .map(ClientEvent::BackgroundTaskUpserted),
                    );
                }
            }
            "notice" => {
                if let Some(message) = update
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    after.extend(
                        self.observe_notification_text(message)
                            .into_iter()
                            .map(ClientEvent::BackgroundTaskUpserted),
                    );
                }
            }
            "tool_call" | "tool_call_update" => {
                after.extend(self.observe_tool_update(update, normalized_events));
            }
            _ => {}
        }

        (before, after)
    }

    /// Promotes any still-running command, workflow, or scheduled monitor tool call when the
    /// assistant starts replying before the tool reports completion (in-turn background handoff).
    pub fn observe_model_activity(&mut self) -> Vec<BackgroundTask> {
        let mut promoted_tasks = Vec::new();

        let candidate_ids: Vec<String> = self
            .tools_by_call_id
            .iter()
            .filter_map(|(id, tracked)| {
                let promotable = matches!(
                    tracked.task_type,
                    BackgroundTaskType::Command
                        | BackgroundTaskType::Workflow
                        | BackgroundTaskType::Monitor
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
            let is_one_shot_timer = tracked.is_one_shot_timer;

            let task = tracked.to_background_task(
                tracked.tool_call_id.clone(),
                BackgroundTaskStatus::Running,
                None,
                None,
                None,
            );
            self.record_task(task.clone(), is_one_shot_timer);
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
        ) {
            let active_ids: Vec<String> = self
                .known_tasks
                .iter()
                .filter(|(_, entry)| entry.task.status.is_active())
                .map(|(id, _)| id.clone())
                .collect();

            for task_id in active_ids {
                if let Some(updated) = self.settle_known_task(
                    &task_id,
                    BackgroundTaskStatus::Stopped,
                    now,
                    SettlementDetails::default(),
                ) {
                    updates.push(updated);
                }
            }
        }

        for settlement in parse_task_settlement_notifications(text) {
            if !self.known_tasks.contains_key(&settlement.task_id) {
                continue;
            }

            if let Some(updated) = self.settle_known_task(
                &settlement.task_id,
                settlement.status,
                now,
                SettlementDetails {
                    exit_code: settlement.exit_code,
                    output_preview: settlement.output_preview,
                    output_file: settlement.log_file_name,
                },
            ) {
                updates.push(updated);
            }
        }

        for (sender_id, content) in parse_sender_message_notifications(text) {
            let is_active_timer = self
                .known_tasks
                .get(&sender_id)
                .is_some_and(|entry| entry.is_one_shot_timer && entry.task.status.is_active());

            if !is_active_timer || is_still_running_notice(&content) {
                continue;
            }

            let details = SettlementDetails {
                output_preview: (!content.is_empty()).then_some(content),
                ..SettlementDetails::default()
            };

            if let Some(updated) =
                self.settle_known_task(&sender_id, BackgroundTaskStatus::Completed, now, details)
            {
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
            ty: norm_kind,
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
        let structured_task_id =
            raw_out_obj.and_then(|obj| extract_str_any(obj, &["taskId", "task_id"]));
        let extracted_task_id = structured_task_id
            .clone()
            .or_else(|| extract_task_id_from_text(announcement_text));

        let extracted_log_name = raw_out_obj
            .and_then(extract_log_name_from_obj)
            .or_else(|| extract_validated_log_name(announcement_text));
        let has_explicit_bg_phrase = has_background_announcement_phrase(announcement_text);
        let has_sync_exit = norm_exit.is_some() || parse_sync_exit_code(&combined_text).is_some();

        if !self.tools_by_call_id.contains_key(&tool_call_id) {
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
                || norm_kind == Some(ToolCallType::Execute);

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

        let (tracked_promoted, tracked_task_id) = {
            let Some(tracked) = self.tools_by_call_id.get_mut(&tool_call_id) else {
                return Vec::new();
            };
            if is_terminal_tool {
                tracked.in_progress = false;
            }

            tracked.is_daemon |= daemon_announced;

            if let Some(log_name) = &extracted_log_name {
                tracked.log_file_name = Some(log_name.clone());
            }

            (tracked.promoted, tracked.task_id.clone())
        };

        let has_explicit_announcement = !has_sync_exit
            && (structured_task_id.is_some()
                || has_explicit_bg_phrase
                || (extracted_task_id.is_some() && extracted_log_name.is_some()));

        if has_explicit_announcement {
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
                .settle_known_task(
                    &task_id,
                    settled_status,
                    now_ms(),
                    SettlementDetails {
                        exit_code: norm_exit,
                        output_preview: norm_output,
                        output_file: extracted_log_name,
                    },
                )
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

        let command = input_obj
            .and_then(|obj| extract_str_any(obj, &["CommandLine", "command", "ScriptPath"]));
        let cwd = input_obj.and_then(|obj| extract_str_any(obj, &["Cwd", "cwd"]));
        let description = input_obj
            .and_then(|obj| extract_str_any(obj, &["toolSummary", "Description", "Prompt"]));

        let is_daemon = input_obj
            .and_then(|obj| obj.get("IsDaemon"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let task_kind = resolve_task_kind(lower_name, input_obj);
        let is_one_shot_timer =
            task_kind == BackgroundTaskType::Monitor && is_one_shot_schedule_input(input_obj);

        let summary = (task_kind == BackgroundTaskType::Monitor)
            .then(|| format_schedule_summary(input_obj))
            .flatten();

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
            if tracked.summary.is_none() {
                tracked.summary = summary;
            }

            tracked.is_daemon |= is_daemon;
            tracked.is_one_shot_timer |= is_one_shot_timer;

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

        self.tools_by_call_id.insert(
            tool_call_id.to_string(),
            TrackedAgyTool {
                tool_call_id: tool_call_id.to_string(),
                tool_name: lower_name.to_string(),
                task_type: task_kind,
                label: description.or_else(|| command.clone()),
                command,
                cwd,
                summary,
                is_daemon,
                is_one_shot_timer,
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
        let is_one_shot_timer = tracked.is_one_shot_timer;

        let next_status = match status {
            Some(ToolCallStatus::Cancelled) => BackgroundTaskStatus::Stopped,
            Some(ToolCallStatus::Failed) => BackgroundTaskStatus::Failed,
            _ => BackgroundTaskStatus::Running,
        };

        let settled_at_ms = (!next_status.is_active()).then_some(now_ms());

        let preview = if next_status.is_active() {
            output_text.as_deref().and_then(clean_launch_output_preview)
        } else {
            output_text.filter(|text| !text.trim().is_empty())
        };

        let task = tracked.to_background_task(
            task_id.clone(),
            next_status,
            settled_at_ms,
            exit_code,
            preview,
        );

        let mut events = Vec::new();

        if let Some(old_id) = prev_task_id
            && old_id != task_id
        {
            self.known_tasks.remove(&old_id);
            events.push(ClientEvent::BackgroundTaskRebound {
                from_task_id: BackgroundTaskId::from(old_id),
                to_task_id: BackgroundTaskId::from(task_id),
            });
        }

        self.record_task(task.clone(), is_one_shot_timer && next_status.is_active());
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
            .and_then(|obj| extract_str_any(obj, &["Action", "action"]))
            .map(|val| val.to_ascii_lowercase());
        let parsed_task_id =
            input_obj.and_then(|obj| extract_str_any(obj, &["TaskId", "taskId", "task_id"]));

        let entry = self
            .manage_tasks_by_call_id
            .entry(tool_call_id.to_string())
            .or_default();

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
                        .settle_known_task(
                            task_id,
                            BackgroundTaskStatus::Stopped,
                            now,
                            SettlementDetails::default(),
                        )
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

                    let details = SettlementDetails {
                        exit_code,
                        output_preview: (!combined.trim().is_empty()).then_some(combined.clone()),
                        output_file: extract_log_name_anywhere(&combined),
                    };

                    return self
                        .settle_known_task(task_id, parsed_status, now, details)
                        .into_iter()
                        .map(ClientEvent::BackgroundTaskUpserted)
                        .collect();
                }
            }
            Some("list") => {
                if let Some(running_ids) = parse_running_task_ids_from_list(&combined) {
                    let to_settle: Vec<String> = self
                        .known_tasks
                        .iter()
                        .filter(|(id, entry)| {
                            entry.task.status.is_active()
                                && !running_ids.contains(*id)
                                && entry.task.is_active_awaited()
                        })
                        .map(|(id, _)| id.clone())
                        .collect();

                    return to_settle
                        .into_iter()
                        .filter_map(|task_id| {
                            self.settle_known_task(
                                &task_id,
                                BackgroundTaskStatus::Completed,
                                now,
                                SettlementDetails::default(),
                            )
                        })
                        .map(ClientEvent::BackgroundTaskUpserted)
                        .collect();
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

    fn record_task(&mut self, task: BackgroundTask, is_one_shot_timer: bool) {
        let task_id = task.task_id.as_str().to_string();

        if self.known_tasks.len() >= MAX_TRACKED_BG_TOOLS
            && !self.known_tasks.contains_key(&task_id)
            && let Some(oldest) = self
                .known_tasks
                .iter()
                .find(|(_, entry)| !entry.task.status.is_active())
                .map(|(key, _)| key)
                .or_else(|| self.known_tasks.keys().next())
                .cloned()
        {
            self.known_tasks.remove(&oldest);
        }

        let keep_timer = task.status.is_active()
            && (is_one_shot_timer
                || self
                    .known_tasks
                    .get(&task_id)
                    .is_some_and(|prev| prev.is_one_shot_timer));

        self.known_tasks.insert(
            task_id,
            TrackedBackgroundTask {
                task,
                is_one_shot_timer: keep_timer,
            },
        );
    }

    fn settle_known_task(
        &mut self,
        task_id: &str,
        status: BackgroundTaskStatus,
        now: u64,
        details: SettlementDetails,
    ) -> Option<BackgroundTask> {
        let entry = self.known_tasks.get_mut(task_id)?;
        entry.is_one_shot_timer = false;
        let existing = &mut entry.task;

        if !existing.status.is_active() {
            return None;
        }

        existing.status = status;
        existing.settled_at_ms = Some(now);
        existing.duration_ms = Some(now.saturating_sub(existing.started_at_ms));
        existing.can_stop = Some(false);

        if details.exit_code.is_some() {
            existing.exit_code = details.exit_code;
        }
        if existing.output_file.is_none() && details.output_file.is_some() {
            existing.output_file = details.output_file;
        }
        if let Some(preview) = details.output_preview.filter(|s| !s.trim().is_empty()) {
            existing.output_preview = Some(preview);
        }

        existing.has_output = Some(
            existing.output_file.is_some()
                || has_non_empty_text(existing.output_preview.as_deref())
                || has_non_empty_text(existing.summary.as_deref())
                || has_non_empty_text(existing.error.as_deref()),
        );

        Some(existing.clone())
    }
}
