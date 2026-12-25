use std::collections::HashSet;

use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId, ToolCallId};
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskResourceLink, BackgroundTaskStatus, BackgroundTaskType,
};
use rusqlite::{Result as SqliteResult, Row, params};
use serde::Deserialize;

use super::query_helpers::RowCursor;
use super::{DbRead, DbWrite, now_ms, u64_to_i64};
use crate::error::StorageError;
use crate::records::StoredBackgroundTaskRecord;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackgroundTaskPayloadRef {
    task_id: BackgroundTaskId,
}

fn decode_background_task_row(row: &Row<'_>) -> SqliteResult<StoredBackgroundTaskRecord> {
    let mut c = RowCursor::new(row);
    let task_id: BackgroundTaskId = c.id()?;
    let group_id = c.text()?;
    let turn = c.u32_clamped()?;
    let task_type = BackgroundTaskType::parse(&c.text()?);
    let label = c.text()?;
    let command = c.opt_text()?;
    let cwd = c.opt_text()?;
    let status = BackgroundTaskStatus::parse(&c.text()?);
    let exit_code = c
        .next::<Option<i64>>()?
        .and_then(|value| i32::try_from(value).ok());

    let progress = c.opt_text()?;
    let summary_text = c.opt_text()?;
    let error = c.opt_text()?;
    let output_preview = c.opt_text()?;
    let output_file = c.opt_text()?;

    let links =
        c.json_array::<BackgroundTaskResourceLink>("chat_background_tasks.resource_links_json")?;
    let parent_tool_call_id = c.opt_text()?.map(ToolCallId::from);
    let parent_subagent_id = c.opt_text()?.map(SubagentId::from);
    let started_at_ms = c.u64_ms()?;
    let settled_at_ms = c.opt_u64_ms()?;
    let duration_ms = c.opt_u64_ms()?;
    let can_stop = c.bool_nonzero()?;
    let has_output = c.bool_nonzero()?;
    let updated_at_ms = c.u64_ms()?;

    let summary = BackgroundTask {
        task_id,
        group_id,
        turn,
        task_type,
        label,
        command,
        cwd,
        status,
        started_at_ms,
        settled_at_ms,
        duration_ms,
        exit_code,
        progress,
        summary: summary_text,
        error,
        output_preview,
        output_file,
        resource_links: (!links.is_empty()).then_some(links),
        parent_tool_call_id,
        parent_subagent_id,
        can_stop: Some(can_stop),
        has_output: Some(has_output),
        is_daemon: None,
    };

    Ok(StoredBackgroundTaskRecord {
        summary,
        updated_at_ms,
    })
}

impl DbRead<'_> {
    pub fn list_chat_background_tasks(
        &self,
        chat_id: &ChatId,
    ) -> Result<Vec<StoredBackgroundTaskRecord>, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT
               task_id, group_id, turn, task_kind, label, command, cwd, status, exit_code,
               progress, summary, error, output_preview, output_file, resource_links_json,
               parent_tool_call_id, parent_subagent_id, started_at_ms, settled_at_ms,
               duration_ms, can_stop, has_output, updated_at_ms
             FROM chat_background_tasks
             WHERE chat_id = ?1
             ORDER BY started_at_ms ASC, task_id ASC",
        )?;
        let rows = statement.query_map([chat_id.as_str()], decode_background_task_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }
}

impl DbWrite<'_> {
    pub fn upsert_chat_background_task(
        &mut self,
        chat_id: &ChatId,
        summary: &BackgroundTask,
        updated_at_ms: Option<u64>,
    ) -> Result<(), StorageError> {
        let updated_at = u64_to_i64(updated_at_ms.unwrap_or_else(now_ms));

        let resource_links_json = match &summary.resource_links {
            Some(links) if !links.is_empty() => Some(serde_json::to_string(links)?),
            _ => None,
        };

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO chat_background_tasks (
               chat_id, task_id, group_id, turn, task_kind, label, command, cwd,
               status, exit_code, progress, summary, error, output_preview, output_file,
               resource_links_json, parent_tool_call_id, parent_subagent_id,
               started_at_ms, settled_at_ms, duration_ms, can_stop, has_output, updated_at_ms
             )
             VALUES (
               ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
               ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24
             )
             ON CONFLICT(chat_id, task_id) DO UPDATE SET
               group_id = excluded.group_id,
               turn = excluded.turn,
               task_kind = excluded.task_kind,
               label = excluded.label,
               command = COALESCE(excluded.command, chat_background_tasks.command),
               cwd = COALESCE(excluded.cwd, chat_background_tasks.cwd),
               status = excluded.status,
               exit_code = COALESCE(excluded.exit_code, chat_background_tasks.exit_code),
               progress = COALESCE(excluded.progress, chat_background_tasks.progress),
               summary = COALESCE(excluded.summary, chat_background_tasks.summary),
               error = COALESCE(excluded.error, chat_background_tasks.error),
               output_preview = COALESCE(excluded.output_preview, chat_background_tasks.output_preview),
               output_file = COALESCE(excluded.output_file, chat_background_tasks.output_file),
               resource_links_json = COALESCE(
                 excluded.resource_links_json,
                 chat_background_tasks.resource_links_json
               ),
               parent_tool_call_id = COALESCE(
                 excluded.parent_tool_call_id,
                 chat_background_tasks.parent_tool_call_id
               ),
               parent_subagent_id = COALESCE(
                 excluded.parent_subagent_id,
                 chat_background_tasks.parent_subagent_id
               ),
               started_at_ms = excluded.started_at_ms,
               settled_at_ms = COALESCE(excluded.settled_at_ms, chat_background_tasks.settled_at_ms),
               duration_ms = COALESCE(excluded.duration_ms, chat_background_tasks.duration_ms),
               can_stop = excluded.can_stop,
               has_output = excluded.has_output,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            chat_id.as_str(),
            summary.task_id.as_str(),
            summary.group_id,
            i64::from(summary.turn),
            summary.task_type.as_str(),
            summary.label,
            summary.command.as_deref(),
            summary.cwd.as_deref(),
            summary.status.as_str(),
            summary.exit_code.map(i64::from),
            summary.progress.as_deref(),
            summary.summary.as_deref(),
            summary.error.as_deref(),
            summary.output_preview.as_deref(),
            summary.output_file.as_deref(),
            resource_links_json.as_deref(),
            summary.parent_tool_call_id.as_deref(),
            summary.parent_subagent_id.as_deref(),
            u64_to_i64(summary.started_at_ms),
            summary.settled_at_ms.map(u64_to_i64),
            summary.duration_ms.map(u64_to_i64),
            i64::from(summary.can_stop.unwrap_or(false)),
            i64::from(summary.has_output.unwrap_or(false)),
            updated_at,
        ])?;

        Ok(())
    }

    pub(super) fn clear_all_background_tasks(&mut self) -> Result<(), StorageError> {
        self.raw()
            .prepare_cached("DELETE FROM chat_background_tasks")?
            .execute([])?;
        Ok(())
    }

    pub(super) fn copy_background_tasks_for_fork(
        &mut self,
        source_chat_id: &ChatId,
        target_chat_id: &ChatId,
    ) -> Result<(), StorageError> {
        let root_payloads: Vec<String> = {
            let mut statement = self.raw().prepare_cached(
                "SELECT payload_json FROM transcript_items
                 WHERE chat_id = ?1 AND kind = 'background_task'",
            )?;
            let mapped = statement.query_map([target_chat_id.as_str()], |row| row.get(0))?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };

        if root_payloads.is_empty() {
            return Ok(());
        }

        let mut included = HashSet::new();

        for payload in root_payloads {
            if let Ok(parsed) = serde_json::from_str::<BackgroundTaskPayloadRef>(&payload) {
                included.insert(parsed.task_id);
            }
        }

        if included.is_empty() {
            return Ok(());
        }

        let mut copy_task = self.raw().prepare_cached(
            "INSERT OR REPLACE INTO chat_background_tasks (
               chat_id, task_id, group_id, turn, task_kind, label, command, cwd,
               status, exit_code, progress, summary, error, output_preview, output_file,
               resource_links_json, parent_tool_call_id, parent_subagent_id,
               started_at_ms, settled_at_ms, duration_ms, can_stop, has_output, updated_at_ms
             )
             SELECT
               ?1, task_id, group_id, turn, task_kind, label, command, cwd,
               status, exit_code, progress, summary, error, output_preview, output_file,
               resource_links_json, parent_tool_call_id, parent_subagent_id,
               started_at_ms, settled_at_ms, duration_ms, can_stop, has_output, updated_at_ms
             FROM chat_background_tasks
             WHERE chat_id = ?2 AND task_id = ?3",
        )?;

        for task_id in &included {
            copy_task.execute(params![
                target_chat_id.as_str(),
                source_chat_id.as_str(),
                task_id.as_str()
            ])?;
        }

        Ok(())
    }
}
