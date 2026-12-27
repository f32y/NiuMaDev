use std::collections::HashSet;
use std::hash::Hash;

use nmd_base::id::{BlobId, ChatId, HtmlRenderId, TranscriptItemId};
use nmd_chat_core::{
    OUTLINE_PREVIEW_MAX_CHARS, PersistencePlan, format_assistant_reply_preview,
    format_user_message_preview_with_replies, push_prompt_history_dedup_with_replies,
};
use nmd_protocol::chat::{
    AsyncQuestionAnswer, ConversationOutline, FileReference, OutlineEntry, TranscriptItem,
};
use rusqlite::{Connection, Params, params};
use serde::Deserialize;
use tracing::warn;

use crate::database::query_helpers::{
    exec_cached, exists_cached, query_all, query_collect, query_opt_scalar, query_row_cached,
    query_scalar,
};
use crate::database::recap::{
    copy_recap_stats_prefix, delete_recap_stats_from_seq, replace_recap_stats_for_chat,
    upsert_recap_stats_for_item,
};
use crate::database::search::{
    copy_search_docs_prefix, delete_search_docs_for_chat, delete_search_docs_from_seq,
    upsert_search_doc_for_item,
};
use crate::database::{DbRead, DbWrite, i64_to_u64, u64_to_i64};
use crate::error::StorageError;
use crate::records::{
    TranscriptPage, TranscriptSlice, TranscriptSliceFilter, TranscriptStorageTarget,
};

pub(super) const MEDIA_SOURCE_TRANSCRIPT: &str = "transcript";
pub(super) const MEDIA_KIND_BLOB: &str = "blob";
pub(super) const MEDIA_KIND_HTML_RENDER: &str = "html_render";

const UPSERT_TRANSCRIPT_ITEM_SQL: &str = "INSERT INTO transcript_items (
   chat_id, seq, item_id, turn, kind, payload_json, created_at_ms
 )
 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
 ON CONFLICT(chat_id, seq) DO UPDATE SET
   item_id = excluded.item_id,
   turn = excluded.turn,
   kind = excluded.kind,
   payload_json = excluded.payload_json,
   created_at_ms = excluded.created_at_ms";

fn upsert_transcript_item_tx(
    conn: &Connection,
    chat_id: &ChatId,
    seq: usize,
    raw_item: &TranscriptItem,
) -> Result<(), StorageError> {
    let sanitized = raw_item.without_streaming();
    let payload_json = serde_json::to_string(&sanitized)?;
    let seq_key = seq.to_string();

    exec_cached(
        conn,
        UPSERT_TRANSCRIPT_ITEM_SQL,
        params![
            chat_id.as_str(),
            seq as i64,
            sanitized.id().as_str(),
            i64::from(sanitized.turn()),
            sanitized.kind_str(),
            payload_json,
            u64_to_i64(sanitized.created_at_ms()),
        ],
    )?;

    replace_media_refs_for_item(conn, chat_id, MEDIA_SOURCE_TRANSCRIPT, &seq_key, &sanitized)?;
    upsert_search_doc_for_item(conn, chat_id, seq, &sanitized)?;

    upsert_recap_stats_for_item(conn, chat_id, seq, &sanitized)
}

fn delete_transcript_from_seq_tx(
    conn: &Connection,
    chat_id: &ChatId,
    from_seq: i64,
) -> Result<usize, StorageError> {
    let deleted = exec_cached(
        conn,
        "DELETE FROM transcript_items WHERE chat_id = ?1 AND seq >= ?2",
        params![chat_id.as_str(), from_seq],
    )?;

    delete_search_docs_from_seq(conn, chat_id, from_seq)?;
    delete_recap_stats_from_seq(conn, chat_id, from_seq)?;

    exec_cached(
        conn,
        "DELETE FROM transcript_media_refs
         WHERE chat_id = ?1
           AND source_kind = ?2
           AND CAST(source_key AS INTEGER) >= ?3",
        params![chat_id.as_str(), MEDIA_SOURCE_TRANSCRIPT, from_seq],
    )?;

    Ok(deleted)
}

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
    references: Option<Vec<FileReference>>,
    #[serde(default)]
    async_question_replies: Option<Vec<AsyncQuestionAnswer>>,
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
    #[serde(default)]
    async_question_replies: Option<Vec<AsyncQuestionAnswer>>,
}

pub(super) fn decode_transcript_payload_row(
    seq: i64,
    payload_json: &str,
    on_corrupt: &mut impl FnMut(i64, serde_json::Error),
) -> Option<TranscriptItem> {
    match serde_json::from_str::<TranscriptItem>(payload_json) {
        Ok(item) => Some(item),
        Err(error) => {
            on_corrupt(seq, error);
            None
        }
    }
}

pub(super) fn decode_transcript_payload_rows(
    rows: &[(i64, String)],
    mut on_corrupt: impl FnMut(i64, serde_json::Error),
) -> Vec<TranscriptItem> {
    let mut items = Vec::with_capacity(rows.len());

    for (seq, payload_json) in rows {
        if let Some(item) = decode_transcript_payload_row(*seq, payload_json, &mut on_corrupt) {
            items.push(item);
        }
    }

    items
}

pub(super) fn query_seq_payload_rows(
    conn: &Connection,
    sql: &str,
    params: impl Params,
) -> Result<Vec<(i64, String)>, StorageError> {
    query_all(conn, sql, params, |row| Ok((row.get(0)?, row.get(1)?)))
}

fn decode_transcript_row(chat_id: &ChatId, seq: i64, payload_json: &str) -> Option<TranscriptItem> {
    decode_transcript_payload_row(seq, payload_json, &mut |bad_seq, error| {
        warn!(
            chat_id = %chat_id,
            seq = bad_seq,
            %error,
            "skipping corrupted transcript_items.payload_json"
        );
    })
}

fn decode_transcript_rows(chat_id: &ChatId, rows: &[(i64, String)]) -> Vec<TranscriptItem> {
    decode_transcript_payload_rows(rows, |seq, error| {
        warn!(
            chat_id = %chat_id,
            seq,
            %error,
            "skipping corrupted transcript_items.payload_json"
        );
    })
}

fn decode_outline_user_row(payload_json: &str, seq: usize) -> Option<OutlineEntry> {
    let parsed: OutlineUserRow = serde_json::from_str(payload_json).ok()?;

    let user_preview = format_user_message_preview_with_replies(
        &parsed.text,
        parsed.async_question_replies.as_deref(),
        parsed.attachments.len(),
        parsed.references.as_deref().unwrap_or(&[]),
        OUTLINE_PREVIEW_MAX_CHARS,
    );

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
    total_rows: usize,
    initial_before_seq: Option<i64>,
    page_size: usize,
    mut fetch_rows: impl FnMut(Option<i64>, i64) -> Result<Vec<(i64, String)>, StorageError>,
    mut decode_row: impl FnMut(i64, &str) -> Option<TranscriptItem>,
) -> Result<TranscriptPage, StorageError> {
    if total_rows == 0 {
        return Ok(TranscriptPage {
            items: Vec::new(),
            first_seq: None,
            last_seq: None,
            has_more_before: false,
            total_items: 0,
        });
    }

    let safe_limit = page_size.max(1);
    let mut cursor = initial_before_seq;
    let mut decoded_desc: Vec<(i64, TranscriptItem)> = Vec::with_capacity(safe_limit);
    let mut has_more_before = false;
    let mut corrupt_skipped: usize = 0;
    let mut is_first_batch = true;

    loop {
        let remaining_needed = safe_limit.saturating_sub(decoded_desc.len());

        let fetch_limit = if is_first_batch {
            remaining_needed + 1
        } else {
            (remaining_needed + 1).max(safe_limit.min(32))
        } as i64;

        is_first_batch = false;

        let batch = fetch_rows(cursor, fetch_limit)?;

        if batch.is_empty() {
            break;
        }

        let exhausted = (batch.len() as i64) < fetch_limit;
        let mut oldest_batch_seq: Option<i64> = None;

        for (seq, payload_json) in &batch {
            oldest_batch_seq = Some(*seq);

            if let Some(item) = decode_row(*seq, payload_json) {
                if decoded_desc.len() < safe_limit {
                    decoded_desc.push((*seq, item));
                } else {
                    has_more_before = true;
                    break;
                }
            } else {
                corrupt_skipped += 1;
            }
        }

        if has_more_before || exhausted {
            break;
        }

        let Some(next_cursor) = oldest_batch_seq else {
            break;
        };

        if cursor.is_some_and(|prev| next_cursor >= prev) {
            break;
        }

        cursor = Some(next_cursor);
    }

    decoded_desc.reverse();
    let first_seq = decoded_desc.first().map(|(seq, _)| *seq);
    let last_seq = decoded_desc.last().map(|(seq, _)| *seq);
    let items: Vec<TranscriptItem> = decoded_desc.into_iter().map(|(_, item)| item).collect();
    let total_items = total_rows.saturating_sub(corrupt_skipped).max(items.len());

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
    exec_cached(
        conn,
        "DELETE FROM transcript_media_refs
         WHERE chat_id = ?1 AND source_kind = ?2 AND source_key = ?3",
        params![chat_id.as_str(), source_kind, source_key],
    )?;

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
        let (count, min_seq, max_seq): (i64, Option<i64>, Option<i64>) = query_row_cached(
            self.raw(),
            "SELECT COUNT(*), MIN(seq), MAX(seq) FROM transcript_items WHERE chat_id = ?1",
            [chat_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        if expected_len == 0 {
            return Ok(count == 0);
        }
        let Ok(expected_count) = i64::try_from(expected_len) else {
            return Ok(false);
        };

        Ok(count == expected_count && min_seq == Some(0) && max_seq == Some(expected_count - 1))
    }

    fn list_referenced_media_ids<Id: From<String> + Eq + Hash>(
        &self,
        media_kind: &str,
    ) -> Result<HashSet<Id>, StorageError> {
        query_collect(
            self.raw(),
            "SELECT DISTINCT media_id FROM transcript_media_refs WHERE media_kind = ?1",
            [media_kind],
            |row| Ok(Id::from(row.get::<_, String>(0)?)),
        )
    }

    pub fn list_referenced_blob_ids(&self) -> Result<HashSet<BlobId>, StorageError> {
        self.list_referenced_media_ids(MEDIA_KIND_BLOB)
    }

    pub fn list_referenced_html_render_ids(&self) -> Result<HashSet<HtmlRenderId>, StorageError> {
        self.list_referenced_media_ids(MEDIA_KIND_HTML_RENDER)
    }

    pub fn load_transcript_page(
        &self,
        target: TranscriptStorageTarget<'_>,
        before_seq: Option<i64>,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        match target {
            TranscriptStorageTarget::Main(chat_id) => {
                self.get_transcript_page(chat_id, before_seq, page_size)
            }
            TranscriptStorageTarget::Subagent {
                chat_id,
                subagent_id,
            } => self.get_subagent_page(chat_id, subagent_id, before_seq, page_size),
        }
    }

    /// Returns the earliest `seq` in `transcript_items` belonging to `turn >= target_turn`.
    pub fn find_first_seq_for_turn(
        &self,
        chat_id: &ChatId,
        target_turn: u32,
    ) -> Result<Option<usize>, StorageError> {
        let seq: Option<i64> = query_scalar(
            self.raw(),
            "SELECT MIN(seq) FROM transcript_items
             WHERE chat_id = ?1 AND turn >= ?2",
            params![chat_id.as_str(), i64::from(target_turn)],
        )?;

        Ok(seq.map(|value| i64_to_u64(value) as usize))
    }

    pub fn get_transcript_tail(
        &self,
        chat_id: &ChatId,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        self.get_transcript_page(chat_id, None, page_size)
    }

    pub fn get_transcript_page_before(
        &self,
        chat_id: &ChatId,
        before_seq: i64,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        self.get_transcript_page(chat_id, Some(before_seq), page_size)
    }

    fn get_transcript_page(
        &self,
        chat_id: &ChatId,
        before_seq: Option<i64>,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let total_items = self.count_chat_transcript_items(chat_id)?;

        build_keyset_page(
            total_items,
            before_seq,
            page_size,
            |cursor, fetch_limit| match cursor {
                Some(seq) => query_seq_payload_rows(
                    self.raw(),
                    "SELECT seq, payload_json FROM transcript_items
                     WHERE chat_id = ?1 AND seq < ?2
                     ORDER BY seq DESC LIMIT ?3",
                    params![chat_id.as_str(), seq, fetch_limit],
                ),
                None => query_seq_payload_rows(
                    self.raw(),
                    "SELECT seq, payload_json FROM transcript_items
                     WHERE chat_id = ?1
                     ORDER BY seq DESC LIMIT ?2",
                    params![chat_id.as_str(), fetch_limit],
                ),
            },
            |seq, payload_json| decode_transcript_row(chat_id, seq, payload_json),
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

        Ok(TranscriptSlice {
            items: decode_transcript_rows(chat_id, &rows),
            max_seq: *last_seq,
        })
    }

    pub fn get_conversation_outline(
        &self,
        chat_id: &ChatId,
    ) -> Result<Option<ConversationOutline>, StorageError> {
        if !exists_cached(
            self.raw(),
            "SELECT 1 FROM chats WHERE chat_id = ?1 LIMIT 1",
            [chat_id.as_str()],
        )? {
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
            if push_prompt_history_dedup_with_replies(
                &mut prompts,
                &parsed.text,
                parsed.async_question_replies.as_deref(),
            ) && prompts.len() >= limit
            {
                break;
            }
        }

        prompts.reverse();

        Ok(prompts)
    }

    fn count_chat_transcript_items(&self, chat_id: &ChatId) -> Result<usize, StorageError> {
        let count: i64 = query_scalar(
            self.raw(),
            "SELECT COUNT(*) FROM transcript_items WHERE chat_id = ?1",
            [chat_id.as_str()],
        )?;
        Ok(i64_to_u64(count) as usize)
    }

    fn query_transcript_slice_rows(
        &self,
        chat_id: &ChatId,
        filter: &TranscriptSliceFilter,
    ) -> Result<Vec<(i64, String)>, StorageError> {
        if let Some(through_item_id) = &filter.through_item_id {
            let Some(seq): Option<i64> = query_opt_scalar(
                self.raw(),
                "SELECT seq FROM transcript_items WHERE chat_id = ?1 AND item_id = ?2 LIMIT 1",
                params![chat_id.as_str(), through_item_id.as_str()],
            )?
            else {
                return Ok(Vec::new());
            };

            return query_seq_payload_rows(
                self.raw(),
                "SELECT seq, payload_json FROM transcript_items
                 WHERE chat_id = ?1 AND seq <= ?2
                 ORDER BY seq ASC",
                params![chat_id.as_str(), seq],
            );
        }

        if let Some(max_turn) = filter.max_turn {
            return query_seq_payload_rows(
                self.raw(),
                "SELECT seq, payload_json FROM transcript_items
                 WHERE chat_id = ?1 AND turn <= ?2
                 ORDER BY seq ASC",
                params![chat_id.as_str(), i64::from(max_turn)],
            );
        }

        query_seq_payload_rows(
            self.raw(),
            "SELECT seq, payload_json FROM transcript_items
             WHERE chat_id = ?1
             ORDER BY seq ASC",
            [chat_id.as_str()],
        )
    }
}

impl DbWrite<'_> {
    pub fn upsert_transcript_item(
        &mut self,
        chat_id: &ChatId,
        seq: usize,
        item: &TranscriptItem,
    ) -> Result<(), StorageError> {
        self.transaction(|tx| upsert_transcript_item_tx(tx.raw(), chat_id, seq, item))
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
            for (offset, raw_item) in items.iter().enumerate() {
                upsert_transcript_item_tx(tx.raw(), chat_id, start_seq + offset, raw_item)?;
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
            exec_cached(
                tx.raw(),
                "DELETE FROM transcript_items WHERE chat_id = ?1",
                [chat_id.as_str()],
            )?;

            delete_search_docs_for_chat(tx.raw(), chat_id)?;

            exec_cached(
                tx.raw(),
                "DELETE FROM transcript_media_refs WHERE chat_id = ?1 AND source_kind = ?2",
                params![chat_id.as_str(), MEDIA_SOURCE_TRANSCRIPT],
            )?;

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

            replace_recap_stats_for_chat(tx.raw(), chat_id, items)
        })
    }

    /// Applies a [`PersistencePlan`] to either a main chat or a subagent transcript table.
    pub fn apply_persistence_plan(
        &mut self,
        target: TranscriptStorageTarget<'_>,
        plan: &PersistencePlan,
    ) -> Result<(), StorageError> {
        match (target, plan) {
            (_, PersistencePlan::NoChange) => Ok(()),
            (TranscriptStorageTarget::Main(chat_id), PersistencePlan::FullReplace(items)) => {
                self.replace_transcript(chat_id, items)
            }
            (
                TranscriptStorageTarget::Main(chat_id),
                PersistencePlan::Incremental {
                    truncate_from_seq,
                    upserts,
                },
            ) => self.apply_transcript_delta(chat_id, *truncate_from_seq, upserts),
            (
                TranscriptStorageTarget::Subagent {
                    chat_id,
                    subagent_id,
                },
                PersistencePlan::FullReplace(items),
            ) => self.replace_subagent_transcript(chat_id, subagent_id, items),
            (
                TranscriptStorageTarget::Subagent {
                    chat_id,
                    subagent_id,
                },
                PersistencePlan::Incremental {
                    truncate_from_seq,
                    upserts,
                },
            ) => self.apply_subagent_transcript_delta(
                chat_id,
                subagent_id,
                *truncate_from_seq,
                upserts,
            ),
        }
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
                delete_transcript_from_seq_tx(tx.raw(), chat_id, from_seq as i64)?;
            }

            for (seq, raw_item) in upserts {
                upsert_transcript_item_tx(tx.raw(), chat_id, *seq, raw_item)?;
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
        self.transaction(|tx| delete_transcript_from_seq_tx(tx.raw(), chat_id, from_seq))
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
            let copied = exec_cached(
                tx.raw(),
                "INSERT INTO transcript_items (
                   chat_id, seq, item_id, turn, kind, payload_json, created_at_ms
                 )
                 SELECT ?1, seq, item_id, turn, kind, payload_json, created_at_ms
                 FROM transcript_items
                 WHERE chat_id = ?2 AND seq <= ?3
                 ORDER BY seq ASC",
                params![
                    target_chat_id.as_str(),
                    source_chat_id.as_str(),
                    max_seq_inclusive,
                ],
            )?;

            exec_cached(
                tx.raw(),
                "INSERT OR IGNORE INTO transcript_media_refs (
                   chat_id, source_kind, source_key, media_kind, media_id
                 )
                 SELECT ?1, source_kind, source_key, media_kind, media_id
                 FROM transcript_media_refs
                 WHERE chat_id = ?2
                   AND source_kind = ?3
                   AND CAST(source_key AS INTEGER) <= ?4",
                params![
                    target_chat_id.as_str(),
                    source_chat_id.as_str(),
                    MEDIA_SOURCE_TRANSCRIPT,
                    max_seq_inclusive,
                ],
            )?;

            copy_search_docs_prefix(tx.raw(), source_chat_id, target_chat_id, max_seq_inclusive)?;
            copy_recap_stats_prefix(tx.raw(), source_chat_id, target_chat_id, max_seq_inclusive)?;

            Ok(copied)
        })
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{BlobId, ChatId, TranscriptItemId, WorkspaceId};
    use nmd_chat_core::{
        ASYNC_QUESTION_REPLY_CLOSE_TAG, ASYNC_QUESTION_REPLY_OPEN_TAG, AsyncQuestionReplyEntry,
        async_question_answers_to_reply_entries, build_conversation_outline_entries,
        format_async_question_reply_display,
    };
    use nmd_protocol::chat::{
        AssistantMessageItem, AsyncQuestionAnswer, BlobRef, FileReference, FileReferenceType,
        TranscriptItem, UserMessageItem,
    };

    use crate::Database;
    use crate::records::{ChatRecord, WorkspaceConfig};

    fn make_blob(id: &str) -> BlobRef {
        BlobRef {
            blob_id: BlobId::from(id),
            media_type: "image/png".to_string(),
            byte_length: 16,
        }
    }

    fn make_ref(path: &str) -> FileReference {
        FileReference {
            relative_path: path.to_string(),
            absolute_path: format!("/repo/{path}"),
            reference_type: FileReferenceType::File,
        }
    }

    #[test]
    fn sqlite_conversation_outline_matches_live_outline_formatting() {
        let ws = WorkspaceConfig::test("ws-outline", "Repo", "/repo");

        let chat = ChatRecord::test(
            ChatId::from("chat-outline"),
            WorkspaceId::from("ws-outline"),
            None,
            "/repo",
        );

        let reply_payload = serde_json::to_string(&[
            AsyncQuestionReplyEntry {
                question: "Target?".to_string(),
                answer: "Production".to_string(),
                question_item_id: "q-1".to_string(),
            },
            AsyncQuestionReplyEntry {
                question: "Notify?".to_string(),
                answer: "Yes".to_string(),
                question_item_id: "q-2".to_string(),
            },
        ])
        .expect("serialize legacy reply fixture");

        let reply_text = format!(
            "{ASYNC_QUESTION_REPLY_OPEN_TAG}\n{reply_payload}\n{ASYNC_QUESTION_REPLY_CLOSE_TAG}"
        );

        let items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-1"),
                turn: 1,
                text: reply_text,
                attachments: Vec::new(),
                references: None,
                async_question_replies: None,
                created_at_ms: 100,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-1"),
                turn: 1,
                text: "Deploying to production now.".to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 110,
            })),
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-2"),
                turn: 2,
                text: "   ".to_string(),
                attachments: Vec::new(),
                references: Some(vec![
                    make_ref("src/lib.rs"),
                    make_ref("src/main.rs"),
                    make_ref("Cargo.toml"),
                    make_ref("README.md"),
                ]),
                async_question_replies: None,
                created_at_ms: 200,
            })),
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-3"),
                turn: 3,
                text: String::new(),
                attachments: vec![make_blob("b1")],
                references: None,
                async_question_replies: None,
                created_at_ms: 300,
            })),
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-4"),
                turn: 4,
                text: String::new(),
                attachments: vec![make_blob("b2"), make_blob("b3")],
                references: None,
                async_question_replies: None,
                created_at_ms: 400,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-4"),
                turn: 4,
                text: "Reviewed both screenshots.".to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 410,
            })),
        ];

        let indexed: Vec<(usize, &TranscriptItem)> = items.iter().enumerate().collect();
        let expected_entries = build_conversation_outline_entries(&indexed);

        let (_db, outline) = Database::open_in_memory_and_hydrate(|tx| {
            tx.upsert_workspace(&ws, None)?;
            tx.upsert_chat(&chat)?;
            tx.replace_transcript(&chat.chat_id, &items)?;
            tx.read().get_conversation_outline(&chat.chat_id)
        })
        .expect("hydrate outline");

        let outline = outline.expect("outline exists");

        assert_eq!(outline.total_items, items.len());
        assert_eq!(outline.entries, expected_entries);
        assert_eq!(outline.entries[0].user_preview, "Production · Yes");
        assert_eq!(
            outline.entries[1].user_preview,
            "@src/lib.rs, @src/main.rs, @Cargo.toml +1"
        );
        assert_eq!(outline.entries[2].user_preview, "Image attachment");
        assert_eq!(outline.entries[3].user_preview, "2 image attachments");
        assert_eq!(
            outline.entries[3].assistant_preview.as_deref(),
            Some("Reviewed both screenshots.")
        );
    }

    #[test]
    fn sqlite_outline_and_prompt_history_use_structured_async_question_replies() {
        let ws = WorkspaceConfig::test("ws-structured-qa", "Repo", "/repo");

        let chat = ChatRecord::test(
            ChatId::from("chat-structured-qa"),
            WorkspaceId::from("ws-structured-qa"),
            None,
            "/repo",
        );

        let replies = vec![
            AsyncQuestionAnswer {
                source_message_id: "a-0".to_string(),
                question_index: 0,
                question: "Target?".to_string(),
                answer: "Production".to_string(),
            },
            AsyncQuestionAnswer {
                source_message_id: "a-0".to_string(),
                question_index: 1,
                question: "Notify?".to_string(),
                answer: "Yes".to_string(),
            },
        ];

        let items = vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-structured"),
            turn: 1,
            text: "Target? Production Notify? Yes".to_string(),
            attachments: Vec::new(),
            references: None,
            async_question_replies: Some(replies.clone()),
            created_at_ms: 100,
        }))];

        let indexed: Vec<(usize, &TranscriptItem)> = items.iter().enumerate().collect();
        let expected_entries = build_conversation_outline_entries(&indexed);

        let (_db, (outline, prompts)) = Database::open_in_memory_and_hydrate(|tx| {
            tx.upsert_workspace(&ws, None)?;
            tx.upsert_chat(&chat)?;
            tx.replace_transcript(&chat.chat_id, &items)?;
            let outline = tx.read().get_conversation_outline(&chat.chat_id)?;
            let prompts = tx.read().get_recent_user_prompts(&chat.chat_id, 10)?;
            Ok((outline, prompts))
        })
        .expect("hydrate structured outline and prompts");

        let outline = outline.expect("outline exists");
        assert_eq!(outline.entries, expected_entries);
        assert_eq!(outline.entries[0].user_preview, "Production · Yes");

        let expected_prompt =
            format_async_question_reply_display(&async_question_answers_to_reply_entries(&replies));
        assert_eq!(prompts, vec![expected_prompt]);
    }
}
