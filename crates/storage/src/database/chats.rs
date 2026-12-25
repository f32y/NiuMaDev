use std::collections::HashSet;

use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ExternalChatId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_protocol::chat::{ChatBackendMeta, ContextUsage, PlanStep};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params, params_from_iter};

use super::query_helpers::{RowCursor, UpdateBuilder};
use super::search::delete_search_docs_for_chat;
use super::{DbRead, DbWrite, i64_to_u64, now_ms, u64_to_i64};
use crate::error::StorageError;
use crate::records::{ChatDeleteOptions, ChatListFilter, ChatRecord, ChatRecordPatch};

const CHAT_SELECT_COLUMNS: &str = "chat_id, workspace_id, provider_id, provider_kind,
  external_chat_id, cwd, title, custom_title, lifecycle, hibernated, pinned,
  chat_kind, parent_chat_id, forked_from_turn, forked_from_item_id, pending_handoff_text,
  tab_order, last_mode_id, last_model_id, last_thought_level,
  usage_used_tokens, usage_window_tokens, plan_json, backend_meta_json,
  created_at_ms, updated_at_ms, last_activity_at_ms, archived_at_ms";

const UPSERT_TOMBSTONE_SQL: &str =
    "INSERT INTO deleted_chats (provider_kind, external_chat_id, chat_id, deleted_at_ms)
     VALUES (?1, ?2, ?3, ?4)
     ON CONFLICT(provider_kind, external_chat_id) DO UPDATE SET
       chat_id = excluded.chat_id,
       deleted_at_ms = excluded.deleted_at_ms";

fn map_chat_row(row: &Row<'_>) -> SqliteResult<ChatRecord> {
    let mut c = RowCursor::new(row);
    let chat_id: ChatId = c.id()?;
    let workspace_id: WorkspaceId = c.id()?;
    let provider_id: Option<ProviderId> = c.opt_id()?;
    let provider_kind_raw = c.text()?;
    let external_chat_id: ExternalChatId = c.id()?;
    let cwd = c.text()?;
    let title = c.text()?;
    let custom_title = c.opt_text()?.filter(|value| !value.trim().is_empty());
    let lifecycle = c.text()?;
    let hibernated = c.bool_nonzero()?;
    let pinned = c.bool_nonzero()?;
    let chat_kind = c.opt_text()?;
    let parent_chat_id: Option<ChatId> = c.opt_text()?.map(ChatId::from);
    let forked_from_turn = c.opt_u32_clamped()?;
    let forked_from_item_id = c.opt_text()?.map(TranscriptItemId::from);
    let pending_handoff_text = c.opt_text()?;
    let tab_order: i64 = c.next()?;
    let last_mode_id = c.opt_text()?;
    let last_model_id = c.opt_text()?;
    let last_thought_level = c.opt_text()?;
    let usage_used: Option<i64> = c.next()?;
    let usage_window: Option<i64> = c.next()?;
    let plan = c.json_array::<PlanStep>("chats.plan_json")?;
    let backend_meta: ChatBackendMeta = c.json_or_default("chats.backend_meta_json")?;
    let created_at_ms = c.u64_ms()?;
    let updated_at_ms = c.u64_ms()?;
    let last_activity_at_ms = c.opt_u64_ms()?;
    let archived_at_ms = c.opt_u64_ms()?;

    let usage = match (usage_used, usage_window) {
        (Some(used), Some(window)) if window > 0 || used > 0 => {
            Some(ContextUsage::new(i64_to_u64(used), i64_to_u64(window)))
        }
        _ => None,
    };

    Ok(ChatRecord {
        chat_id,
        workspace_id,
        provider_id,
        provider_type: ProviderType::parse(&provider_kind_raw).unwrap_or(ProviderType::Acp),
        external_chat_id,
        cwd,
        title,
        custom_title,
        lifecycle: ChatLifecycle::parse(&lifecycle),
        hibernated,
        pinned,
        chat_type: ChatType::parse(chat_kind.as_deref()),
        parent_chat_id,
        forked_from_turn,
        forked_from_item_id,
        pending_handoff_text,
        tab_order,
        last_mode_id,
        last_model_id,
        last_thought_level,
        usage,
        plan,
        backend_meta,
        created_at_ms,
        updated_at_ms,
        last_activity_at_ms,
        archived_at_ms,
    })
}

impl DbRead<'_> {
    pub fn list_chats(&self, filter: &ChatListFilter) -> Result<Vec<ChatRecord>, StorageError> {
        let mut clauses = Vec::new();
        let mut values: Vec<SqlValue> = Vec::new();

        if let Some(workspace_id) = &filter.workspace_id {
            clauses.push("workspace_id = ?".to_string());
            values.push(SqlValue::Text(workspace_id.as_str().to_string()));
        } else if filter.include_bot_homes || filter.parent_chat_id.is_some() {
            clauses.push(
                "workspace_id IN (SELECT id FROM workspaces WHERE removed_at_ms IS NULL)"
                    .to_string(),
            );
        } else {
            clauses.push(
                "workspace_id IN (SELECT id FROM workspaces WHERE removed_at_ms IS NULL AND workspace_type = 'standard')"
                    .to_string(),
            );
        }

        if !filter.include_archived {
            clauses.push("lifecycle = 'open'".to_string());
        }
        if let Some(chat_type) = filter.chat_type {
            clauses.push("chat_kind = ?".to_string());
            values.push(SqlValue::Text(chat_type.as_str().to_string()));
        }
        if let Some(parent_chat_id) = &filter.parent_chat_id {
            clauses.push("parent_chat_id = ?".to_string());
            values.push(SqlValue::Text(parent_chat_id.as_str().to_string()));
        }

        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };

        let sql = format!(
            "SELECT {CHAT_SELECT_COLUMNS}
             FROM chats
             {where_clause}
             ORDER BY
               CASE
                 WHEN lifecycle = 'open' THEN 0
                 WHEN lifecycle = 'closed' THEN 1
                 ELSE 2
               END ASC,
               pinned DESC,
               tab_order ASC,
               updated_at_ms DESC"
        );

        let mut statement = self.raw().prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(values), map_chat_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub(super) fn list_workspace_chat_ids(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<ChatId>, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("SELECT chat_id FROM chats WHERE workspace_id = ?1")?;
        let rows = statement.query_map([workspace_id.as_str()], |row| {
            Ok(ChatId::from(row.get::<_, String>(0)?))
        })?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn get_chat(&self, chat_id: &ChatId) -> Result<Option<ChatRecord>, StorageError> {
        let sql = format!(
            "SELECT {CHAT_SELECT_COLUMNS}
             FROM chats
             WHERE chat_id = ?1"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;
        statement
            .query_row([chat_id.as_str()], map_chat_row)
            .optional()
            .map_err(StorageError::from)
    }

    pub fn find_chat_by_external_id(
        &self,
        provider_kind: ProviderType,
        external_chat_id: &ExternalChatId,
    ) -> Result<Option<ChatRecord>, StorageError> {
        let sql = format!(
            "SELECT {CHAT_SELECT_COLUMNS}
             FROM chats
             WHERE provider_kind = ?1 AND external_chat_id = ?2
             ORDER BY
               CASE WHEN chat_kind = 'main' THEN 0 ELSE 1 END ASC,
               CASE
                 WHEN lifecycle = 'open' THEN 0
                 WHEN lifecycle = 'closed' THEN 1
                 ELSE 2
               END ASC,
               updated_at_ms DESC
             LIMIT 1"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row(
                params![provider_kind.as_str(), external_chat_id.as_str()],
                map_chat_row,
            )
            .optional()
            .map_err(StorageError::from)
    }

    pub fn list_deleted_tombstones(
        &self,
    ) -> Result<HashSet<(ProviderType, ExternalChatId)>, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("SELECT provider_kind, external_chat_id FROM deleted_chats")?;

        let rows = statement.query_map([], |row| {
            let kind_raw: String = row.get(0)?;
            let external_id: String = row.get(1)?;
            Ok((
                ProviderType::parse(&kind_raw).unwrap_or(ProviderType::Acp),
                ExternalChatId::from(external_id),
            ))
        })?;

        rows.collect::<Result<HashSet<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn is_chat_deleted(
        &self,
        provider_kind: ProviderType,
        external_chat_id: &ExternalChatId,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT 1 FROM deleted_chats
             WHERE provider_kind = ?1 AND external_chat_id = ?2
             LIMIT 1",
        )?;

        let found: Option<i64> = statement
            .query_row(
                params![provider_kind.as_str(), external_chat_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;

        Ok(found == Some(1))
    }
}

impl DbWrite<'_> {
    pub fn upsert_chat(&mut self, record: &ChatRecord) -> Result<(), StorageError> {
        let plan_json = if record.plan.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&record.plan)?)
        };

        let backend_meta_json = serde_json::to_string(&record.backend_meta)?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO chats (
               chat_id, workspace_id, provider_id, provider_kind,
               external_chat_id, cwd, title, custom_title, lifecycle, hibernated, pinned,
               chat_kind, parent_chat_id, forked_from_turn, forked_from_item_id, pending_handoff_text,
               tab_order, last_mode_id, last_model_id, last_thought_level,
               usage_used_tokens, usage_window_tokens, plan_json, backend_meta_json,
               created_at_ms, updated_at_ms, last_activity_at_ms, archived_at_ms
             ) VALUES (
               ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
               ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28
             )
             ON CONFLICT(chat_id) DO UPDATE SET
               workspace_id = excluded.workspace_id,
               provider_id = excluded.provider_id,
               provider_kind = excluded.provider_kind,
               external_chat_id = excluded.external_chat_id,
               cwd = excluded.cwd,
               title = excluded.title,
               custom_title = excluded.custom_title,
               lifecycle = excluded.lifecycle,
               hibernated = excluded.hibernated,
               pinned = excluded.pinned,
               chat_kind = excluded.chat_kind,
               parent_chat_id = excluded.parent_chat_id,
               forked_from_turn = excluded.forked_from_turn,
               forked_from_item_id = excluded.forked_from_item_id,
               pending_handoff_text = excluded.pending_handoff_text,
               tab_order = excluded.tab_order,
               last_mode_id = excluded.last_mode_id,
               last_model_id = excluded.last_model_id,
               last_thought_level = excluded.last_thought_level,
               usage_used_tokens = excluded.usage_used_tokens,
               usage_window_tokens = excluded.usage_window_tokens,
               plan_json = excluded.plan_json,
               backend_meta_json = excluded.backend_meta_json,
               updated_at_ms = excluded.updated_at_ms,
               last_activity_at_ms = excluded.last_activity_at_ms,
               archived_at_ms = excluded.archived_at_ms",
        )?;

        statement.execute(params![
            record.chat_id.as_str(),
            record.workspace_id.as_str(),
            record.provider_id.as_deref(),
            record.provider_type.as_str(),
            record.external_chat_id.as_str(),
            record.cwd,
            record.title,
            record.custom_title.as_deref(),
            record.lifecycle.as_str(),
            i64::from(record.hibernated),
            i64::from(record.pinned),
            record.chat_type.as_str(),
            record.parent_chat_id.as_deref(),
            record.forked_from_turn.map(i64::from),
            record.forked_from_item_id.as_deref(),
            record.pending_handoff_text.as_deref(),
            record.tab_order,
            record.last_mode_id.as_deref(),
            record.last_model_id.as_deref(),
            record.last_thought_level.as_deref(),
            record.usage.map(|usage| u64_to_i64(usage.used_tokens)),
            record.usage.map(|usage| u64_to_i64(usage.window_tokens)),
            plan_json.as_deref(),
            backend_meta_json,
            u64_to_i64(record.created_at_ms),
            u64_to_i64(record.updated_at_ms),
            record.last_activity_at_ms.map(u64_to_i64),
            record.archived_at_ms.map(u64_to_i64),
        ])?;

        Ok(())
    }

    pub fn fork_chat_record(
        &mut self,
        record: &ChatRecord,
        source_chat_id: &ChatId,
        max_seq_inclusive: i64,
    ) -> Result<usize, StorageError> {
        self.transaction(|tx| {
            tx.upsert_chat(record)?;
            let copied =
                tx.copy_transcript_prefix(source_chat_id, &record.chat_id, max_seq_inclusive)?;
            tx.copy_subagents_for_fork(source_chat_id, &record.chat_id)?;
            tx.copy_background_tasks_for_fork(source_chat_id, &record.chat_id)?;
            Ok(copied)
        })
    }

    pub fn update_chat(
        &mut self,
        chat_id: &ChatId,
        patch: &ChatRecordPatch,
    ) -> Result<Option<ChatRecord>, StorageError> {
        let mut builder = UpdateBuilder::new();

        builder
            .patch_text("provider_id", &patch.provider_id)
            .set_opt_text("title", patch.title.as_deref())
            .patch_text("custom_title", &patch.custom_title)
            .set_opt_mapped_text("lifecycle", patch.lifecycle, ChatLifecycle::as_str)
            .set_opt_bool("hibernated", patch.hibernated)
            .set_opt_bool("pinned", patch.pinned)
            .set_opt_mapped_text("chat_kind", patch.chat_type, ChatType::as_str)
            .patch_text("parent_chat_id", &patch.parent_chat_id)
            .patch_u32("forked_from_turn", patch.forked_from_turn)
            .patch_text("forked_from_item_id", &patch.forked_from_item_id)
            .patch_text("pending_handoff_text", &patch.pending_handoff_text)
            .set_opt_i64("tab_order", patch.tab_order)
            .patch_text("last_mode_id", &patch.last_mode_id)
            .patch_text("last_model_id", &patch.last_model_id)
            .patch_text("last_thought_level", &patch.last_thought_level);

        match patch.usage {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => {
                builder
                    .set("usage_used_tokens", SqlValue::Null)
                    .set("usage_window_tokens", SqlValue::Null);
            }
            FieldPatch::Set(usage) => {
                builder
                    .set(
                        "usage_used_tokens",
                        SqlValue::Integer(u64_to_i64(usage.used_tokens)),
                    )
                    .set(
                        "usage_window_tokens",
                        SqlValue::Integer(u64_to_i64(usage.window_tokens)),
                    );
            }
        }

        if let Some(plan) = &patch.plan {
            let plan_json = if plan.is_empty() {
                SqlValue::Null
            } else {
                SqlValue::Text(serde_json::to_string(plan)?)
            };

            builder.set("plan_json", plan_json);
        }

        if let Some(v) = &patch.backend_meta {
            builder.set_text("backend_meta_json", serde_json::to_string(v)?);
        }

        builder
            .set_opt_u64("updated_at_ms", patch.updated_at_ms)
            .patch_u64("last_activity_at_ms", patch.last_activity_at_ms)
            .patch_u64("archived_at_ms", patch.archived_at_ms);

        if builder.is_empty() {
            return self.read().get_chat(chat_id);
        }

        builder.execute_returning(
            self.raw(),
            "chats",
            "chat_id",
            chat_id.as_str(),
            CHAT_SELECT_COLUMNS,
            map_chat_row,
        )
    }

    pub fn update_chat_auto_title(
        &mut self,
        chat_id: &ChatId,
        title: &str,
        updated_at_ms: u64,
    ) -> Result<Option<ChatRecord>, StorageError> {
        let sql = format!(
            "UPDATE chats
             SET title = ?2, updated_at_ms = MAX(updated_at_ms, ?3)
             WHERE chat_id = ?1
             RETURNING {CHAT_SELECT_COLUMNS}"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row(
                params![chat_id.as_str(), title, u64_to_i64(updated_at_ms)],
                map_chat_row,
            )
            .optional()
            .map_err(StorageError::from)
    }

    pub fn rename_chat(
        &mut self,
        chat_id: &ChatId,
        custom_title: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<Option<ChatRecord>, StorageError> {
        let sql = format!(
            "UPDATE chats
             SET custom_title = ?2, updated_at_ms = ?3
             WHERE chat_id = ?1
             RETURNING {CHAT_SELECT_COLUMNS}"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row(
                params![chat_id.as_str(), custom_title, u64_to_i64(updated_at_ms)],
                map_chat_row,
            )
            .optional()
            .map_err(StorageError::from)
    }

    pub fn close_chat_tab(
        &mut self,
        chat_id: &ChatId,
        closed_at_ms: u64,
    ) -> Result<Option<ChatRecord>, StorageError> {
        self.update_chat(
            chat_id,
            &ChatRecordPatch {
                lifecycle: Some(ChatLifecycle::Closed),
                hibernated: Some(false),
                archived_at_ms: FieldPatch::Clear,
                updated_at_ms: Some(closed_at_ms),
                ..ChatRecordPatch::default()
            },
        )
    }

    pub fn reopen_chat_tab(
        &mut self,
        chat_id: &ChatId,
        updated_at_ms: u64,
    ) -> Result<Option<ChatRecord>, StorageError> {
        self.update_chat(
            chat_id,
            &ChatRecordPatch {
                lifecycle: Some(ChatLifecycle::Open),
                archived_at_ms: FieldPatch::Clear,
                updated_at_ms: Some(updated_at_ms),
                ..ChatRecordPatch::default()
            },
        )
    }

    pub fn set_chat_pinned(
        &mut self,
        chat_id: &ChatId,
        pinned: bool,
        updated_at_ms: u64,
    ) -> Result<Option<ChatRecord>, StorageError> {
        self.update_chat(
            chat_id,
            &ChatRecordPatch {
                pinned: Some(pinned),
                updated_at_ms: Some(updated_at_ms),
                ..ChatRecordPatch::default()
            },
        )
    }

    pub fn archive_chat(
        &mut self,
        chat_id: &ChatId,
        archived_at_ms: u64,
    ) -> Result<Option<ChatRecord>, StorageError> {
        self.update_chat(
            chat_id,
            &ChatRecordPatch {
                lifecycle: Some(ChatLifecycle::Archived),
                hibernated: Some(false),
                pinned: Some(false),
                archived_at_ms: FieldPatch::Set(archived_at_ms),
                updated_at_ms: Some(archived_at_ms),
                ..ChatRecordPatch::default()
            },
        )
    }

    pub fn delete_chat(
        &mut self,
        chat_id: &ChatId,
        options: &ChatDeleteOptions,
    ) -> Result<bool, StorageError> {
        let existing = self.read().get_chat(chat_id)?;
        let provider_kind = existing
            .as_ref()
            .map(|row| row.provider_type)
            .or(options.provider_type);

        let external_chat_id = existing
            .as_ref()
            .map(|row| row.external_chat_id.as_str().to_string())
            .or_else(|| {
                options
                    .external_chat_id
                    .as_ref()
                    .map(|id| id.as_str().to_string())
            })
            .unwrap_or_else(|| chat_id.as_str().to_string());

        let deleted_at_ms = options.deleted_at_ms.unwrap_or_else(now_ms);

        self.transaction(|tx| {
            if let Some(provider_kind) = provider_kind {
                let mut tombstone = tx.raw().prepare_cached(UPSERT_TOMBSTONE_SQL)?;

                tombstone.execute(params![
                    provider_kind.as_str(),
                    external_chat_id,
                    chat_id.as_str(),
                    u64_to_i64(deleted_at_ms),
                ])?;
            }

            // Delete search docs before deleting the chat row because SQLite
            // ON DELETE CASCADE does not invoke AFTER DELETE triggers on child tables.
            delete_search_docs_for_chat(tx.raw(), chat_id)?;
            let mut delete_stmt = tx
                .raw()
                .prepare_cached("DELETE FROM chats WHERE chat_id = ?1")?;
            let changes = delete_stmt.execute([chat_id.as_str()])?;
            Ok(changes > 0 || provider_kind.is_some())
        })
    }

    pub fn clear_deleted_tombstone(
        &mut self,
        provider_kind: ProviderType,
        external_chat_id: &ExternalChatId,
    ) -> Result<(), StorageError> {
        let mut statement = self.raw().prepare_cached(
            "DELETE FROM deleted_chats WHERE provider_kind = ?1 AND external_chat_id = ?2",
        )?;
        statement.execute(params![provider_kind.as_str(), external_chat_id.as_str()])?;
        Ok(())
    }

    pub fn clear_deleted_tombstones(&mut self) -> Result<usize, StorageError> {
        let mut statement = self.raw().prepare_cached("DELETE FROM deleted_chats")?;
        let changes = statement.execute([])?;
        Ok(changes)
    }
}
