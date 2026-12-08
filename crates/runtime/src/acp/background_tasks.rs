use std::collections::{HashMap, HashSet};

use nmt_protocol::chat::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, ToolCallKind, ToolCallStatus,
};
use nmt_protocol::id::{BackgroundTaskId, SubagentId, ToolCallId};
use serde_json::{Map, Value};

use crate::active_chat::now_ms;
use crate::agent_client::ClientEvent;

const MAX_TRACKED_BG_TOOLS: usize = 128;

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

/// Observes Antigravity ACP `session/update` notifications to detect backgrounded commands,
/// workflows, scheduled timers, in-turn handoffs, `manage_task` settlements, and completion
/// notification messages without polling the filesystem.
#[derive(Default)]
pub struct AntigravityBackgroundTaskObserver {
    tools_by_call_id: HashMap<String, TrackedAgyTool>,
    known_tasks: HashMap<String, BackgroundTask>,
    active_task_ids: HashSet<String>,
}

impl AntigravityBackgroundTaskObserver {
    pub fn clear(&mut self) {
        self.tools_by_call_id.clear();
        self.known_tasks.clear();
        self.active_task_ids.clear();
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
                if let Some(task) = self.observe_tool_update(update, normalized_events) {
                    after.push(ClientEvent::BackgroundTaskUpserted(task));
                }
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
    ) -> Option<BackgroundTask> {
        let tool_call_id = update
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?
            .to_string();

        let NormalizedToolFields {
            name: norm_name,
            kind: norm_kind,
            status: norm_status,
            output: norm_output,
            exit_code: norm_exit,
        } = extract_normalized_tool_fields(normalized_events, &tool_call_id);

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

        if lower_name == "manage_task" || is_manage_task_input(raw_input) {
            return self.handle_manage_task(
                raw_input,
                norm_status,
                norm_output.as_deref(),
                raw_output,
            );
        }

        let combined_text = stringify_payload_text(norm_output.as_deref(), raw_output);
        let raw_out_obj = raw_output.and_then(Value::as_object);

        let structured_task_id = raw_out_obj.and_then(|obj| {
            non_empty_str(obj.get("taskId")).or_else(|| non_empty_str(obj.get("task_id")))
        });

        let extracted_task_id = structured_task_id
            .clone()
            .or_else(|| extract_task_id_from_text(&combined_text));

        let extracted_log_name = raw_out_obj
            .and_then(extract_log_name_from_obj)
            .or_else(|| extract_validated_log_name(&combined_text));

        let has_explicit_bg_phrase = has_background_announcement_phrase(&combined_text);
        let has_sync_exit = norm_exit.is_some() || parse_sync_exit_code(&combined_text).is_some();

        let is_tracked_kind = is_antigravity_bg_tool_name(&lower_name)
            || self.tools_by_call_id.contains_key(&tool_call_id)
            || is_background_capable_input(raw_input)
            || norm_kind == Some(ToolCallKind::Execute)
            || (!has_sync_exit && (has_explicit_bg_phrase || extracted_task_id.is_some()));

        if !is_tracked_kind {
            return None;
        }

        self.ensure_tracked_tool(&tool_call_id, &lower_name, raw_input, norm_status);

        let is_terminal_tool = matches!(
            norm_status,
            Some(ToolCallStatus::Completed | ToolCallStatus::Failed | ToolCallStatus::Cancelled)
        );

        let daemon_announced = contains_ascii_case_insensitive(&combined_text, "daemon started");

        let (tracked_is_daemon, tracked_promoted, tracked_task_id) = {
            let tracked = self.tools_by_call_id.get_mut(&tool_call_id)?;

            if is_terminal_tool {
                tracked.in_progress = false;
            }

            if daemon_announced {
                tracked.is_daemon = true;
            }

            if let Some(log_name) = &extracted_log_name {
                tracked.log_file_name = Some(log_name.clone());
            }

            (tracked.is_daemon, tracked.promoted, tracked.task_id.clone())
        };

        let has_bg_announcement = !has_sync_exit
            && (tracked_is_daemon
                || lower_name == "schedule"
                || structured_task_id.is_some()
                || has_explicit_bg_phrase
                || extracted_task_id.is_some()
                || extracted_log_name.is_some());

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

            return self.settle_known_task(&task_id, settled_status, norm_exit, now_ms());
        }

        None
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
    ) -> Option<BackgroundTask> {
        let tracked = self.tools_by_call_id.get_mut(tool_call_id)?;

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
            task_id: BackgroundTaskId::from(task_id),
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

        self.record_task(task.clone());

        Some(task)
    }

    fn handle_manage_task(
        &mut self,
        raw_input: Option<&Value>,
        status: Option<ToolCallStatus>,
        output_text: Option<&str>,
        raw_output: Option<&Value>,
    ) -> Option<BackgroundTask> {
        if status != Some(ToolCallStatus::Completed) {
            return None;
        }

        let input_obj = raw_input.and_then(Value::as_object)?;
        let action = non_empty_str(input_obj.get("Action"))?.to_ascii_lowercase();
        let task_id = non_empty_str(input_obj.get("TaskId"))?;

        if action == "kill" {
            return self.settle_known_task(&task_id, BackgroundTaskStatus::Stopped, None, now_ms());
        }

        if action == "status" && self.known_tasks.contains_key(&task_id) {
            let combined = stringify_payload_text(output_text, raw_output);

            if parse_sync_exit_code(&combined).is_some() || has_terminal_status_word(&combined) {
                let (parsed_status, exit_code) = parse_completion_from_snippet(&combined);

                return self.settle_known_task(&task_id, parsed_status, exit_code, now_ms());
            }
        }

        None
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

fn is_manage_task_input(raw_input: Option<&Value>) -> bool {
    let Some(obj) = raw_input.and_then(Value::as_object) else {
        return false;
    };

    non_empty_str(obj.get("Action")).is_some() && non_empty_str(obj.get("TaskId")).is_some()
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
            Value::Object(_) | Value::Array(_) => {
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

fn has_background_announcement_phrase(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();

    lower.contains("running as a background task")
        || lower.contains("running in the background")
        || lower.contains("running in background")
        || lower.contains("continuing in the background")
        || lower.contains("continuing running in the background")
        || lower.contains("continues in the background")
        || lower.contains("continues running in the background")
        || lower.contains("daemon started")
}

fn is_valid_task_id_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '/' | '-')
}

fn extract_task_id_from_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();

    let mut offset = 0;

    while let Some(pos) = lower[offset..].find("task") {
        let abs = offset + pos;
        let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();

        if prev_ok {
            let after_task = &text[abs + 4..];
            let trimmed = after_task.trim_start();

            if trimmed.len() >= 2 && trimmed[..2].eq_ignore_ascii_case("id") {
                let after_id = trimmed[2..].trim_start();

                if let Some(rest) = after_id
                    .strip_prefix(':')
                    .or_else(|| after_id.strip_prefix('='))
                {
                    let candidate: String = rest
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

    None
}

fn extract_log_name_from_obj(obj: &Map<String, Value>) -> Option<String> {
    let candidate =
        non_empty_str(obj.get("logFile")).or_else(|| non_empty_str(obj.get("outputFile")))?;

    if is_valid_log_filename(&candidate) {
        return Some(candidate);
    }

    extract_validated_log_name(&candidate)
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

fn extract_validated_log_name(text: &str) -> Option<String> {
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

fn parse_sync_exit_code(text: &str) -> Option<i32> {
    let lower = text.to_ascii_lowercase();
    let marker = "command exited with code ";
    let idx = lower.find(marker)?;
    let rest = text[idx + marker.len()..].trim_start();

    let digits: String = rest
        .chars()
        .enumerate()
        .take_while(|(i, ch)| ch.is_ascii_digit() || (*i == 0 && *ch == '-'))
        .map(|(_, ch)| ch)
        .collect();

    digits.parse::<i32>().ok()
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

    ["finished", "completed", "stopped", "killed", "exited"]
        .iter()
        .any(|word| contains_word(&lower, word))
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

fn parse_task_settlement_notifications(
    text: &str,
) -> Vec<(String, BackgroundTaskStatus, Option<i32>)> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();

    let mut results = Vec::new();
    let mut offset = 0;

    while let Some(pos) = lower[offset..].find("task id ") {
        let abs = offset + pos;
        let prev_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();

        offset = abs + 8;

        if !prev_ok {
            continue;
        }

        let after_prefix = &text[offset..];
        let trimmed = after_prefix.trim_start();
        let unquoted = trimmed.strip_prefix('"').unwrap_or(trimmed);

        let task_id: String = unquoted
            .chars()
            .take_while(|ch| is_valid_task_id_char(*ch))
            .take(160)
            .collect();

        if task_id.is_empty() {
            continue;
        }

        let consumed_in_unquoted = task_id.len();
        let after_id = &unquoted[consumed_in_unquoted..];
        let after_quote = after_id.strip_prefix('"').unwrap_or(after_id);
        let after_ws = after_quote.trim_start();
        let after_ws_lower = after_ws.to_ascii_lowercase();

        let (matched_len, forced_status) = if after_ws_lower.starts_with("finished") {
            ("finished".len(), None)
        } else if after_ws_lower.starts_with("was canceled") {
            ("was canceled".len(), Some(BackgroundTaskStatus::Stopped))
        } else if after_ws_lower.starts_with("was cancelled") {
            ("was cancelled".len(), Some(BackgroundTaskStatus::Stopped))
        } else if after_ws_lower.starts_with("was killed") {
            ("was killed".len(), Some(BackgroundTaskStatus::Stopped))
        } else if after_ws_lower.starts_with("was stopped") {
            ("was stopped".len(), Some(BackgroundTaskStatus::Stopped))
        } else if after_ws_lower.starts_with("failed") {
            ("failed".len(), Some(BackgroundTaskStatus::Failed))
        } else {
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

    results
}

#[cfg(test)]
mod tests {
    use serde_json::json;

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
                        "CommandLine": "cargo test -p nmt_app",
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
}
