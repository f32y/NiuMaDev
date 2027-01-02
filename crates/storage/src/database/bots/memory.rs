//! SQLite persistence for `bot_memory_history` audit entries and retention pruning.

use nmd_base::id::{BotId, ChatId};
use nmd_protocol::bot::{BotActorType, BotMemoryHistoryEntry};
use rusqlite::{Result as SqliteResult, Row, params};

use crate::database::bots::clamp_usize_limit;
use crate::database::query_helpers::{RowCursor, exec_cached, query_all, query_opt, query_scalar};
use crate::database::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;

const BOT_MEMORY_HISTORY_SELECT_COLUMNS: &str =
    "id, bot_id, author_type, author_chat_id, summary, before_text, after_text, created_at_ms";

fn map_bot_memory_history_row(row: &Row<'_>) -> SqliteResult<BotMemoryHistoryEntry> {
    let mut c = RowCursor::new(row);
    let id: i64 = c.next()?;
    let bot_id: BotId = c.id()?;
    let author_type_raw = c.text()?;
    let author_chat_id: Option<ChatId> = c.opt_id()?;
    let summary = c.text()?;
    let before_text = c.text()?;
    let after_text = c.text()?;
    let created_at_ms = c.u64_ms()?;

    Ok(BotMemoryHistoryEntry {
        id,
        bot_id,
        author_type: BotActorType::parse(&author_type_raw),
        author_chat_id,
        summary,
        before_text,
        after_text,
        created_at_ms,
    })
}

impl DbRead<'_> {
    pub fn list_bot_memory_history(
        &self,
        bot_id: &BotId,
        limit: usize,
    ) -> Result<Vec<BotMemoryHistoryEntry>, StorageError> {
        let sql = format!(
            "SELECT {BOT_MEMORY_HISTORY_SELECT_COLUMNS}
             FROM bot_memory_history
             WHERE bot_id = ?1
             ORDER BY id DESC
             LIMIT ?2"
        );

        query_all(
            self.raw(),
            &sql,
            params![bot_id.as_str(), clamp_usize_limit(limit)],
            map_bot_memory_history_row,
        )
    }

    pub fn list_bot_memory_history_before(
        &self,
        bot_id: &BotId,
        before_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<BotMemoryHistoryEntry>, StorageError> {
        if let Some(cursor) = before_id {
            let sql = format!(
                "SELECT {BOT_MEMORY_HISTORY_SELECT_COLUMNS}
                 FROM bot_memory_history
                 WHERE bot_id = ?1 AND id < ?2
                 ORDER BY id DESC
                 LIMIT ?3"
            );

            query_all(
                self.raw(),
                &sql,
                params![bot_id.as_str(), cursor, clamp_usize_limit(limit)],
                map_bot_memory_history_row,
            )
        } else {
            self.list_bot_memory_history(bot_id, limit)
        }
    }

    pub fn count_bot_memory_history(&self, bot_id: &BotId) -> Result<u32, StorageError> {
        let count: i64 = query_scalar(
            self.raw(),
            "SELECT COUNT(*) FROM bot_memory_history WHERE bot_id = ?1",
            [bot_id.as_str()],
        )?;

        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    pub fn get_bot_memory_history_entry(
        &self,
        entry_id: i64,
    ) -> Result<Option<BotMemoryHistoryEntry>, StorageError> {
        let sql = format!(
            "SELECT {BOT_MEMORY_HISTORY_SELECT_COLUMNS}
             FROM bot_memory_history
             WHERE id = ?1"
        );
        query_opt(self.raw(), &sql, [entry_id], map_bot_memory_history_row)
    }
}

impl DbWrite<'_> {
    #[allow(clippy::too_many_arguments)]
    pub fn append_bot_memory_history(
        &mut self,
        bot_id: &BotId,
        author_type: BotActorType,
        author_chat_id: Option<&ChatId>,
        summary: &str,
        before_text: &str,
        after_text: &str,
        created_at_ms: u64,
        retention_limit: usize,
    ) -> Result<BotMemoryHistoryEntry, StorageError> {
        self.transaction(|tx| {
            exec_cached(
                tx.raw(),
                "INSERT INTO bot_memory_history (
                   bot_id, author_type, author_chat_id, summary, before_text, after_text, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    bot_id.as_str(),
                    author_type.as_str(),
                    author_chat_id.map(ChatId::as_str),
                    summary,
                    before_text,
                    after_text,
                    u64_to_i64(created_at_ms),
                ],
            )?;

            let id = tx.raw().last_insert_rowid();

            if retention_limit > 0 {
                exec_cached(
                    tx.raw(),
                    "DELETE FROM bot_memory_history
                     WHERE bot_id = ?1
                       AND id NOT IN (
                         SELECT id FROM bot_memory_history
                         WHERE bot_id = ?1
                         ORDER BY id DESC
                         LIMIT ?2
                       )",
                    params![bot_id.as_str(), clamp_usize_limit(retention_limit)],
                )?;
            }

            Ok(BotMemoryHistoryEntry {
                id,
                bot_id: bot_id.clone(),
                author_type,
                author_chat_id: author_chat_id.cloned(),
                summary: summary.to_string(),
                before_text: before_text.to_string(),
                after_text: after_text.to_string(),
                created_at_ms,
            })
        })
    }
}
