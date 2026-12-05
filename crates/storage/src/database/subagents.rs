use std::collections::HashSet;

use nmt_protocol::chat::{SubagentStatus, SubagentSummary, TranscriptItem};
use nmt_protocol::id::{BlobId, ChatId, HtmlRenderId, SubagentId};
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};
use serde_json::Value;

use super::transcripts::{collect_blob_ids_from_payload, collect_html_render_ids_from_payload};
use super::{SqliteDatabase, i64_to_u64, now_ms, u64_to_i64};
use crate::error::StorageError;
use crate::records::{StoredSubagentRecord, TranscriptPage};

struct RawSubagentItem {
    item_id: String,
    turn: i64,
    kind: String,
    payload_json: String,
    created_at_ms: i64,
}

fn decode_subagent_row(row: &Row<'_>) -> SqliteResult<StoredSubagentRecord> {
    let subagent_id: String = row.get(0)?;
    let parent_subagent_id: Option<String> = row.get(1)?;
    let group_id: String = row.get(2)?;
    let turn: i64 = row.get(3)?;
    let label: String = row.get(4)?;
    let agent_type: Option<String> = row.get(5)?;
    let model: Option<String> = row.get(6)?;
    let effort: Option<String> = row.get(7)?;
    let status: String = row.get(8)?;
    let tokens: Option<i64> = row.get(9)?;
    let started_at_ms: i64 = row.get(10)?;
    let settled_at_ms: Option<i64> = row.get(11)?;
    let last_message: Option<String> = row.get(12)?;
    let can_stop: i64 = row.get(13)?;
    let has_transcript: i64 = row.get(14)?;
    let updated_at_ms: i64 = row.get(15)?;

    let summary = SubagentSummary {
        subagent_id: SubagentId::from(subagent_id),
        parent_subagent_id: parent_subagent_id
            .filter(|value| !value.is_empty())
            .map(SubagentId::from),
        group_id,
        turn: turn.max(0) as u32,
        label,
        agent_type: agent_type.filter(|value| !value.is_empty()),
        model: model.filter(|value| !value.is_empty()),
        effort: effort.filter(|value| !value.is_empty()),
        status: SubagentStatus::parse(&status),
        started_at_ms: i64_to_u64(started_at_ms),
        settled_at_ms: settled_at_ms.map(i64_to_u64),
        tokens: tokens.map(i64_to_u64),
        current_operation: None,
        can_stop: Some(can_stop != 0),
        has_transcript: Some(has_transcript != 0),
    };

    Ok(StoredSubagentRecord {
        summary,
        last_message,
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

fn decode_subagent_items(rows: &[(i64, String)]) -> Vec<TranscriptItem> {
    rows.iter()
        .filter_map(|(_, payload_json)| serde_json::from_str::<TranscriptItem>(payload_json).ok())
        .collect()
}

impl SqliteDatabase {
    pub fn upsert_chat_subagent(
        &self,
        chat_id: &ChatId,
        summary: &SubagentSummary,
        last_message: Option<&str>,
        updated_at_ms: Option<u64>,
    ) -> Result<(), StorageError> {
        let updated_at = u64_to_i64(updated_at_ms.unwrap_or_else(now_ms));

        let mut statement = self.conn.prepare_cached(
            "INSERT INTO session_subagents (
               session_id, subagent_id, parent_subagent_id, group_id, turn, label,
               agent_type, model, effort, status, tokens, started_at_ms, settled_at_ms,
               last_message, can_stop, has_transcript, updated_at_ms
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
             ON CONFLICT(session_id, subagent_id) DO UPDATE SET
               parent_subagent_id = excluded.parent_subagent_id,
               group_id = excluded.group_id,
               turn = excluded.turn,
               label = excluded.label,
               agent_type = excluded.agent_type,
               model = excluded.model,
               effort = excluded.effort,
               status = excluded.status,
               tokens = excluded.tokens,
               started_at_ms = excluded.started_at_ms,
               settled_at_ms = excluded.settled_at_ms,
               last_message = COALESCE(excluded.last_message, session_subagents.last_message),
               can_stop = excluded.can_stop,
               has_transcript = excluded.has_transcript,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            chat_id.as_str(),
            summary.subagent_id.as_str(),
            summary.parent_subagent_id.as_deref(),
            summary.group_id,
            i64::from(summary.turn),
            summary.label,
            summary.agent_type.as_deref(),
            summary.model.as_deref(),
            summary.effort.as_deref(),
            summary.status.as_str(),
            summary.tokens.map(u64_to_i64),
            u64_to_i64(summary.started_at_ms),
            summary.settled_at_ms.map(u64_to_i64),
            last_message,
            i64::from(summary.can_stop.unwrap_or(false)),
            i64::from(summary.has_transcript != Some(false)),
            updated_at,
        ])?;

        Ok(())
    }

    pub fn list_chat_subagents(
        &self,
        chat_id: &ChatId,
    ) -> Result<Vec<StoredSubagentRecord>, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT
               subagent_id, parent_subagent_id, group_id, turn, label,
               agent_type, model, effort, status, tokens, started_at_ms, settled_at_ms,
               last_message, can_stop, has_transcript, updated_at_ms
             FROM session_subagents
             WHERE session_id = ?1
             ORDER BY started_at_ms ASC, subagent_id ASC",
        )?;

        let rows = statement.query_map([chat_id.as_str()], decode_subagent_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn delete_chat_subagents(&self, chat_id: &ChatId) -> Result<(), StorageError> {
        self.savepoint(|| {
            let mut items = self
                .conn
                .prepare_cached("DELETE FROM subagent_transcript_items WHERE session_id = ?1")?;

            items.execute([chat_id.as_str()])?;

            let mut summary = self
                .conn
                .prepare_cached("DELETE FROM session_subagents WHERE session_id = ?1")?;

            summary.execute([chat_id.as_str()])?;

            Ok(())
        })
    }

    pub(super) fn clear_all_subagents(&self) -> Result<(), StorageError> {
        self.conn
            .prepare_cached("DELETE FROM subagent_transcript_items")?
            .execute([])?;

        self.conn
            .prepare_cached("DELETE FROM session_subagents")?
            .execute([])?;

        Ok(())
    }

    pub fn upsert_subagent_item(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        seq: usize,
        item: &TranscriptItem,
    ) -> Result<(), StorageError> {
        let sanitized = item.without_streaming();
        let payload_json = serde_json::to_string(&sanitized)?;

        let mut statement = self.conn.prepare_cached(
            "INSERT INTO subagent_transcript_items (
               session_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(session_id, subagent_id, seq) DO UPDATE SET
               item_id = excluded.item_id,
               turn = excluded.turn,
               kind = excluded.kind,
               payload_json = excluded.payload_json,
               created_at_ms = excluded.created_at_ms",
        )?;

        statement.execute(params![
            chat_id.as_str(),
            subagent_id.as_str(),
            seq as i64,
            sanitized.id().as_str(),
            i64::from(sanitized.turn()),
            sanitized.kind_str(),
            payload_json,
            u64_to_i64(sanitized.created_at_ms()),
        ])?;

        Ok(())
    }

    pub fn replace_subagent_transcript(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        items: &[TranscriptItem],
    ) -> Result<(), StorageError> {
        self.savepoint(|| {
            let mut delete_stmt = self.conn.prepare_cached(
                "DELETE FROM subagent_transcript_items WHERE session_id = ?1 AND subagent_id = ?2",
            )?;

            delete_stmt.execute(params![chat_id.as_str(), subagent_id.as_str()])?;

            let mut insert_stmt = self.conn.prepare_cached(
                "INSERT INTO subagent_transcript_items (
                   session_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;

            for (seq, raw_item) in items.iter().enumerate() {
                let sanitized = raw_item.without_streaming();
                let payload_json = serde_json::to_string(&sanitized)?;

                insert_stmt.execute(params![
                    chat_id.as_str(),
                    subagent_id.as_str(),
                    seq as i64,
                    sanitized.id().as_str(),
                    i64::from(sanitized.turn()),
                    sanitized.kind_str(),
                    payload_json,
                    u64_to_i64(sanitized.created_at_ms()),
                ])?;
            }

            Ok(())
        })
    }

    pub fn rebind_subagent_id(
        &self,
        chat_id: &ChatId,
        from_subagent_id: &SubagentId,
        to_subagent_id: &SubagentId,
    ) -> Result<(), StorageError> {
        if from_subagent_id == to_subagent_id {
            return Ok(());
        }

        self.savepoint(|| {
            self.conn
                .prepare_cached(
                    "UPDATE session_subagents
                     SET parent_subagent_id = ?1
                     WHERE session_id = ?2 AND parent_subagent_id = ?3",
                )?
                .execute(params![
                    to_subagent_id.as_str(),
                    chat_id.as_str(),
                    from_subagent_id.as_str()
                ])?;

            let target_exists: Option<i64> = self
                .conn
                .prepare_cached(
                    "SELECT 1 FROM session_subagents
                     WHERE session_id = ?1 AND subagent_id = ?2 LIMIT 1",
                )?
                .query_row(params![chat_id.as_str(), to_subagent_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?;

            if target_exists == Some(1) {
                self.conn
                    .prepare_cached(
                        "DELETE FROM session_subagents WHERE session_id = ?1 AND subagent_id = ?2",
                    )?
                    .execute(params![chat_id.as_str(), from_subagent_id.as_str()])?;
            } else {
                self.conn
                    .prepare_cached(
                        "UPDATE session_subagents
                         SET subagent_id = ?1
                         WHERE session_id = ?2 AND subagent_id = ?3",
                    )?
                    .execute(params![
                        to_subagent_id.as_str(),
                        chat_id.as_str(),
                        from_subagent_id.as_str()
                    ])?;
            }

            let target_count: i64 = self
                .conn
                .prepare_cached(
                    "SELECT COUNT(*) FROM subagent_transcript_items
                     WHERE session_id = ?1 AND subagent_id = ?2",
                )?
                .query_row(params![chat_id.as_str(), to_subagent_id.as_str()], |row| {
                    row.get(0)
                })?;

            if target_count == 0 {
                self.conn
                    .prepare_cached(
                        "UPDATE subagent_transcript_items
                         SET subagent_id = ?1
                         WHERE session_id = ?2 AND subagent_id = ?3",
                    )?
                    .execute(params![
                        to_subagent_id.as_str(),
                        chat_id.as_str(),
                        from_subagent_id.as_str()
                    ])?;

                return Ok(());
            }

            let from_rows = self.load_raw_subagent_items(chat_id, from_subagent_id)?;

            if from_rows.is_empty() {
                return Ok(());
            }

            let to_rows = self.load_raw_subagent_items(chat_id, to_subagent_id)?;

            let mut merged = Vec::with_capacity(from_rows.len() + to_rows.len());
            let mut seen_ids = HashSet::new();

            for row in from_rows.into_iter().chain(to_rows) {
                if seen_ids.insert(row.item_id.clone()) {
                    merged.push(row);
                }
            }

            self.conn
                .prepare_cached(
                    "DELETE FROM subagent_transcript_items
                     WHERE session_id = ?1 AND subagent_id IN (?2, ?3)",
                )?
                .execute(params![
                    chat_id.as_str(),
                    from_subagent_id.as_str(),
                    to_subagent_id.as_str()
                ])?;

            let mut insert = self.conn.prepare_cached(
                "INSERT INTO subagent_transcript_items (
                   session_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;

            for (seq, row) in merged.iter().enumerate() {
                insert.execute(params![
                    chat_id.as_str(),
                    to_subagent_id.as_str(),
                    seq as i64,
                    row.item_id,
                    row.turn,
                    row.kind,
                    row.payload_json,
                    row.created_at_ms,
                ])?;
            }

            Ok(())
        })
    }

    pub(super) fn copy_subagents_for_fork(
        &self,
        source_chat_id: &ChatId,
        target_chat_id: &ChatId,
    ) -> Result<(), StorageError> {
        let root_payloads: Vec<String> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT payload_json FROM transcript_items
                 WHERE session_id = ?1 AND kind = 'subagent'",
            )?;

            let mapped = statement.query_map([target_chat_id.as_str()], |row| row.get(0))?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        if root_payloads.is_empty() {
            return Ok(());
        }

        let mut included = HashSet::new();

        for payload in root_payloads {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&payload)
                && let Some(subagent_id) = map.get("subagentId").and_then(Value::as_str)
            {
                included.insert(SubagentId::from(subagent_id));
            }
        }

        if included.is_empty() {
            return Ok(());
        }

        let all_source = self.list_chat_subagents(source_chat_id)?;

        let mut changed = true;

        while changed {
            changed = false;

            for record in &all_source {
                if let Some(parent_id) = &record.summary.parent_subagent_id
                    && included.contains(parent_id)
                    && included.insert(record.summary.subagent_id.clone())
                {
                    changed = true;
                }
            }
        }

        let mut copy_summary = self.conn.prepare_cached(
            "INSERT OR REPLACE INTO session_subagents (
               session_id, subagent_id, parent_subagent_id, group_id, turn, label,
               agent_type, model, effort, status, tokens, started_at_ms, settled_at_ms,
               last_message, can_stop, has_transcript, updated_at_ms
             )
             SELECT
               ?1, subagent_id, parent_subagent_id, group_id, turn, label,
               agent_type, model, effort, status, tokens, started_at_ms, settled_at_ms,
               last_message, can_stop, has_transcript, updated_at_ms
             FROM session_subagents
             WHERE session_id = ?2 AND subagent_id = ?3",
        )?;

        let mut copy_items = self.conn.prepare_cached(
            "INSERT OR REPLACE INTO subagent_transcript_items (
               session_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
             )
             SELECT
               ?1, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
             FROM subagent_transcript_items
             WHERE session_id = ?2 AND subagent_id = ?3
             ORDER BY seq ASC",
        )?;

        for subagent_id in &included {
            copy_summary.execute(params![
                target_chat_id.as_str(),
                source_chat_id.as_str(),
                subagent_id.as_str()
            ])?;

            copy_items.execute(params![
                target_chat_id.as_str(),
                source_chat_id.as_str(),
                subagent_id.as_str()
            ])?;
        }

        Ok(())
    }

    pub fn get_subagent_tail(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let safe_limit = page_size.max(1) as i64;
        let total_items = self.count_subagent_items(chat_id, subagent_id)?;

        if total_items == 0 {
            return Ok(TranscriptPage {
                items: Vec::new(),
                start_index: 0,
                end_index: 0,
                total_items: 0,
            });
        }

        let mut rows: Vec<(i64, String)> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT seq, payload_json FROM subagent_transcript_items
                 WHERE session_id = ?1 AND subagent_id = ?2
                 ORDER BY seq DESC
                 LIMIT ?3",
            )?;

            let mapped = statement.query_map(
                params![chat_id.as_str(), subagent_id.as_str(), safe_limit],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        rows.reverse();

        let items = decode_subagent_items(&rows);
        let start_index = total_items.saturating_sub(items.len());

        Ok(TranscriptPage {
            items,
            start_index,
            end_index: total_items,
            total_items,
        })
    }

    pub fn get_subagent_page(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        before_index: usize,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let safe_limit = page_size.max(1) as i64;
        let total_items = self.count_subagent_items(chat_id, subagent_id)?;
        let clamped_end = before_index.min(total_items);

        if clamped_end == 0 {
            return Ok(TranscriptPage {
                items: Vec::new(),
                start_index: 0,
                end_index: 0,
                total_items,
            });
        }

        let mut rows: Vec<(i64, String)> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT seq, payload_json FROM subagent_transcript_items
                 WHERE session_id = ?1 AND subagent_id = ?2 AND seq < ?3
                 ORDER BY seq DESC
                 LIMIT ?4",
            )?;

            let mapped = statement.query_map(
                params![
                    chat_id.as_str(),
                    subagent_id.as_str(),
                    clamped_end as i64,
                    safe_limit
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        rows.reverse();

        let items = decode_subagent_items(&rows);
        let start_index = clamped_end.saturating_sub(items.len());

        Ok(TranscriptPage {
            items,
            start_index,
            end_index: clamped_end,
            total_items,
        })
    }

    pub(super) fn collect_subagent_referenced_blob_ids(
        &self,
        referenced: &mut HashSet<BlobId>,
    ) -> Result<(), StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT payload_json FROM subagent_transcript_items
             WHERE kind IN ('user_message', 'assistant_message', 'tool_call')",
        )?;

        let mut rows = statement.query([])?;

        while let Some(row) = rows.next()? {
            let payload_json: String = row.get(0)?;

            collect_blob_ids_from_payload(&payload_json, referenced);
        }

        Ok(())
    }

    pub(super) fn collect_subagent_referenced_html_render_ids(
        &self,
        referenced: &mut HashSet<HtmlRenderId>,
    ) -> Result<(), StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT payload_json FROM subagent_transcript_items WHERE kind = 'tool_call'",
        )?;

        let mut rows = statement.query([])?;

        while let Some(row) = rows.next()? {
            let payload_json: String = row.get(0)?;

            collect_html_render_ids_from_payload(&payload_json, false, referenced);
        }

        Ok(())
    }

    fn count_subagent_items(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
    ) -> Result<usize, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT COUNT(*) FROM subagent_transcript_items
             WHERE session_id = ?1 AND subagent_id = ?2",
        )?;

        let count: i64 = statement
            .query_row(params![chat_id.as_str(), subagent_id.as_str()], |row| {
                row.get(0)
            })?;

        Ok(i64_to_u64(count) as usize)
    }

    fn load_raw_subagent_items(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
    ) -> Result<Vec<RawSubagentItem>, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT item_id, turn, kind, payload_json, created_at_ms
             FROM subagent_transcript_items
             WHERE session_id = ?1 AND subagent_id = ?2
             ORDER BY seq ASC",
        )?;

        let rows = statement.query_map(params![chat_id.as_str(), subagent_id.as_str()], |row| {
            Ok(RawSubagentItem {
                item_id: row.get(0)?,
                turn: row.get(1)?,
                kind: row.get(2)?,
                payload_json: row.get(3)?,
                created_at_ms: row.get(4)?,
            })
        })?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }
}
