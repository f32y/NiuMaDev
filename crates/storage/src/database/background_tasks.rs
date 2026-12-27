use std::collections::HashSet;

use nmd_base::id::{BackgroundTaskId, ChatId};
use nmd_protocol::chat::BackgroundTask;
use rusqlite::types::Type;
use rusqlite::{Error as SqlError, OptionalExtension, Result as SqliteResult, Row, params};
use serde::Deserialize;

use crate::database::query_helpers::RowCursor;
use crate::database::{DbRead, DbWrite, now_ms, u64_to_i64};
use crate::error::StorageError;
use crate::records::StoredBackgroundTaskRecord;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackgroundTaskPayloadRef {
    task_id: BackgroundTaskId,
}

fn decode_background_task_row(row: &Row<'_>) -> SqliteResult<StoredBackgroundTaskRecord> {
    let mut c = RowCursor::new(row);
    let payload_json = c.text()?;
    let updated_at_ms = c.u64_ms()?;
    let summary: BackgroundTask = serde_json::from_str(&payload_json)
        .map_err(|err| SqlError::FromSqlConversionFailure(0, Type::Text, Box::new(err)))?;

    Ok(StoredBackgroundTaskRecord {
        summary,
        updated_at_ms,
    })
}

fn merge_background_task(prev: BackgroundTask, incoming: &BackgroundTask) -> BackgroundTask {
    let mut merged = incoming.clone();
    merged.command = merged.command.or(prev.command);
    merged.cwd = merged.cwd.or(prev.cwd);
    merged.exit_code = merged.exit_code.or(prev.exit_code);
    merged.progress = merged.progress.or(prev.progress);
    merged.summary = merged.summary.or(prev.summary);
    merged.error = merged.error.or(prev.error);
    merged.output_preview = merged.output_preview.or(prev.output_preview);
    merged.output_file = merged.output_file.or(prev.output_file);

    if merged.resource_links.as_ref().is_none_or(Vec::is_empty) {
        merged.resource_links = prev.resource_links;
    }

    merged.parent_tool_call_id = merged.parent_tool_call_id.or(prev.parent_tool_call_id);
    merged.parent_subagent_id = merged.parent_subagent_id.or(prev.parent_subagent_id);
    merged.settled_at_ms = merged.settled_at_ms.or(prev.settled_at_ms);
    merged.duration_ms = merged.duration_ms.or(prev.duration_ms);
    merged.is_daemon = merged.is_daemon.or(prev.is_daemon);

    merged
}

impl DbRead<'_> {
    pub fn list_chat_background_tasks(
        &self,
        chat_id: &ChatId,
    ) -> Result<Vec<StoredBackgroundTaskRecord>, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT payload_json, updated_at_ms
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

        let existing_json: Option<String> = self
            .raw()
            .prepare_cached(
                "SELECT payload_json FROM chat_background_tasks
                 WHERE chat_id = ?1 AND task_id = ?2",
            )?
            .query_row(params![chat_id.as_str(), summary.task_id.as_str()], |row| {
                row.get(0)
            })
            .optional()?;

        let merged = match existing_json.and_then(|raw| serde_json::from_str(&raw).ok()) {
            Some(prev) => merge_background_task(prev, summary),
            None => summary.clone(),
        };

        let payload_json = serde_json::to_string(&merged)?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO chat_background_tasks (
               chat_id, task_id, started_at_ms, payload_json, updated_at_ms
             )
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(chat_id, task_id) DO UPDATE SET
               started_at_ms = excluded.started_at_ms,
               payload_json = excluded.payload_json,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            chat_id.as_str(),
            merged.task_id.as_str(),
            u64_to_i64(merged.started_at_ms),
            payload_json,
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
               chat_id, task_id, started_at_ms, payload_json, updated_at_ms
             )
             SELECT ?1, task_id, started_at_ms, payload_json, updated_at_ms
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
