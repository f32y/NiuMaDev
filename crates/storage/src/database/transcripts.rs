use std::collections::HashSet;

use nmd_base::id::{BlobId, ChatId, HtmlRenderId, TranscriptItemId};
use nmd_chat_core::{
    OUTLINE_PREVIEW_MAX_CHARS, format_assistant_reply_preview, push_prompt_history_dedup,
    truncate_preview_text,
};
use nmd_protocol::chat::{ConversationOutline, OutlineEntry, TranscriptItem};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use tracing::warn;

use super::recap::{
    copy_recap_stats_prefix, delete_recap_stats_from_seq, replace_recap_stats_for_chat,
    upsert_recap_stats_for_item,
};
use super::search::{
    copy_search_docs_prefix, delete_search_docs_for_chat, delete_search_docs_from_seq,
    upsert_search_doc_for_item,
};
use super::{DbRead, DbWrite, i64_to_u64, u64_to_i64};
use crate::error::StorageError;
use crate::records::{TranscriptPage, TranscriptSlice, TranscriptSliceFilter};

pub(super) const MEDIA_SOURCE_TRANSCRIPT: &str = "transcript";
pub(super) const MEDIA_KIND_BLOB: &str = "blob";
pub(super) const MEDIA_KIND_HTML_RENDER: &str = "html_render";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutlineUserRow {
    id: String,
    turn: u32,
    #[serde(default)]
    text: String,
    #[serde(default)]
    attachments: Vec<serde_json::Value>,
    #[serde(default)]
    created_at_ms: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutlineAssistantRow {
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserPromptRow {
    #[serde(default)]
    text: String,
}

fn decode_transcript_rows(chat_id: &ChatId, rows: &[(i64, String)]) -> Vec<TranscriptItem> {
    let mut items = Vec::with_capacity(rows.len());

    for (seq, payload_json) in rows {
        match serde_json::from_str::<TranscriptItem>(payload_json) {
            Ok(item) => items.push(item),
            Err(error) => {
                warn!(
                    chat_id = %chat_id,
                    seq = *seq,
                    %error,
                    "skipping corrupted transcript_items.payload_json"
                );
            }
        }
    }

    items
}

fn decode_outline_user_row(payload_json: &str, seq: usize) -> Option<OutlineEntry> {
    let parsed: OutlineUserRow = serde_json::from_str(payload_json).ok()?;
    let preview = truncate_preview_text(&parsed.text, OUTLINE_PREVIEW_MAX_CHARS);

    let user_preview = if !preview.is_empty() {
        preview
    } else if !parsed.attachments.is_empty() {
        format!("[{} attachment(s)]", parsed.attachments.len())
    } else {
        return None;
    };

    Some(OutlineEntry {
        item_id: TranscriptItemId::from(parsed.id),
        seq,
        turn: parsed.turn,
        user_preview,
        assistant_preview: None,
        created_at_ms: parsed.created_at_ms,
    })
}

fn decode_outline_assistant_preview(payload_json: &str) -> Option<String> {
    let parsed: OutlineAssistantRow = serde_json::from_str(payload_json).ok()?;

    format_assistant_reply_preview(&parsed.text, OUTLINE_PREVIEW_MAX_CHARS)
}

pub(super) fn build_keyset_page(
    total_items: usize,
    page_size: usize,
    fetch_rows: impl FnOnce(i64) -> Result<Vec<(i64, String)>, StorageError>,
    decode: impl FnOnce(&[(i64, String)]) -> Vec<TranscriptItem>,
) -> Result<TranscriptPage, StorageError> {
    if total_items == 0 {
        return Ok(TranscriptPage {
            items: Vec::new(),
            first_seq: None,
            last_seq: None,
            has_more_before: false,
            total_items: 0,
        });
    }

    let safe_limit = page_size.max(1);

    let mut rows = fetch_rows((safe_limit + 1) as i64)?;

    let has_more_before = rows.len() > safe_limit;

    if has_more_before {
        rows.truncate(safe_limit);
    }

    rows.reverse();

    let first_seq = rows.first().map(|(seq, _)| *seq);
    let last_seq = rows.last().map(|(seq, _)| *seq);
    let items = decode(&rows);

    Ok(TranscriptPage {
        items,
        first_seq,
        last_seq,
        has_more_before,
        total_items,
    })
}

pub(super) fn replace_media_refs_for_item(
    conn: &Connection,
    chat_id: &ChatId,
    source_kind: &str,
    source_key: &str,
    item: &TranscriptItem,
) -> Result<(), StorageError> {
    conn.prepare_cached(
        "DELETE FROM transcript_media_refs
         WHERE chat_id = ?1 AND source_kind = ?2 AND source_key = ?3",
    )?
    .execute(params![chat_id.as_str(), source_kind, source_key])?;

    insert_media_refs_for_item(conn, chat_id, source_kind, source_key, item)
}

pub(super) fn insert_media_refs_for_item(
    conn: &Connection,
    chat_id: &ChatId,
    source_kind: &str,
    source_key: &str,
    item: &TranscriptItem,
) -> Result<(), StorageError> {
    let mut blob_ids = HashSet::new();
    let mut render_ids = HashSet::new();

    item.collect_blob_ids(&mut blob_ids);
    item.collect_html_render_ids(&mut render_ids);

    if blob_ids.is_empty() && render_ids.is_empty() {
        return Ok(());
    }

    let mut insert_stmt = conn.prepare_cached(
        "INSERT OR IGNORE INTO transcript_media_refs (
           chat_id, source_kind, source_key, media_kind, media_id
         ) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;

    for blob_id in blob_ids {
        insert_stmt.execute(params![
            chat_id.as_str(),
            source_kind,
            source_key,
            MEDIA_KIND_BLOB,
            blob_id.as_str(),
        ])?;
    }

    for render_id in render_ids {
        insert_stmt.execute(params![
            chat_id.as_str(),
            source_kind,
            source_key,
            MEDIA_KIND_HTML_RENDER,
            render_id.as_str(),
        ])?;
    }

    Ok(())
}

impl DbRead<'_> {
    /// Checks whether SQLite already stores exactly `expected_len` contiguous transcript items
    /// with `seq` values `0..expected_len` for `chat_id`.
    pub fn transcript_matches_contiguous_len(
        &self,
        chat_id: &ChatId,
        expected_len: usize,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT COUNT(*), MIN(seq), MAX(seq)
             FROM transcript_items
             WHERE chat_id = ?1",
        )?;

        let (count, min_seq, max_seq): (i64, Option<i64>, Option<i64>) = statement
            .query_row([chat_id.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;

        if expected_len == 0 {
            return Ok(count == 0);
        }

        let Ok(expected_count) = i64::try_from(expected_len) else {
            return Ok(false);
        };

        Ok(count == expected_count && min_seq == Some(0) && max_seq == Some(expected_count - 1))
    }

    pub fn list_referenced_blob_ids(&self) -> Result<HashSet<BlobId>, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT DISTINCT media_id FROM transcript_media_refs WHERE media_kind = ?1",
        )?;

        let mut rows = statement.query([MEDIA_KIND_BLOB])?;
        let mut referenced = HashSet::new();

        while let Some(row) = rows.next()? {
            let media_id: String = row.get(0)?;

            referenced.insert(BlobId::from(media_id));
        }

        Ok(referenced)
    }

    pub fn list_referenced_html_render_ids(&self) -> Result<HashSet<HtmlRenderId>, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT DISTINCT media_id FROM transcript_media_refs WHERE media_kind = ?1",
        )?;

        let mut rows = statement.query([MEDIA_KIND_HTML_RENDER])?;
        let mut referenced = HashSet::new();

        while let Some(row) = rows.next()? {
            let media_id: String = row.get(0)?;

            referenced.insert(HtmlRenderId::from(media_id));
        }

        Ok(referenced)
    }

    pub fn get_transcript_tail(
        &self,
        chat_id: &ChatId,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let total_items = self.count_chat_transcript_items(chat_id)?;

        build_keyset_page(
            total_items,
            page_size,
            |fetch_limit| {
                let mut stmt = self.raw().prepare_cached(
                    "SELECT seq, payload_json FROM transcript_items
                     WHERE chat_id = ?1
                     ORDER BY seq DESC
                     LIMIT ?2",
                )?;

                let mapped = stmt.query_map(params![chat_id.as_str(), fetch_limit], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;

                mapped.collect::<Result<Vec<_>, _>>().map_err(Into::into)
            },
            |rows| decode_transcript_rows(chat_id, rows),
        )
    }

    pub fn get_transcript_page_before(
        &self,
        chat_id: &ChatId,
        before_seq: i64,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let total_items = self.count_chat_transcript_items(chat_id)?;

        build_keyset_page(
            total_items,
            page_size,
            |fetch_limit| {
                let mut stmt = self.raw().prepare_cached(
                    "SELECT seq, payload_json FROM transcript_items
                     WHERE chat_id = ?1 AND seq < ?2
                     ORDER BY seq DESC
                     LIMIT ?3",
                )?;

                let mapped = stmt
                    .query_map(params![chat_id.as_str(), before_seq, fetch_limit], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;

                mapped.collect::<Result<Vec<_>, _>>().map_err(Into::into)
            },
            |rows| decode_transcript_rows(chat_id, rows),
        )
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
            items: decode_transcript_rows(chat_id, &rows),
            max_seq,
        })
    }

    pub fn get_conversation_outline(
        &self,
        chat_id: &ChatId,
    ) -> Result<Option<ConversationOutline>, StorageError> {
        let exists: Option<i64> = {
            let mut statement = self
                .raw()
                .prepare_cached("SELECT 1 FROM chats WHERE chat_id = ?1 LIMIT 1")?;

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

        let mut statement = self.raw().prepare_cached(
            "SELECT seq, kind, payload_json FROM transcript_items
             WHERE chat_id = ?1 AND kind IN ('user_message', 'assistant_message')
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

    /// Returns up to `limit` most recent non-empty user prompts for `chat_id` in chronological
    /// order (oldest to newest), collapsing consecutive duplicate prompts.
    pub fn get_recent_user_prompts(
        &self,
        chat_id: &ChatId,
        limit: usize,
    ) -> Result<Vec<String>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut statement = self.raw().prepare_cached(
            "SELECT payload_json FROM transcript_items
             WHERE chat_id = ?1 AND kind = 'user_message'
             ORDER BY seq DESC",
        )?;

        let mut rows = statement.query([chat_id.as_str()])?;
        let mut prompts = Vec::new();

        while let Some(row) = rows.next()? {
            let payload_json: String = row.get(0)?;

            let Ok(parsed) = serde_json::from_str::<UserPromptRow>(&payload_json) else {
                continue;
            };

            if push_prompt_history_dedup(&mut prompts, &parsed.text) && prompts.len() >= limit {
                break;
            }
        }

        prompts.reverse();

        Ok(prompts)
    }

    fn count_chat_transcript_items(&self, chat_id: &ChatId) -> Result<usize, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("SELECT COUNT(*) FROM transcript_items WHERE chat_id = ?1")?;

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
                let mut statement = self.raw().prepare_cached(
                    "SELECT seq FROM transcript_items WHERE chat_id = ?1 AND item_id = ?2 LIMIT 1",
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

            let mut statement = self.raw().prepare_cached(
                "SELECT seq, payload_json FROM transcript_items
                 WHERE chat_id = ?1 AND seq <= ?2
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
            let mut statement = self.raw().prepare_cached(
                "SELECT seq, payload_json FROM transcript_items
                 WHERE chat_id = ?1 AND turn <= ?2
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

        let mut statement = self.raw().prepare_cached(
            "SELECT seq, payload_json FROM transcript_items
             WHERE chat_id = ?1
             ORDER BY seq ASC",
        )?;

        let mapped =
            statement.query_map([chat_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))?;

        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }
}

impl DbWrite<'_> {
    pub fn upsert_transcript_item(
        &mut self,
        chat_id: &ChatId,
        seq: usize,
        item: &TranscriptItem,
    ) -> Result<(), StorageError> {
        let sanitized = item.without_streaming();
        let payload_json = serde_json::to_string(&sanitized)?;
        let seq_key = seq.to_string();

        self.transaction(|tx| {
            let mut statement = tx.raw().prepare_cached(
                "INSERT INTO transcript_items (
                   chat_id, seq, item_id, turn, kind, payload_json, created_at_ms
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(chat_id, seq) DO UPDATE SET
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

            replace_media_refs_for_item(
                tx.raw(),
                chat_id,
                MEDIA_SOURCE_TRANSCRIPT,
                &seq_key,
                &sanitized,
            )?;

            upsert_search_doc_for_item(tx.raw(), chat_id, seq, &sanitized)?;
            upsert_recap_stats_for_item(tx.raw(), chat_id, seq, &sanitized)?;

            Ok(())
        })
    }

    pub fn append_transcript_items(
        &mut self,
        chat_id: &ChatId,
        start_seq: usize,
        items: &[TranscriptItem],
    ) -> Result<(), StorageError> {
        if items.is_empty() {
            return Ok(());
        }

        self.transaction(|tx| {
            let mut statement = tx.raw().prepare_cached(
                "INSERT INTO transcript_items (
                   chat_id, seq, item_id, turn, kind, payload_json, created_at_ms
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(chat_id, seq) DO UPDATE SET
                   item_id = excluded.item_id,
                   turn = excluded.turn,
                   kind = excluded.kind,
                   payload_json = excluded.payload_json,
                   created_at_ms = excluded.created_at_ms",
            )?;

            for (offset, raw_item) in items.iter().enumerate() {
                let seq = start_seq + offset;
                let sanitized = raw_item.without_streaming();
                let payload_json = serde_json::to_string(&sanitized)?;

                statement.execute(params![
                    chat_id.as_str(),
                    seq as i64,
                    sanitized.id().as_str(),
                    i64::from(sanitized.turn()),
                    sanitized.kind_str(),
                    payload_json,
                    u64_to_i64(sanitized.created_at_ms()),
                ])?;

                replace_media_refs_for_item(
                    tx.raw(),
                    chat_id,
                    MEDIA_SOURCE_TRANSCRIPT,
                    &seq.to_string(),
                    &sanitized,
                )?;

                upsert_search_doc_for_item(tx.raw(), chat_id, seq, &sanitized)?;
                upsert_recap_stats_for_item(tx.raw(), chat_id, seq, &sanitized)?;
            }

            Ok(())
        })
    }

    pub fn replace_transcript(
        &mut self,
        chat_id: &ChatId,
        items: &[TranscriptItem],
    ) -> Result<(), StorageError> {
        self.transaction(|tx| {
            tx.raw()
                .prepare_cached("DELETE FROM transcript_items WHERE chat_id = ?1")?
                .execute([chat_id.as_str()])?;

            delete_search_docs_for_chat(tx.raw(), chat_id)?;

            tx.raw()
                .prepare_cached(
                    "DELETE FROM transcript_media_refs
                     WHERE chat_id = ?1 AND source_kind = ?2",
                )?
                .execute(params![chat_id.as_str(), MEDIA_SOURCE_TRANSCRIPT])?;

            let mut insert_stmt = tx.raw().prepare_cached(
                "INSERT INTO transcript_items (
                   chat_id, seq, item_id, turn, kind, payload_json, created_at_ms
                 )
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

                insert_media_refs_for_item(
                    tx.raw(),
                    chat_id,
                    MEDIA_SOURCE_TRANSCRIPT,
                    &seq.to_string(),
                    &sanitized,
                )?;

                upsert_search_doc_for_item(tx.raw(), chat_id, seq, &sanitized)?;
            }

            replace_recap_stats_for_chat(tx.raw(), chat_id, items)?;

            Ok(())
        })
    }

    /// Atomically applies incremental transcript mutations (optional tail truncation followed by
    /// targeted `seq` upserts) in a single savepoint, leaving untouched historical rows intact.
    pub fn apply_transcript_delta(
        &mut self,
        chat_id: &ChatId,
        truncate_from_seq: Option<usize>,
        upserts: &[(usize, TranscriptItem)],
    ) -> Result<(), StorageError> {
        if truncate_from_seq.is_none() && upserts.is_empty() {
            return Ok(());
        }

        self.transaction(|tx| {
            if let Some(from_seq) = truncate_from_seq {
                let from_seq_i64 = from_seq as i64;

                tx.raw()
                    .prepare_cached(
                        "DELETE FROM transcript_items WHERE chat_id = ?1 AND seq >= ?2",
                    )?
                    .execute(params![chat_id.as_str(), from_seq_i64])?;

                delete_search_docs_from_seq(tx.raw(), chat_id, from_seq_i64)?;
                delete_recap_stats_from_seq(tx.raw(), chat_id, from_seq_i64)?;

                tx.raw()
                    .prepare_cached(
                        "DELETE FROM transcript_media_refs
                         WHERE chat_id = ?1
                           AND source_kind = ?2
                           AND CAST(source_key AS INTEGER) >= ?3",
                    )?
                    .execute(params![
                        chat_id.as_str(),
                        MEDIA_SOURCE_TRANSCRIPT,
                        from_seq_i64
                    ])?;
            }

            if !upserts.is_empty() {
                let mut statement = tx.raw().prepare_cached(
                    "INSERT INTO transcript_items (
                       chat_id, seq, item_id, turn, kind, payload_json, created_at_ms
                     )
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(chat_id, seq) DO UPDATE SET
                       item_id = excluded.item_id,
                       turn = excluded.turn,
                       kind = excluded.kind,
                       payload_json = excluded.payload_json,
                       created_at_ms = excluded.created_at_ms",
                )?;

                for (seq, raw_item) in upserts {
                    let sanitized = raw_item.without_streaming();
                    let payload_json = serde_json::to_string(&sanitized)?;
                    let seq_key = seq.to_string();

                    statement.execute(params![
                        chat_id.as_str(),
                        *seq as i64,
                        sanitized.id().as_str(),
                        i64::from(sanitized.turn()),
                        sanitized.kind_str(),
                        payload_json,
                        u64_to_i64(sanitized.created_at_ms()),
                    ])?;

                    replace_media_refs_for_item(
                        tx.raw(),
                        chat_id,
                        MEDIA_SOURCE_TRANSCRIPT,
                        &seq_key,
                        &sanitized,
                    )?;

                    upsert_search_doc_for_item(tx.raw(), chat_id, *seq, &sanitized)?;
                    upsert_recap_stats_for_item(tx.raw(), chat_id, *seq, &sanitized)?;
                }
            }

            Ok(())
        })
    }

    /// Truncates transcript items at or after `from_seq` (used during rewind to avoid
    /// deleting and re-inserting all earlier untouched rows).
    pub fn truncate_transcript_from_seq(
        &mut self,
        chat_id: &ChatId,
        from_seq: i64,
    ) -> Result<usize, StorageError> {
        self.transaction(|tx| {
            let deleted = tx
                .raw()
                .prepare_cached("DELETE FROM transcript_items WHERE chat_id = ?1 AND seq >= ?2")?
                .execute(params![chat_id.as_str(), from_seq])?;

            delete_search_docs_from_seq(tx.raw(), chat_id, from_seq)?;
            delete_recap_stats_from_seq(tx.raw(), chat_id, from_seq)?;

            tx.raw()
                .prepare_cached(
                    "DELETE FROM transcript_media_refs
                     WHERE chat_id = ?1
                       AND source_kind = ?2
                       AND CAST(source_key AS INTEGER) >= ?3",
                )?
                .execute(params![chat_id.as_str(), MEDIA_SOURCE_TRANSCRIPT, from_seq])?;

            Ok(deleted)
        })
    }

    pub fn copy_transcript_prefix(
        &mut self,
        source_chat_id: &ChatId,
        target_chat_id: &ChatId,
        max_seq_inclusive: i64,
    ) -> Result<usize, StorageError> {
        if max_seq_inclusive < 0 {
            return Ok(0);
        }

        self.transaction(|tx| {
            let mut copy_items = tx.raw().prepare_cached(
                "INSERT INTO transcript_items (
                   chat_id, seq, item_id, turn, kind, payload_json, created_at_ms
                 )
                 SELECT ?1, seq, item_id, turn, kind, payload_json, created_at_ms
                 FROM transcript_items
                 WHERE chat_id = ?2 AND seq <= ?3
                 ORDER BY seq ASC",
            )?;

            let copied = copy_items.execute(params![
                target_chat_id.as_str(),
                source_chat_id.as_str(),
                max_seq_inclusive
            ])?;

            let mut copy_refs = tx.raw().prepare_cached(
                "INSERT OR IGNORE INTO transcript_media_refs (
                   chat_id, source_kind, source_key, media_kind, media_id
                 )
                 SELECT ?1, source_kind, source_key, media_kind, media_id
                 FROM transcript_media_refs
                 WHERE chat_id = ?2
                   AND source_kind = ?3
                   AND CAST(source_key AS INTEGER) <= ?4",
            )?;

            copy_refs.execute(params![
                target_chat_id.as_str(),
                source_chat_id.as_str(),
                MEDIA_SOURCE_TRANSCRIPT,
                max_seq_inclusive
            ])?;

            copy_search_docs_prefix(tx.raw(), source_chat_id, target_chat_id, max_seq_inclusive)?;
            copy_recap_stats_prefix(tx.raw(), source_chat_id, target_chat_id, max_seq_inclusive)?;

            Ok(copied)
        })
    }
}
