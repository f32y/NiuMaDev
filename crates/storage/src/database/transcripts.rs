use std::collections::HashSet;

use nmt_protocol::chat::{
    ConversationOutline, FileReference, OUTLINE_PREVIEW_MAX_CHARS, OutlineEntry, TranscriptItem,
    extract_html_render_ref_from_tool_output, format_assistant_reply_preview,
    format_user_message_preview, is_builtin_html_render_tool_name,
};
use nmt_protocol::id::{BlobId, ChatId, HtmlRenderId, TranscriptItemId};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;

use super::{SqliteDatabase, i64_to_u64, u64_to_i64};
use crate::error::StorageError;
use crate::records::{TranscriptPage, TranscriptSlice, TranscriptSliceFilter};

fn decode_transcript_rows(rows: &[(i64, String)]) -> Vec<TranscriptItem> {
    rows.iter()
        .filter_map(|(_, payload_json)| serde_json::from_str::<TranscriptItem>(payload_json).ok())
        .collect()
}

fn parse_outline_file_references(raw: Option<&Value>) -> Vec<FileReference> {
    let Some(Value::Array(entries)) = raw else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(|entry| serde_json::from_value::<FileReference>(entry.clone()).ok())
        .collect()
}

fn decode_outline_user_row(raw_json: &str, seq: usize) -> Option<OutlineEntry> {
    let parsed: Value = serde_json::from_str(raw_json).ok()?;
    let object = parsed.as_object()?;

    if object.get("kind").and_then(Value::as_str) != Some("user_message") {
        return None;
    }

    let item_id = object.get("id").and_then(Value::as_str)?;

    if item_id.is_empty() {
        return None;
    }

    let turn = object.get("turn").and_then(Value::as_u64)?;
    let text = object.get("text").and_then(Value::as_str)?;
    let attachments = object.get("attachments").and_then(Value::as_array)?;
    let created_at_ms = object.get("createdAtMs").and_then(Value::as_u64)?;
    let references = parse_outline_file_references(object.get("references"));

    Some(OutlineEntry {
        item_id: TranscriptItemId::from(item_id),
        seq,
        turn: turn as u32,
        user_preview: format_user_message_preview(
            text,
            attachments.len(),
            &references,
            OUTLINE_PREVIEW_MAX_CHARS,
        ),
        assistant_preview: None,
        created_at_ms,
    })
}

fn decode_outline_assistant_preview(raw_json: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(raw_json).ok()?;
    let object = parsed.as_object()?;

    if object.get("kind").and_then(Value::as_str) != Some("assistant_message") {
        return None;
    }

    let text = object.get("text").and_then(Value::as_str)?;

    format_assistant_reply_preview(text, OUTLINE_PREVIEW_MAX_CHARS)
}

pub(super) fn collect_blob_ids_from_payload(payload_json: &str, referenced: &mut HashSet<BlobId>) {
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(payload_json) else {
        return;
    };

    let field = match object.get("kind").and_then(Value::as_str) {
        Some("user_message") => "attachments",
        Some("assistant_message" | "tool_call") => "images",
        _ => return,
    };

    let Some(Value::Array(entries)) = object.get(field) else {
        return;
    };

    for entry in entries {
        if let Some(blob_id) = entry.get("blobId").and_then(Value::as_str)
            && !blob_id.is_empty()
        {
            referenced.insert(BlobId::from(blob_id));
        }
    }
}

pub(super) fn collect_html_render_ids_from_payload(
    payload_json: &str,
    include_output_fallback: bool,
    referenced: &mut HashSet<HtmlRenderId>,
) {
    if !payload_json.contains("\"htmlRender\"") {
        return;
    }

    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(payload_json) else {
        return;
    };

    if let Some(render_id) = object
        .get("htmlRender")
        .and_then(|value| value.get("renderId"))
        .and_then(Value::as_str)
    {
        if !render_id.is_empty() {
            referenced.insert(HtmlRenderId::from(render_id));
        }

        return;
    }

    if include_output_fallback
        && object.get("status").and_then(Value::as_str) == Some("completed")
        && let Some(name) = object.get("name").and_then(Value::as_str)
        && is_builtin_html_render_tool_name(name)
        && let Some(output_text) = object.get("outputText").and_then(Value::as_str)
        && let Some(extracted) = extract_html_render_ref_from_tool_output(output_text)
    {
        referenced.insert(extracted.render_id);
    }
}

impl SqliteDatabase {
    pub fn upsert_transcript_item(
        &self,
        chat_id: &ChatId,
        seq: usize,
        item: &TranscriptItem,
    ) -> Result<(), StorageError> {
        let sanitized = item.without_streaming();
        let payload_json = serde_json::to_string(&sanitized)?;

        let mut statement = self.conn.prepare_cached(
            "INSERT INTO transcript_items (session_id, seq, item_id, turn, kind, payload_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(session_id, seq) DO UPDATE SET
               item_id = excluded.item_id,
               turn = excluded.turn,
               kind = excluded.kind,
               payload_json = excluded.payload_json,
               created_at_ms = excluded.created_at_ms",
        )?;

        statement.execute(params![
            chat_id.as_str(),
            seq as i64,
            sanitized.id().as_str(),
            i64::from(sanitized.turn()),
            sanitized.kind_str(),
            payload_json,
            u64_to_i64(sanitized.created_at_ms()),
        ])?;

        Ok(())
    }

    pub fn replace_transcript(
        &self,
        chat_id: &ChatId,
        items: &[TranscriptItem],
    ) -> Result<(), StorageError> {
        self.savepoint(|| {
            let mut delete_stmt =
                self.conn.prepare_cached("DELETE FROM transcript_items WHERE session_id = ?1")?;

            delete_stmt.execute([chat_id.as_str()])?;

            let mut insert_stmt = self.conn.prepare_cached(
                "INSERT INTO transcript_items (session_id, seq, item_id, turn, kind, payload_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;

            for (seq, raw_item) in items.iter().enumerate() {
                let sanitized = raw_item.without_streaming();
                let payload_json = serde_json::to_string(&sanitized)?;

                insert_stmt.execute(params![
                    chat_id.as_str(),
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

    pub(super) fn copy_transcript_prefix(
        &self,
        source_chat_id: &ChatId,
        target_chat_id: &ChatId,
        max_seq_inclusive: i64,
    ) -> Result<usize, StorageError> {
        if max_seq_inclusive < 0 {
            return Ok(0);
        }

        let mut delete_stmt = self
            .conn
            .prepare_cached("DELETE FROM transcript_items WHERE session_id = ?1")?;

        delete_stmt.execute([target_chat_id.as_str()])?;

        let mut copy_stmt = self.conn.prepare_cached(
            "INSERT INTO transcript_items (session_id, seq, item_id, turn, kind, payload_json, created_at_ms)
             SELECT ?1, seq, item_id, turn, kind, payload_json, created_at_ms
             FROM transcript_items
             WHERE session_id = ?2 AND seq <= ?3
             ORDER BY seq ASC",
        )?;

        let copied = copy_stmt.execute(params![
            target_chat_id.as_str(),
            source_chat_id.as_str(),
            max_seq_inclusive
        ])?;

        Ok(copied)
    }

    pub fn clear_transcript_cache(&self) -> Result<usize, StorageError> {
        self.savepoint(|| {
            self.clear_all_subagents()?;
            self.clear_all_background_tasks()?;

            let mut statement = self.conn.prepare_cached("DELETE FROM transcript_items")?;

            let changes = statement.execute([])?;

            Ok(changes)
        })
    }

    pub fn list_referenced_blob_ids(&self) -> Result<HashSet<BlobId>, StorageError> {
        let mut referenced = HashSet::new();

        {
            let mut statement = self.conn.prepare_cached(
                "SELECT payload_json FROM transcript_items
                 WHERE kind IN ('user_message', 'assistant_message', 'tool_call')",
            )?;

            let mut rows = statement.query([])?;

            while let Some(row) = rows.next()? {
                let payload_json: String = row.get(0)?;

                collect_blob_ids_from_payload(&payload_json, &mut referenced);
            }
        }

        self.collect_subagent_referenced_blob_ids(&mut referenced)?;

        Ok(referenced)
    }

    pub fn list_referenced_html_render_ids(&self) -> Result<HashSet<HtmlRenderId>, StorageError> {
        let mut referenced = HashSet::new();

        {
            let mut statement = self.conn.prepare_cached(
                "SELECT payload_json FROM transcript_items WHERE kind = 'tool_call'",
            )?;

            let mut rows = statement.query([])?;

            while let Some(row) = rows.next()? {
                let payload_json: String = row.get(0)?;

                collect_html_render_ids_from_payload(&payload_json, true, &mut referenced);
            }
        }

        self.collect_subagent_referenced_html_render_ids(&mut referenced)?;

        Ok(referenced)
    }

    pub fn get_transcript_tail(
        &self,
        chat_id: &ChatId,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let safe_limit = page_size.max(1) as i64;
        let total_items = self.count_chat_transcript_items(chat_id)?;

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
                "SELECT seq, payload_json FROM transcript_items
                 WHERE session_id = ?1
                 ORDER BY seq DESC
                 LIMIT ?2",
            )?;

            let mapped = statement.query_map(params![chat_id.as_str(), safe_limit], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        rows.reverse();

        let items = decode_transcript_rows(&rows);
        let start_index = total_items.saturating_sub(items.len());

        Ok(TranscriptPage {
            items,
            start_index,
            end_index: total_items,
            total_items,
        })
    }

    pub fn get_transcript_page(
        &self,
        chat_id: &ChatId,
        before_index: usize,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let safe_limit = page_size.max(1) as i64;
        let total_items = self.count_chat_transcript_items(chat_id)?;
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
                "SELECT seq, payload_json FROM transcript_items
                 WHERE session_id = ?1 AND seq < ?2
                 ORDER BY seq DESC
                 LIMIT ?3",
            )?;

            let mapped = statement.query_map(
                params![chat_id.as_str(), clamped_end as i64, safe_limit],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        rows.reverse();

        let items = decode_transcript_rows(&rows);
        let start_index = clamped_end.saturating_sub(items.len());

        Ok(TranscriptPage {
            items,
            start_index,
            end_index: clamped_end,
            total_items,
        })
    }

    pub fn get_transcript_slice(
        &self,
        chat_id: &ChatId,
        filter: &TranscriptSliceFilter,
    ) -> Result<TranscriptSlice, StorageError> {
        let rows = self.query_transcript_slice_rows(chat_id, filter)?;

        let Some((last_seq, _)) = rows.last() else {
            return Ok(TranscriptSlice {
                items: Vec::new(),
                max_seq: -1,
            });
        };

        let max_seq = *last_seq;

        Ok(TranscriptSlice {
            items: decode_transcript_rows(&rows),
            max_seq,
        })
    }

    pub fn get_conversation_outline(
        &self,
        chat_id: &ChatId,
    ) -> Result<Option<ConversationOutline>, StorageError> {
        let exists: Option<i64> = {
            let mut statement = self
                .conn
                .prepare_cached("SELECT 1 FROM sessions WHERE session_id = ?1 LIMIT 1")?;

            statement
                .query_row([chat_id.as_str()], |row| row.get(0))
                .optional()?
        };

        if exists != Some(1) {
            return Ok(None);
        }

        let total_items = self.count_chat_transcript_items(chat_id)?;

        if total_items == 0 {
            return Ok(Some(ConversationOutline {
                chat_id: chat_id.clone(),
                total_items: 0,
                entries: Vec::new(),
            }));
        }

        // Stream in descending seq order using idx_transcript_session_kind_seq so only
        // the latest non-empty assistant reply per turn gets parsed.
        let mut statement = self.conn.prepare_cached(
            "SELECT seq, kind, payload_json FROM transcript_items
             WHERE session_id = ?1 AND kind IN ('user_message', 'assistant_message')
             ORDER BY seq DESC",
        )?;

        let mut rows = statement.query([chat_id.as_str()])?;
        let mut entries = Vec::new();
        let mut latest_assistant_preview: Option<String> = None;

        while let Some(row) = rows.next()? {
            let seq = i64_to_u64(row.get(0)?) as usize;
            let kind: String = row.get(1)?;
            let payload_json: String = row.get(2)?;

            if kind == "assistant_message" {
                if latest_assistant_preview.is_none() {
                    latest_assistant_preview = decode_outline_assistant_preview(&payload_json);
                }

                continue;
            }

            if kind != "user_message" {
                continue;
            }

            if let Some(mut entry) = decode_outline_user_row(&payload_json, seq) {
                entry.assistant_preview = latest_assistant_preview.take();

                entries.push(entry);
            }
        }

        entries.reverse();

        Ok(Some(ConversationOutline {
            chat_id: chat_id.clone(),
            total_items,
            entries,
        }))
    }

    fn count_chat_transcript_items(&self, chat_id: &ChatId) -> Result<usize, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM transcript_items WHERE session_id = ?1")?;

        let count: i64 = statement.query_row([chat_id.as_str()], |row| row.get(0))?;

        Ok(i64_to_u64(count) as usize)
    }

    fn query_transcript_slice_rows(
        &self,
        chat_id: &ChatId,
        filter: &TranscriptSliceFilter,
    ) -> Result<Vec<(i64, String)>, StorageError> {
        if let Some(through_item_id) = &filter.through_item_id {
            let target_seq: Option<i64> = {
                let mut statement = self.conn.prepare_cached(
                    "SELECT seq FROM transcript_items WHERE session_id = ?1 AND item_id = ?2 LIMIT 1",
                )?;

                statement
                    .query_row(params![chat_id.as_str(), through_item_id.as_str()], |row| {
                        row.get(0)
                    })
                    .optional()?
            };

            let Some(seq) = target_seq else {
                return Ok(Vec::new());
            };

            let mut statement = self.conn.prepare_cached(
                "SELECT seq, payload_json FROM transcript_items
                 WHERE session_id = ?1 AND seq <= ?2
                 ORDER BY seq ASC",
            )?;

            let mapped = statement.query_map(params![chat_id.as_str(), seq], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;

            return mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(StorageError::from);
        }

        if let Some(max_turn) = filter.max_turn {
            let mut statement = self.conn.prepare_cached(
                "SELECT seq, payload_json FROM transcript_items
                 WHERE session_id = ?1 AND turn <= ?2
                 ORDER BY seq ASC",
            )?;

            let mapped = statement
                .query_map(params![chat_id.as_str(), i64::from(max_turn)], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;

            return mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(StorageError::from);
        }

        let mut statement = self.conn.prepare_cached(
            "SELECT seq, payload_json FROM transcript_items
             WHERE session_id = ?1
             ORDER BY seq ASC",
        )?;

        let mapped =
            statement.query_map([chat_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))?;

        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }
}
