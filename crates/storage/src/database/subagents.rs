use std::collections::HashSet;

use nmd_base::id::{ChatId, SubagentId, TranscriptItemId};
use nmd_protocol::chat::{SubagentSummary, TranscriptItem};
use rusqlite::{Connection, Result as SqliteResult, Row, params};
use serde::Deserialize;
use tracing::warn;

use crate::database::query_helpers::{
    RowCursor, exec_cached, exists_cached, query_all, query_opt_scalar, query_scalar,
};
use crate::database::transcripts::{
    build_keyset_page, decode_transcript_payload_row, insert_media_refs_for_item,
    query_seq_payload_rows, replace_media_refs_for_item,
};
use crate::database::{DbRead, DbWrite, i64_to_u64, now_ms, u64_to_i64};
use crate::error::StorageError;
use crate::records::{StoredSubagentRecord, TranscriptPage};

const MEDIA_SOURCE_SUBAGENT: &str = "subagent";

const INSERT_SUBAGENT_ITEM_SQL: &str = "INSERT INTO subagent_transcript_items (
  chat_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

const UPSERT_SUBAGENT_ITEM_SQL: &str = "INSERT INTO subagent_transcript_items (
   chat_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
 )
 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
 ON CONFLICT(chat_id, subagent_id, seq) DO UPDATE SET
   item_id = excluded.item_id,
   turn = excluded.turn,
   kind = excluded.kind,
   payload_json = excluded.payload_json,
   created_at_ms = excluded.created_at_ms";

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

fn subagent_media_prefix(subagent_id: &SubagentId) -> String {
    format!("{}:", subagent_id.as_str())
}

fn subagent_media_source_key(subagent_id: &SubagentId, seq: usize) -> String {
    format!("{}:{seq}", subagent_id.as_str())
}

fn subagent_media_prefix_pattern(subagent_id: &SubagentId) -> String {
    format!("{}:%", subagent_id.as_str())
}

fn upsert_subagent_item_tx(
    conn: &Connection,
    chat_id: &ChatId,
    subagent_id: &SubagentId,
    seq: usize,
    raw_item: &TranscriptItem,
) -> Result<(), StorageError> {
    let sanitized = raw_item.without_streaming();
    let payload_json = serde_json::to_string(&sanitized)?;
    let source_key = subagent_media_source_key(subagent_id, seq);

    exec_cached(
        conn,
        UPSERT_SUBAGENT_ITEM_SQL,
        params![
            chat_id.as_str(),
            subagent_id.as_str(),
            seq as i64,
            sanitized.id().as_str(),
            i64::from(sanitized.turn()),
            sanitized.kind_str(),
            payload_json,
            u64_to_i64(sanitized.created_at_ms()),
        ],
    )?;

    replace_media_refs_for_item(
        conn,
        chat_id,
        MEDIA_SOURCE_SUBAGENT,
        &source_key,
        &sanitized,
    )
}

fn delete_subagent_from_seq_tx(
    conn: &Connection,
    chat_id: &ChatId,
    subagent_id: &SubagentId,
    from_seq: i64,
) -> Result<usize, StorageError> {
    let deleted = exec_cached(
        conn,
        "DELETE FROM subagent_transcript_items
         WHERE chat_id = ?1 AND subagent_id = ?2 AND seq >= ?3",
        params![chat_id.as_str(), subagent_id.as_str(), from_seq],
    )?;

    let prefix = subagent_media_prefix(subagent_id);

    exec_cached(
        conn,
        "DELETE FROM transcript_media_refs
         WHERE chat_id = ?1
           AND source_kind = ?2
           AND substr(source_key, 1, length(?3)) = ?3
           AND length(substr(source_key, length(?3) + 1)) > 0
           AND substr(source_key, length(?3) + 1) NOT GLOB '*[^0-9]*'
           AND CAST(substr(source_key, length(?3) + 1) AS INTEGER) >= ?4",
        params![chat_id.as_str(), MEDIA_SOURCE_SUBAGENT, prefix, from_seq],
    )?;

    Ok(deleted)
}

fn delete_subagent_items(
    conn: &Connection,
    chat_id: &ChatId,
    subagent_id: &SubagentId,
) -> Result<(), StorageError> {
    exec_cached(
        conn,
        "DELETE FROM subagent_transcript_items WHERE chat_id = ?1 AND subagent_id = ?2",
        params![chat_id.as_str(), subagent_id.as_str()],
    )?;
    Ok(())
}

fn delete_subagent_media_refs(
    conn: &Connection,
    chat_id: &ChatId,
    subagent_id: &SubagentId,
) -> Result<(), StorageError> {
    exec_cached(
        conn,
        "DELETE FROM transcript_media_refs
         WHERE chat_id = ?1 AND source_kind = ?2 AND source_key LIKE ?3",
        params![
            chat_id.as_str(),
            MEDIA_SOURCE_SUBAGENT,
            subagent_media_prefix_pattern(subagent_id),
        ],
    )?;

    Ok(())
}

fn decode_subagent_row(row: &Row<'_>) -> SqliteResult<StoredSubagentRecord> {
    let mut c = RowCursor::new(row);
    let summary: SubagentSummary = c.json()?;
    let updated_at_ms = c.u64_ms()?;

    Ok(StoredSubagentRecord {
        summary,
        updated_at_ms,
    })
}

fn decode_subagent_row_payload(
    chat_id: &ChatId,
    subagent_id: &SubagentId,
    seq: i64,
    payload_json: &str,
) -> Option<TranscriptItem> {
    decode_transcript_payload_row(seq, payload_json, &mut |bad_seq, error| {
        warn!(
            chat_id = %chat_id,
            subagent_id = %subagent_id,
            seq = bad_seq,
            %error,
            "skipping corrupted subagent_transcript_items.payload_json"
        );
    })
}

impl DbRead<'_> {
    pub fn list_chat_subagents(
        &self,
        chat_id: &ChatId,
    ) -> Result<Vec<StoredSubagentRecord>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, updated_at_ms
             FROM chat_subagents
             WHERE chat_id = ?1
             ORDER BY started_at_ms ASC, subagent_id ASC",
            [chat_id.as_str()],
            decode_subagent_row,
        )
    }

    pub fn get_subagent_items_by_ids(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        item_ids: &[TranscriptItemId],
    ) -> Result<Vec<TranscriptItem>, StorageError> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut stmt = self.raw().prepare_cached(
            "SELECT seq, payload_json FROM subagent_transcript_items
             WHERE chat_id = ?1 AND subagent_id = ?2 AND item_id = ?3
             LIMIT 1",
        )?;

        let mut out = Vec::with_capacity(item_ids.len());

        for item_id in item_ids {
            let mut rows = stmt.query(params![
                chat_id.as_str(),
                subagent_id.as_str(),
                item_id.as_str(),
            ])?;

            if let Some(row) = rows.next()? {
                let seq: i64 = row.get(0)?;
                let payload_json: String = row.get(1)?;

                if let Some(item) =
                    decode_subagent_row_payload(chat_id, subagent_id, seq, &payload_json)
                {
                    out.push(item);
                }
            }
        }

        Ok(out)
    }

    pub fn get_subagent_tail(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        self.get_subagent_page(chat_id, subagent_id, None, page_size)
    }

    pub fn get_subagent_page_before(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        before_seq: i64,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        self.get_subagent_page(chat_id, subagent_id, Some(before_seq), page_size)
    }

    pub(super) fn get_subagent_page(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        before_seq: Option<i64>,
        page_size: usize,
    ) -> Result<TranscriptPage, StorageError> {
        let total_items = self.count_subagent_items(chat_id, subagent_id)?;

        build_keyset_page(
            total_items,
            before_seq,
            page_size,
            |cursor, fetch_limit| match cursor {
                Some(seq) => query_seq_payload_rows(
                    self.raw(),
                    "SELECT seq, payload_json FROM subagent_transcript_items
                     WHERE chat_id = ?1 AND subagent_id = ?2 AND seq < ?3
                     ORDER BY seq DESC LIMIT ?4",
                    params![chat_id.as_str(), subagent_id.as_str(), seq, fetch_limit],
                ),
                None => query_seq_payload_rows(
                    self.raw(),
                    "SELECT seq, payload_json FROM subagent_transcript_items
                     WHERE chat_id = ?1 AND subagent_id = ?2
                     ORDER BY seq DESC LIMIT ?3",
                    params![chat_id.as_str(), subagent_id.as_str(), fetch_limit],
                ),
            },
            |seq, payload_json| {
                decode_subagent_row_payload(chat_id, subagent_id, seq, payload_json)
            },
        )
    }

    fn count_subagent_items(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
    ) -> Result<usize, StorageError> {
        let count: i64 = query_scalar(
            self.raw(),
            "SELECT COUNT(*) FROM subagent_transcript_items
             WHERE chat_id = ?1 AND subagent_id = ?2",
            params![chat_id.as_str(), subagent_id.as_str()],
        )?;

        Ok(i64_to_u64(count) as usize)
    }

    fn load_raw_subagent_items(
        &self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
    ) -> Result<Vec<RawSubagentItem>, StorageError> {
        query_all(
            self.raw(),
            "SELECT item_id, turn, kind, payload_json, created_at_ms
             FROM subagent_transcript_items
             WHERE chat_id = ?1 AND subagent_id = ?2
             ORDER BY seq ASC",
            params![chat_id.as_str(), subagent_id.as_str()],
            |row| {
                let mut c = RowCursor::new(row);

                Ok(RawSubagentItem {
                    item_id: c.text()?,
                    turn: c.next()?,
                    kind: c.text()?,
                    payload_json: c.text()?,
                    created_at_ms: c.next()?,
                })
            },
        )
    }
}

impl DbWrite<'_> {
    pub fn upsert_chat_subagent(
        &mut self,
        chat_id: &ChatId,
        summary: &SubagentSummary,
        updated_at_ms: Option<u64>,
    ) -> Result<(), StorageError> {
        let updated_at = u64_to_i64(updated_at_ms.unwrap_or_else(now_ms));

        let mut stored = summary.clone();
        stored.current_operation = None;

        if stored.last_message.is_none()
            && let Some(raw) = query_opt_scalar::<String, _>(
                self.raw(),
                "SELECT payload_json FROM chat_subagents WHERE chat_id = ?1 AND subagent_id = ?2",
                params![chat_id.as_str(), stored.subagent_id.as_str()],
            )?
            && let Ok(prev) = serde_json::from_str::<SubagentSummary>(&raw)
        {
            stored.last_message = prev.last_message;
        }

        let payload_json = serde_json::to_string(&stored)?;

        exec_cached(
            self.raw(),
            "INSERT INTO chat_subagents (
               chat_id, subagent_id, started_at_ms, payload_json, updated_at_ms
             )
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(chat_id, subagent_id) DO UPDATE SET
               started_at_ms = excluded.started_at_ms,
               payload_json = excluded.payload_json,
               updated_at_ms = excluded.updated_at_ms",
            params![
                chat_id.as_str(),
                stored.subagent_id.as_str(),
                u64_to_i64(stored.started_at_ms),
                payload_json,
                updated_at,
            ],
        )?;

        Ok(())
    }

    pub(super) fn clear_all_subagents(&mut self) -> Result<(), StorageError> {
        exec_cached(self.raw(), "DELETE FROM chat_subagents", [])?;
        Ok(())
    }

    pub fn upsert_subagent_item(
        &mut self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        seq: usize,
        item: &TranscriptItem,
    ) -> Result<(), StorageError> {
        self.transaction(|tx| upsert_subagent_item_tx(tx.raw(), chat_id, subagent_id, seq, item))
    }

    /// Atomically applies incremental subagent transcript mutations (optional tail truncation
    /// followed by targeted `seq` upserts) in a single savepoint.
    pub fn apply_subagent_transcript_delta(
        &mut self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        truncate_from_seq: Option<usize>,
        upserts: &[(usize, TranscriptItem)],
    ) -> Result<(), StorageError> {
        if truncate_from_seq.is_none() && upserts.is_empty() {
            return Ok(());
        }

        self.transaction(|tx| {
            if let Some(from_seq) = truncate_from_seq {
                delete_subagent_from_seq_tx(tx.raw(), chat_id, subagent_id, from_seq as i64)?;
            }

            for (seq, raw_item) in upserts {
                upsert_subagent_item_tx(tx.raw(), chat_id, subagent_id, *seq, raw_item)?;
            }

            Ok(())
        })
    }

    pub fn replace_subagent_transcript(
        &mut self,
        chat_id: &ChatId,
        subagent_id: &SubagentId,
        items: &[TranscriptItem],
    ) -> Result<(), StorageError> {
        self.transaction(|tx| {
            delete_subagent_items(tx.raw(), chat_id, subagent_id)?;
            delete_subagent_media_refs(tx.raw(), chat_id, subagent_id)?;

            let mut insert_stmt = tx.raw().prepare_cached(INSERT_SUBAGENT_ITEM_SQL)?;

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
                    tx.raw(),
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
        &mut self,
        chat_id: &ChatId,
        from_subagent_id: &SubagentId,
        to_subagent_id: &SubagentId,
    ) -> Result<(), StorageError> {
        if from_subagent_id == to_subagent_id {
            return Ok(());
        }

        self.transaction(|tx| {
            exec_cached(
                tx.raw(),
                "UPDATE chat_subagents
                 SET payload_json = json_set(payload_json, '$.parentSubagentId', ?1)
                 WHERE chat_id = ?2 AND json_extract(payload_json, '$.parentSubagentId') = ?3",
                params![
                    to_subagent_id.as_str(),
                    chat_id.as_str(),
                    from_subagent_id.as_str(),
                ],
            )?;

            let target_exists = exists_cached(
                tx.raw(),
                "SELECT 1 FROM chat_subagents WHERE chat_id = ?1 AND subagent_id = ?2 LIMIT 1",
                params![chat_id.as_str(), to_subagent_id.as_str()],
            )?;

            if !target_exists {
                // Composite FK ON UPDATE CASCADE rebinds subagent_transcript_items automatically.
                exec_cached(
                    tx.raw(),
                    "UPDATE chat_subagents
                     SET subagent_id = ?1,
                         payload_json = json_set(payload_json, '$.subagentId', ?1)
                     WHERE chat_id = ?2 AND subagent_id = ?3",
                    params![
                        to_subagent_id.as_str(),
                        chat_id.as_str(),
                        from_subagent_id.as_str(),
                    ],
                )?;

                return tx.rebuild_subagent_media_refs(chat_id, from_subagent_id, to_subagent_id);
            }

            let from_rows = tx
                .read()
                .load_raw_subagent_items(chat_id, from_subagent_id)?;
            let to_rows = tx.read().load_raw_subagent_items(chat_id, to_subagent_id)?;

            // Deleting from chat_subagents cascades its old subagent_transcript_items.
            exec_cached(
                tx.raw(),
                "DELETE FROM chat_subagents WHERE chat_id = ?1 AND subagent_id = ?2",
                params![chat_id.as_str(), from_subagent_id.as_str()],
            )?;

            delete_subagent_media_refs(tx.raw(), chat_id, from_subagent_id)?;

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

            delete_subagent_items(tx.raw(), chat_id, to_subagent_id)?;
            delete_subagent_media_refs(tx.raw(), chat_id, to_subagent_id)?;

            let mut insert = tx.raw().prepare_cached(INSERT_SUBAGENT_ITEM_SQL)?;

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

                if let Ok(item) = TranscriptItem::from_json_str(&row.payload_json) {
                    insert_media_refs_for_item(
                        tx.raw(),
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
        &mut self,
        source_chat_id: &ChatId,
        target_chat_id: &ChatId,
    ) -> Result<(), StorageError> {
        let root_payloads: Vec<String> = query_all(
            self.raw(),
            "SELECT payload_json FROM transcript_items WHERE chat_id = ?1 AND kind = 'subagent'",
            [target_chat_id.as_str()],
            |row| row.get(0),
        )?;

        let mut included: HashSet<SubagentId> = root_payloads
            .into_iter()
            .filter_map(|payload| serde_json::from_str::<SubagentPayloadRef>(&payload).ok())
            .map(|parsed| parsed.subagent_id)
            .collect();

        if included.is_empty() {
            return Ok(());
        }

        let all_source = self.read().list_chat_subagents(source_chat_id)?;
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

        let mut copy_summary = self.raw().prepare_cached(
            "INSERT OR REPLACE INTO chat_subagents (
               chat_id, subagent_id, started_at_ms, payload_json, updated_at_ms
             )
             SELECT ?1, subagent_id, started_at_ms, payload_json, updated_at_ms
             FROM chat_subagents
             WHERE chat_id = ?2 AND subagent_id = ?3",
        )?;

        let mut copy_items = self.raw().prepare_cached(
            "INSERT OR REPLACE INTO subagent_transcript_items (
               chat_id, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
             )
             SELECT
               ?1, subagent_id, seq, item_id, turn, kind, payload_json, created_at_ms
             FROM subagent_transcript_items
             WHERE chat_id = ?2 AND subagent_id = ?3
             ORDER BY seq ASC",
        )?;

        let mut copy_refs = self.raw().prepare_cached(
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
                subagent_id.as_str(),
            ])?;

            copy_items.execute(params![
                target_chat_id.as_str(),
                source_chat_id.as_str(),
                subagent_id.as_str(),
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

    fn rebuild_subagent_media_refs(
        &mut self,
        chat_id: &ChatId,
        from_subagent_id: &SubagentId,
        to_subagent_id: &SubagentId,
    ) -> Result<(), StorageError> {
        delete_subagent_media_refs(self.raw(), chat_id, from_subagent_id)?;

        let rows = query_seq_payload_rows(
            self.raw(),
            "SELECT seq, payload_json FROM subagent_transcript_items
             WHERE chat_id = ?1 AND subagent_id = ?2
             ORDER BY seq ASC",
            params![chat_id.as_str(), to_subagent_id.as_str()],
        )?;

        for (seq, payload_json) in rows {
            if let Ok(item) = TranscriptItem::from_json_str(&payload_json) {
                insert_media_refs_for_item(
                    self.raw(),
                    chat_id,
                    MEDIA_SOURCE_SUBAGENT,
                    &subagent_media_source_key(to_subagent_id, seq.max(0) as usize),
                    &item,
                )?;
            }
        }

        Ok(())
    }
}
