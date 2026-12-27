//! ACP dialect helpers and legacy dialect dispatch wrapper.

#[cfg(any(test, feature = "test-support"))]
use std::collections::BTreeMap;
#[cfg(any(test, feature = "test-support"))]
use std::sync::Arc;

use nmd_agent_core::agent_client::{ClientEvent, ClientSessionPolicy};
use nmd_agent_core::time::now_ms;
use nmd_agent_core::utils::{extract_str_any, extract_str_ref_any};
use nmd_base::id::{BackgroundTaskId, SubagentId, ToolCallId};
use nmd_protocol::chat::{BackgroundTask, BackgroundTaskStatus, BackgroundTaskType};
use serde_json::{Map, Value};
use tokio::sync::mpsc;

use crate::acp::normalize::normalize_session_update_params;
use crate::acp::subagent_dialects::normalize_opencode_child_update;
#[cfg(any(test, feature = "test-support"))]
use crate::antigravity::AntigravityDialectPlugin;
use crate::shared::acp_transport::AcpDialectHook;

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpDialect {
    Antigravity,
    OpenCode,
    Generic,
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn create_dialect_hook(
    dialect: AcpDialect,
    env_overrides: &BTreeMap<String, String>,
) -> Arc<dyn AcpDialectHook> {
    match dialect {
        AcpDialect::Antigravity => Arc::new(AntigravityDialectPlugin::new(env_overrides, None)),
        AcpDialect::OpenCode => Arc::new(OpenCodeAcpHook),
        AcpDialect::Generic => Arc::new(GenericAcpHook),
    }
}

pub(crate) fn acp_default_session_policy() -> ClientSessionPolicy {
    ClientSessionPolicy {
        auto_allows_mcp_in_auto_mode: false,
        supports_reactive_background_activity: false,
        supports_client_side_full_access_overlay: true,
        force_refresh_unsettled_subagents_on_open: false,
        awaits_background_work_after_turn: false,
        cancel_turn_stops_only_non_background_work: true,
    }
}

pub(crate) struct GenericAcpHook;

impl AcpDialectHook for GenericAcpHook {
    #[cfg(any(test, feature = "test-support"))]
    fn dialect(&self) -> AcpDialect {
        AcpDialect::Generic
    }

    fn session_policy(&self) -> ClientSessionPolicy {
        acp_default_session_policy()
    }

    fn handle_custom_notification(
        &self,
        method: &str,
        params: &Value,
        events_tx: &mpsc::UnboundedSender<ClientEvent>,
    ) -> bool {
        handle_child_update_notification(method, params, events_tx)
    }
}

pub(crate) struct OpenCodeAcpHook;

impl AcpDialectHook for OpenCodeAcpHook {
    #[cfg(any(test, feature = "test-support"))]
    fn dialect(&self) -> AcpDialect {
        AcpDialect::OpenCode
    }

    fn session_policy(&self) -> ClientSessionPolicy {
        acp_default_session_policy()
    }

    fn initialize_meta(&self) -> Option<Map<String, Value>> {
        let mut meta = Map::new();
        meta.insert(
            "opencode/child-session-updates".to_string(),
            Value::Bool(true),
        );
        Some(meta)
    }

    fn handle_custom_notification(
        &self,
        method: &str,
        params: &Value,
        events_tx: &mpsc::UnboundedSender<ClientEvent>,
    ) -> bool {
        handle_child_update_notification(method, params, events_tx)
    }
}

pub(crate) fn handle_child_update_notification(
    method: &str,
    params: &Value,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) -> bool {
    if !matches!(
        method,
        "opencode/session/child_update" | "session/child_update"
    ) {
        return false;
    }

    let inner_events = if params.get("update").is_some() {
        normalize_session_update_params(params)
    } else {
        Vec::new()
    };

    for event in normalize_opencode_child_update(params, inner_events) {
        let _ = events_tx.send(event);
    }

    true
}

/// Normalizes summary-only generic ACP background task `sessionUpdate` variants.
pub(crate) fn normalize_summary_only_acp_background_task(
    update: &Map<String, Value>,
) -> Option<BackgroundTask> {
    let default_status = match update.get("sessionUpdate").and_then(Value::as_str)? {
        "background_task_started" | "background_task_update" | "background_task_upsert" => {
            BackgroundTaskStatus::Running
        }
        "background_task_completed" => BackgroundTaskStatus::Completed,
        "background_task_failed" => BackgroundTaskStatus::Failed,
        "background_task_stopped" => BackgroundTaskStatus::Stopped,
        _ => return None,
    };

    let task_id = extract_str_any(update, &["taskId", "task_id"])?;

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
        .or_else(|| (!status.is_active()).then_some(now));

    let task_type = extract_str_ref_any(update, &["taskKind", "kind"])
        .map(BackgroundTaskType::parse)
        .unwrap_or(BackgroundTaskType::Command);
    let label =
        extract_str_any(update, &["label", "title", "command"]).unwrap_or_else(|| task_id.clone());

    Some(BackgroundTask {
        task_id: BackgroundTaskId::from(task_id),
        group_id: extract_str_any(update, &["groupId"]).unwrap_or_else(|| "default".to_string()),
        turn: update
            .get("turn")
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok())
            .unwrap_or(0),
        task_type,
        label,
        command: extract_str_any(update, &["command"]),
        cwd: extract_str_any(update, &["cwd"]),
        status,
        started_at_ms,
        settled_at_ms,
        duration_ms: settled_at_ms.map(|end| end.saturating_sub(started_at_ms)),
        exit_code: update
            .get("exitCode")
            .and_then(Value::as_i64)
            .and_then(|val| i32::try_from(val).ok()),
        progress: extract_str_any(update, &["progress"]),
        summary: extract_str_any(update, &["summary"]),
        error: extract_str_any(update, &["error"]),
        output_preview: extract_str_any(update, &["outputPreview"]),
        output_file: extract_str_any(update, &["outputFile"]),
        parent_tool_call_id: extract_str_any(update, &["parentToolCallId"]).map(ToolCallId::from),
        parent_subagent_id: extract_str_any(update, &["parentSubagentId"]).map(SubagentId::from),
        can_stop: update.get("canStop").and_then(Value::as_bool),
        has_output: update.get("hasOutput").and_then(Value::as_bool),
        is_daemon: update.get("isDaemon").and_then(Value::as_bool),
        ..BackgroundTask::default()
    })
}
