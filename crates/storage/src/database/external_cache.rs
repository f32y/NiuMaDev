use nmd_base::id::ExternalChatId;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::ExternalChatSource;
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};

use super::query_helpers::RowCursor;
use super::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;
use crate::records::ExternalChatCacheRecord;

const EXTERNAL_CACHE_SELECT_COLUMNS: &str = "file_path, source, provider_kind, external_chat_id,
  mtime_ms, size_bytes, cwd, title, preview_snippet, message_count,
  created_at_ms, updated_at_ms, skipped, cached_at_ms";

fn map_external_cache_row(row: &Row<'_>) -> SqliteResult<ExternalChatCacheRecord> {
    let mut c = RowCursor::new(row);
    let file_path = c.text()?;
    let source = ExternalChatSource::parse(&c.text()?);
    let provider_type = ProviderType::parse(&c.text()?).unwrap_or(ProviderType::Acp);
    let external_chat_id: ExternalChatId = c.id()?;
    let mtime_ms: i64 = c.next()?;
    let size_bytes = c.u64_ms()?;
    let cwd = c.opt_text()?;
    let title = c.text()?;
    let preview_snippet = c.opt_text()?;
    let message_count = c.u64_ms()?;
    let created_at_ms = c.u64_ms()?;
    let updated_at_ms = c.u64_ms()?;
    let skipped = c.bool_eq_one()?;
    let cached_at_ms = c.u64_ms()?;

    Ok(ExternalChatCacheRecord {
        file_path,
        source,
        provider_type,
        external_chat_id,
        mtime_ms,
        size_bytes,
        cwd,
        title,
        preview_snippet,
        message_count,
        created_at_ms,
        updated_at_ms,
        skipped,
        cached_at_ms,
    })
}

impl DbRead<'_> {
    pub fn list_external_chat_cache(
        &self,
        source: Option<ExternalChatSource>,
    ) -> Result<Vec<ExternalChatCacheRecord>, StorageError> {
        if let Some(source) = source {
            let sql = format!(
                "SELECT {EXTERNAL_CACHE_SELECT_COLUMNS}
                 FROM external_chat_cache
                 WHERE source = ?1
                 ORDER BY updated_at_ms DESC"
            );
            let mut statement = self.raw().prepare_cached(&sql)?;
            let rows = statement.query_map([source.as_str()], map_external_cache_row)?;
            return rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(StorageError::from);
        }

        let sql = format!(
            "SELECT {EXTERNAL_CACHE_SELECT_COLUMNS}
             FROM external_chat_cache
             ORDER BY updated_at_ms DESC"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;
        let rows = statement.query_map([], map_external_cache_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn find_external_chat_cache_by_external_id(
        &self,
        provider_kind: ProviderType,
        external_chat_id: &ExternalChatId,
    ) -> Result<Option<ExternalChatCacheRecord>, StorageError> {
        let sql = format!(
            "SELECT {EXTERNAL_CACHE_SELECT_COLUMNS}
             FROM external_chat_cache
             WHERE provider_kind = ?1 AND external_chat_id = ?2 AND skipped = 0
             ORDER BY updated_at_ms DESC
             LIMIT 1"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row(
                params![provider_kind.as_str(), external_chat_id.as_str()],
                map_external_cache_row,
            )
            .optional()
            .map_err(StorageError::from)
    }
}

impl DbWrite<'_> {
    pub fn upsert_external_chat_cache(
        &mut self,
        records: &[ExternalChatCacheRecord],
    ) -> Result<(), StorageError> {
        if records.is_empty() {
            return Ok(());
        }

        self.transaction(|tx| {
            let mut statement = tx.raw().prepare_cached(
                "INSERT INTO external_chat_cache (
                   file_path, source, provider_kind, external_chat_id, mtime_ms, size_bytes,
                   cwd, title, preview_snippet, message_count, created_at_ms, updated_at_ms,
                   skipped, cached_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(file_path) DO UPDATE SET
                   source = excluded.source,
                   provider_kind = excluded.provider_kind,
                   external_chat_id = excluded.external_chat_id,
                   mtime_ms = excluded.mtime_ms,
                   size_bytes = excluded.size_bytes,
                   cwd = excluded.cwd,
                   title = excluded.title,
                   preview_snippet = excluded.preview_snippet,
                   message_count = excluded.message_count,
                   created_at_ms = excluded.created_at_ms,
                   updated_at_ms = excluded.updated_at_ms,
                   skipped = excluded.skipped,
                   cached_at_ms = excluded.cached_at_ms",
            )?;

            for record in records {
                statement.execute(params![
                    record.file_path,
                    record.source.as_str(),
                    record.provider_type.as_str(),
                    record.external_chat_id.as_str(),
                    record.mtime_ms,
                    u64_to_i64(record.size_bytes),
                    record.cwd.as_deref(),
                    record.title,
                    record.preview_snippet.as_deref(),
                    u64_to_i64(record.message_count),
                    u64_to_i64(record.created_at_ms),
                    u64_to_i64(record.updated_at_ms),
                    i64::from(record.skipped),
                    u64_to_i64(record.cached_at_ms),
                ])?;
            }

            Ok(())
        })
    }

    pub fn delete_external_chat_cache(
        &mut self,
        file_paths: &[String],
    ) -> Result<usize, StorageError> {
        if file_paths.is_empty() {
            return Ok(0);
        }

        self.transaction(|tx| {
            let mut statement = tx
                .raw()
                .prepare_cached("DELETE FROM external_chat_cache WHERE file_path = ?1")?;
            let mut deleted = 0;

            for file_path in file_paths {
                deleted += statement.execute([file_path])?;
            }

            Ok(deleted)
        })
    }
}
