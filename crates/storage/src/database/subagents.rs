use std::collections::HashSet;

use nmt_protocol::chat::{SubagentStatus, SubagentSummary, TranscriptItem};
use nmt_protocol::id::{ChatId, SubagentId};
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};
use serde::Deserialize;
use tracing::warn;

use super::transcripts::{insert_media_refs_for_item, replace_media_refs_for_item};
use super::{SqliteDatabase, i64_to_u64, now_ms, u64_to_i64};
use crate::error::StorageError;
use crate::records::{StoredSubagentRecord, TranscriptPage};

const MEDIA_SOURCE_SUBAGENT: &str = "subagent";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubagentPayloadRef {
    subagent_id: SubagentId,
}

struct RawSubagentItem {
    item_id: String,
    turn: i64,
    kind: String,
    payload_json: String,
    created_at_ms: i64,
}

fn subagent_media_source_key(subagent_id: &SubagentId, seq: usize) -> String {
    format!("{}:{seq}", subagent_id.as_str())
}

fn subagent_media_prefix_pattern(subagent_id: &SubagentId) -> String {
    format!("{}:%", subagent_id.as_str())
}

fn decode_subagent_row(row: &Row<'_>) -> SqliteResult<StoredSubagentRecord> {
    let subagent_id: String = row.get(0)?;
    let parent_subagent_id: Option<String> = row.get(1)?;
    let turn: i64 = row.get(2)?;
    let label: String = row.get(3)?;
    let agent_type: Option<String> = row.get(4)?;
    let model: Option<String> = row.get(5)?;
    let effort: Option<String> = row.get(6)?;
    let status: String = row.get(7)?;
    let tokens: Option<i64> = row.get(8)?;
    let tool_count: Option<i64> = row.get(9)?;
    let started_at_ms: i64 = row.get(10)?;
    let settled_at_ms: Option<i64> = row.get(11)?;
    let last_message: Option<String> = row.get(12)?;
    let error: Option<String> = row.get(13)?;
    let is_background: i64 = row.get(14)?;
    let can_stop: i64 = row.get(15)?;
    let has_transcript: i64 = row.get(16)?;
    let updated_at_ms: i64 = row.get(17)?;

    let summary = SubagentSummary {
        subagent_id: SubagentId::from(subagent_id),
        parent_subagent_id: parent_subagent_id
            .filter(|value| !value.is_empty())
            .map(SubagentId::from),
        turn: turn.max(0) as u32,
        label,
        agent_type: agent_type.filter(|value| !value.is_empty()),
        model: model.filter(|value| !value.is_empty()),
        effort: effort.filter(|value| !value.is_empty()),
        status: SubagentStatus::parse(&status),
        started_at_ms: i64_to_u64(started_at_ms),
        settled_at_ms: settled_at_ms.map(i64_to_u64),
        tokens: tokens.map(i64_to_u64),
        tool_count: tool_count.map(|value| value.max(0) as u32),
        current_operation: None,
        last_message,
        error,
        is_background: is_background != 0,
        can_stop: can_stop != 0,
        has_transcript: has_transcript != 0,
    };

    Ok(StoredSubagentRecord {
        summary,
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

fn decode_subagent_items(
    chat_id: &ChatId,
    subagent_id: &SubagentId,
    rows: &[(i64, String)],
) -> Vec<TranscriptItem> {
    let mut items = Vec::with_capacity(rows.len());

    for (seq, payload_json) in rows {
        match serde_json::from_str::<TranscriptItem>(payload_json) {
            Ok(item) => items.push(item),
            Err(error) => {
                warn!(
                    chat_id = %chat_id,
                    subagent_id = %subagent_id,
                    seq = *seq,
                    %error,
                    "skipping corrupted subagent_transcript_items.payload_json"
                );
            }
        }
    }

    items
}

impl SqliteDatabase {
    pub fn upsert_chat_subagent(
        &self,
        chat_id: &ChatId,
        summary: &SubagentSummary,
        updated_at_ms: Option<u64>,
    ) -> Result<(), StorageError> {
        let updated_at = u64_to_i64(updated_at_ms.unwrap_or_else(now_ms));

        let mut statement = self.conn.prepare_cached(
            "INSERT INTO chat_subagents (
               chat_id, subagent_id, parent_subagent_id, turn, label,
               agent_type, model, effort, status, tokens, tool_count,
               started_at_ms, settled_at_ms, last_message, error,
               is_background, can_stop, has_transcript, updated_at_ms
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
             ON CONFLICT(chat_id, subagent_id) DO UPDATE SET
               parent_subagent_id = excluded.parent_subagent_id,
               turn = excluded.turn,
               label = excluded.label,
               agent_type = excluded.agent_type,
               model = excluded.model,
               effort = excluded.effort,
               status = excluded.status,
               tokens = excluded.tokens,
               tool_count = excluded.tool_count,
               started_at_ms = excluded.started_at_ms,
               settled_at_ms = excluded.settled_at_ms,
               last_message = COALESCE(excluded.last_message, chat_subagents.last_message),
               error = excluded.error,
               is_background = excluded.is_background,
               can_stop = excluded.can_stop,
               has_transcript = excluded.has_transcript,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            chat_id.as_str(),
            summary.subagent_id.as_str(),
            summary.parent_subagent_id.as_deref(),
            i64::from(summary.turn),
            summary.label,
            summary.agent_type.as_deref(),
            summary.model.as_deref(),
            summary.effort.as_deref(),
            summary.status.as_str(),
            summary.tokens.map(u64_to_i64),
            summary.tool_count.map(i64::from),
            u64_to_i64(summary.started_at_ms),
            summary.settled_at_ms.map(u64_to_i64),
            summary.last_message.as_deref(),
            summary.error.as_deref(),
            i64::from(summary.is_background),
            i64::from(summary.can_stop),
            i64::from(summary.has_transcript),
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
               subagent_id, parent_subagent_id, turn, label,
               agent_type, model, effort, status, tokens, tool_count,
               started_at_ms, settled_at_ms, last_message, error,
               is_background, can_stop, has_transcript, updated_at_ms
             FROM chat_subagents
             WHERE chat_id = ?1
             ORDER BY started_at_ms ASC, subagent_id ASC",
        )?;

        let rows = statement.query_map([chat_id.as_str()], decode_subagent_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn delete_chat_subagents(&self, chat_id: &ChatId) -> Result<(), StorageError> {
        self.savepoint(|| {
            self.conn
                .prepare_cached("DELETE FROM chat_subagents WHERE chat_id = ?1")?
                .execute([chat_id.as_str()])?;

            self.conn
                .prepare_cached(
                    "DELETE FROM transcript_media_refs
                     WHERE chat_id = ?1 AND source_kind = ?2",
                )?
                .execute(params![chat_id.as_str(), MEDIA_SOURCE_SUBAGENT])?;

            Ok(())
        })
    }

    pub(super) fn clear_all_subagents(&self) -> Result<(), StorageError> {
        self.conn
            .prepare_cached("DELETE FROM chat_subagents")?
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
        let source_key = subagent_media_source_key(subagent_id, seq);

        self.savepoint(|| {
            let mut statement = self.conn.prepare_cached(
                "INSERT INTO subagent_transcript_items (
                   chat_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(chat_id, subagent_id, seq) DO UPDATE SET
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

            replace_media_refs_for_item(
                &self.conn,
                chat_id,
                MEDIA_SOURCE_SUBAGENT,
                &source_key,
                &sanitized,
            )?;

            Ok(())
        })
    }

    pub fn replace_subagent_transcript(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        items: &[TranscriptItem],
    ) -> Result<(), StorageError> {
        let prefix = subagent_media_prefix_pattern(subagent_id);

        self.savepoint(|| {
            self.conn
                .prepare_cached(
                    "DELETE FROM subagent_transcript_items WHERE chat_id = ?1 AND subagent_id = ?2",
                )?
                .execute(params![chat_id.as_str(), subagent_id.as_str()])?;

            self.conn
                .prepare_cached(
                    "DELETE FROM transcript_media_refs
                     WHERE chat_id = ?1 AND source_kind = ?2 AND source_key LIKE ?3",
                )?
                .execute(params![chat_id.as_str(), MEDIA_SOURCE_SUBAGENT, prefix])?;

            let mut insert_stmt = self.conn.prepare_cached(
                "INSERT INTO subagent_transcript_items (
                   chat_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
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

                insert_media_refs_for_item(
                    &self.conn,
                    chat_id,
                    MEDIA_SOURCE_SUBAGENT,
                    &subagent_media_source_key(subagent_id, seq),
                    &sanitized,
                )?;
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
                    "UPDATE chat_subagents
                     SET parent_subagent_id = ?1
                     WHERE chat_id = ?2 AND parent_subagent_id = ?3",
                )?
                .execute(params![
                    to_subagent_id.as_str(),
                    chat_id.as_str(),
                    from_subagent_id.as_str()
                ])?;

            let target_exists: Option<i64> = self
                .conn
                .prepare_cached(
                    "SELECT 1 FROM chat_subagents
                     WHERE chat_id = ?1 AND subagent_id = ?2 LIMIT 1",
                )?
                .query_row(params![chat_id.as_str(), to_subagent_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?;

            if target_exists != Some(1) {
                // Composite FK ON UPDATE CASCADE rebinds subagent_transcript_items automatically.
                self.conn
                    .prepare_cached(
                        "UPDATE chat_subagents
                         SET subagent_id = ?1
                         WHERE chat_id = ?2 AND subagent_id = ?3",
                    )?
                    .execute(params![
                        to_subagent_id.as_str(),
                        chat_id.as_str(),
                        from_subagent_id.as_str()
                    ])?;

                self.rebuild_subagent_media_refs(chat_id, from_subagent_id, to_subagent_id)?;

                return Ok(());
            }

            let from_rows = self.load_raw_subagent_items(chat_id, from_subagent_id)?;
            let to_rows = self.load_raw_subagent_items(chat_id, to_subagent_id)?;

            // Deleting from chat_subagents cascades its old subagent_transcript_items.
            self.conn
                .prepare_cached(
                    "DELETE FROM chat_subagents WHERE chat_id = ?1 AND subagent_id = ?2",
                )?
                .execute(params![chat_id.as_str(), from_subagent_id.as_str()])?;

            self.conn
                .prepare_cached(
                    "DELETE FROM transcript_media_refs
                     WHERE chat_id = ?1 AND source_kind = ?2 AND source_key LIKE ?3",
                )?
                .execute(params![
                    chat_id.as_str(),
                    MEDIA_SOURCE_SUBAGENT,
                    subagent_media_prefix_pattern(from_subagent_id)
                ])?;

            if from_rows.is_empty() {
                return Ok(());
            }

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
                     WHERE chat_id = ?1 AND subagent_id = ?2",
                )?
                .execute(params![chat_id.as_str(), to_subagent_id.as_str()])?;

            self.conn
                .prepare_cached(
                    "DELETE FROM transcript_media_refs
                     WHERE chat_id = ?1 AND source_kind = ?2 AND source_key LIKE ?3",
                )?
                .execute(params![
                    chat_id.as_str(),
                    MEDIA_SOURCE_SUBAGENT,
                    subagent_media_prefix_pattern(to_subagent_id)
                ])?;

            let mut insert = self.conn.prepare_cached(
                "INSERT INTO subagent_transcript_items (
                   chat_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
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

                if let Ok(item) = serde_json::from_str::<TranscriptItem>(&row.payload_json) {
                    insert_media_refs_for_item(
                        &self.conn,
                        chat_id,
                        MEDIA_SOURCE_SUBAGENT,
                        &subagent_media_source_key(to_subagent_id, seq),
                        &item,
                    )?;
                }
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
                 WHERE chat_id = ?1 AND kind = 'subagent'",
            )?;

            let mapped = statement.query_map([target_chat_id.as_str()], |row| row.get(0))?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        if root_payloads.is_empty() {
            return Ok(());
        }

        let mut included = HashSet::new();

        for payload in root_payloads {
            if let Ok(parsed) = serde_json::from_str::<SubagentPayloadRef>(&payload) {
                included.insert(parsed.subagent_id);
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
            "INSERT OR REPLACE INTO chat_subagents (
               chat_id, subagent_id, parent_subagent_id, turn, label,
               agent_type, model, effort, status, tokens, tool_count,
               started_at_ms, settled_at_ms, last_message, error,
               is_background, can_stop, has_transcript, updated_at_ms
             )
             SELECT
               ?1, subagent_id, parent_subagent_id, turn, label,
               agent_type, model, effort, status, tokens, tool_count,
               started_at_ms, settled_at_ms, last_message, error,
               is_background, can_stop, has_transcript, updated_at_ms
             FROM chat_subagents
             WHERE chat_id = ?2 AND subagent_id = ?3",
        )?;

        let mut copy_items = self.conn.prepare_cached(
            "INSERT OR REPLACE INTO subagent_transcript_items (
               chat_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
             )
             SELECT
               ?1, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
             FROM subagent_transcript_items
             WHERE chat_id = ?2 AND subagent_id = ?3
             ORDER BY seq ASC",
        )?;

        let mut copy_refs = self.conn.prepare_cached(
            "INSERT OR IGNORE INTO transcript_media_refs (
               chat_id, source_kind, source_key, media_kind, media_id
             )
             SELECT ?1, source_kind, source_key, media_kind, media_id
             FROM transcript_media_refs
             WHERE chat_id = ?2 AND source_kind = ?3 AND source_key LIKE ?4",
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

            copy_refs.execute(params![
                target_chat_id.as_str(),
                source_chat_id.as_str(),
                MEDIA_SOURCE_SUBAGENT,
                subagent_media_prefix_pattern(subagent_id),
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
        let safe_limit = page_size.max(1);
        let fetch_limit = (safe_limit + 1) as i64;
        let total_items = self.count_subagent_items(chat_id, subagent_id)?;

        if total_items == 0 {
            return Ok(TranscriptPage {
                items: Vec::new(),
                first_seq: None,
                last_seq: None,
                has_more_before: false,
                total_items: 0,
            });
        }

        let mut rows: Vec<(i64, String)> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT seq, payload_json FROM subagent_transcript_items
                 WHERE chat_id = ?1 AND subagent_id = ?2
                 ORDER BY seq DESC
                 LIMIT ?3",
            )?;

            let mapped = statement.query_map(
                params![chat_id.as_str(), subagent_id.as_str(), fetch_limit],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        let has_more_before = rows.len() > safe_limit;

        if has_more_before {
            rows.truncate(safe_limit);
        }

        rows.reverse();

        let first_seq = rows.first().map(|(seq, _)| *seq);
        let last_seq = rows.last().map(|(seq, _)| *seq);
        let items = decode_subagent_items(chat_id, subagent_id, &rows);

        Ok(TranscriptPage {
            items,
            first_seq,
            last_seq,
            has_more_before,
            total_items,
        })
    }

    pub fn get_subagent_page_before(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        before_seq: i64,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let safe_limit = page_size.max(1);
        let fetch_limit = (safe_limit + 1) as i64;
        let total_items = self.count_subagent_items(chat_id, subagent_id)?;

        if total_items == 0 {
            return Ok(TranscriptPage {
                items: Vec::new(),
                first_seq: None,
                last_seq: None,
                has_more_before: false,
                total_items: 0,
            });
        }

        let mut rows: Vec<(i64, String)> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT seq, payload_json FROM subagent_transcript_items
                 WHERE chat_id = ?1 AND subagent_id = ?2 AND seq < ?3
                 ORDER BY seq DESC
                 LIMIT ?4",
            )?;

            let mapped = statement.query_map(
                params![
                    chat_id.as_str(),
                    subagent_id.as_str(),
                    before_seq,
                    fetch_limit
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        let has_more_before = rows.len() > safe_limit;

        if has_more_before {
            rows.truncate(safe_limit);
        }

        rows.reverse();

        let first_seq = rows.first().map(|(seq, _)| *seq);
        let last_seq = rows.last().map(|(seq, _)| *seq);
        let items = decode_subagent_items(chat_id, subagent_id, &rows);

        Ok(TranscriptPage {
            items,
            first_seq,
            last_seq,
            has_more_before,
            total_items,
        })
    }

    fn rebuild_subagent_media_refs(
        &self,
        chat_id: &ChatId,
        from_subagent_id: &SubagentId,
        to_subagent_id: &SubagentId,
    ) -> Result<(), StorageError> {
        self.conn
            .prepare_cached(
                "DELETE FROM transcript_media_refs
                 WHERE chat_id = ?1 AND source_kind = ?2 AND source_key LIKE ?3",
            )?
            .execute(params![
                chat_id.as_str(),
                MEDIA_SOURCE_SUBAGENT,
                subagent_media_prefix_pattern(from_subagent_id)
            ])?;

        let rows: Vec<(i64, String)> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT seq, payload_json FROM subagent_transcript_items
                 WHERE chat_id = ?1 AND subagent_id = ?2
                 ORDER BY seq ASC",
            )?;

            let mapped = statement
                .query_map(params![chat_id.as_str(), to_subagent_id.as_str()], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        for (seq, payload_json) in rows {
            if let Ok(item) = serde_json::from_str::<TranscriptItem>(&payload_json) {
                insert_media_refs_for_item(
                    &self.conn,
                    chat_id,
                    MEDIA_SOURCE_SUBAGENT,
                    &subagent_media_source_key(to_subagent_id, seq.max(0) as usize),
                    &item,
                )?;
            }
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
             WHERE chat_id = ?1 AND subagent_id = ?2",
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
             WHERE chat_id = ?1 AND subagent_id = ?2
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
