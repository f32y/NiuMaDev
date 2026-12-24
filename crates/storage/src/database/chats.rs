use std::collections::HashSet;

use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ExternalChatId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_protocol::chat::{ChatBackendMeta, ContextUsage, PlanStep};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params, params_from_iter};
use tracing::warn;

use super::search::delete_search_docs_for_chat;
use super::{DbRead, DbWrite, i64_to_u64, now_ms, parse_validated_array_json, u64_to_i64};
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
    let chat_id: String = row.get(0)?;
    let workspace_id: String = row.get(1)?;
    let provider_id: Option<String> = row.get(2)?;
    let provider_kind_raw: String = row.get(3)?;
    let external_chat_id: String = row.get(4)?;
    let cwd: String = row.get(5)?;
    let title: String = row.get(6)?;
    let custom_title: Option<String> = row.get(7)?;
    let lifecycle: String = row.get(8)?;
    let hibernated: i64 = row.get(9)?;
    let pinned: i64 = row.get(10)?;
    let chat_kind: Option<String> = row.get(11)?;
    let parent_chat_id: Option<String> = row.get(12)?;
    let forked_from_turn: Option<i64> = row.get(13)?;
    let forked_from_item_id: Option<String> = row.get(14)?;
    let pending_handoff_text: Option<String> = row.get(15)?;
    let tab_order: i64 = row.get(16)?;
    let last_mode_id: Option<String> = row.get(17)?;
    let last_model_id: Option<String> = row.get(18)?;
    let last_thought_level: Option<String> = row.get(19)?;
    let usage_used: Option<i64> = row.get(20)?;
    let usage_window: Option<i64> = row.get(21)?;
    let plan_json: Option<String> = row.get(22)?;
    let backend_meta_json: String = row.get(23)?;
    let created_at_ms: i64 = row.get(24)?;
    let updated_at_ms: i64 = row.get(25)?;
    let last_activity_at_ms: Option<i64> = row.get(26)?;
    let archived_at_ms: Option<i64> = row.get(27)?;

    let usage = match (usage_used, usage_window) {
        (Some(used), Some(window)) if window > 0 || used > 0 => {
            Some(ContextUsage::new(i64_to_u64(used), i64_to_u64(window)))
        }
        _ => None,
    };

    let backend_meta = match serde_json::from_str::<ChatBackendMeta>(&backend_meta_json) {
        Ok(meta) => meta,
        Err(error) => {
            warn!(chat_id = %chat_id, %error, "ignoring corrupted chats.backend_meta_json");

            ChatBackendMeta::default()
        }
    };

    Ok(ChatRecord {
        chat_id: ChatId::from(chat_id),
        workspace_id: WorkspaceId::from(workspace_id),
        provider_id: provider_id
            .filter(|value| !value.is_empty())
            .map(ProviderId::from),
        provider_type: ProviderType::parse(&provider_kind_raw).unwrap_or(ProviderType::Acp),
        external_chat_id: ExternalChatId::from(external_chat_id),
        cwd,
        title,
        custom_title: custom_title.filter(|value| !value.trim().is_empty()),
        lifecycle: ChatLifecycle::parse(&lifecycle),
        hibernated: hibernated != 0,
        pinned: pinned != 0,
        chat_type: ChatType::parse(chat_kind.as_deref()),
        parent_chat_id: parent_chat_id.map(ChatId::from),
        forked_from_turn: forked_from_turn.map(|value| value.max(0) as u32),
        forked_from_item_id: forked_from_item_id.map(TranscriptItemId::from),
        pending_handoff_text,
        tab_order,
        last_mode_id,
        last_model_id,
        last_thought_level,
        usage,
        plan: parse_validated_array_json::<PlanStep>(plan_json.as_deref(), "chats.plan_json"),
        backend_meta,
        created_at_ms: i64_to_u64(created_at_ms),
        updated_at_ms: i64_to_u64(updated_at_ms),
        last_activity_at_ms: last_activity_at_ms.map(i64_to_u64),
        archived_at_ms: archived_at_ms.map(i64_to_u64),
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
        let mut sets = Vec::new();
        let mut values: Vec<SqlValue> = Vec::new();

        macro_rules! push_set {
            ($col:literal, $val:expr) => {{
                sets.push(concat!($col, " = ?"));
                values.push($val);
            }};
        }

        macro_rules! push_patch_text {
            ($col:literal, $patch:expr) => {
                match $patch.as_deref() {
                    FieldPatch::Unchanged => {}
                    FieldPatch::Clear => push_set!($col, SqlValue::Null),
                    FieldPatch::Set(value) => push_set!($col, SqlValue::Text(value.to_string())),
                }
            };
        }

        macro_rules! push_patch_int {
            ($col:literal, $patch:expr, $conv:expr) => {
                match $patch {
                    FieldPatch::Unchanged => {}
                    FieldPatch::Clear => push_set!($col, SqlValue::Null),
                    FieldPatch::Set(value) => push_set!($col, SqlValue::Integer($conv(value))),
                }
            };
        }

        push_patch_text!("provider_id", patch.provider_id);

        if let Some(v) = &patch.title {
            push_set!("title", SqlValue::Text(v.clone()));
        }

        push_patch_text!("custom_title", patch.custom_title);

        if let Some(v) = patch.lifecycle {
            push_set!("lifecycle", SqlValue::Text(v.as_str().to_string()));
        }

        if let Some(v) = patch.hibernated {
            push_set!("hibernated", SqlValue::Integer(i64::from(v)));
        }

        if let Some(v) = patch.pinned {
            push_set!("pinned", SqlValue::Integer(i64::from(v)));
        }

        if let Some(v) = patch.chat_type {
            push_set!("chat_kind", SqlValue::Text(v.as_str().to_string()));
        }

        push_patch_text!("parent_chat_id", patch.parent_chat_id);
        push_patch_int!("forked_from_turn", patch.forked_from_turn, i64::from);
        push_patch_text!("forked_from_item_id", patch.forked_from_item_id);
        push_patch_text!("pending_handoff_text", patch.pending_handoff_text);

        if let Some(v) = patch.tab_order {
            push_set!("tab_order", SqlValue::Integer(v));
        }

        push_patch_text!("last_mode_id", patch.last_mode_id);
        push_patch_text!("last_model_id", patch.last_model_id);
        push_patch_text!("last_thought_level", patch.last_thought_level);

        match patch.usage {
            FieldPatch::Unchanged => {}
            FieldPatch::Clear => {
                push_set!("usage_used_tokens", SqlValue::Null);
                push_set!("usage_window_tokens", SqlValue::Null);
            }
            FieldPatch::Set(usage) => {
                push_set!(
                    "usage_used_tokens",
                    SqlValue::Integer(u64_to_i64(usage.used_tokens))
                );

                push_set!(
                    "usage_window_tokens",
                    SqlValue::Integer(u64_to_i64(usage.window_tokens))
                );
            }
        }

        if let Some(plan) = &patch.plan {
            let plan_json = if plan.is_empty() {
                SqlValue::Null
            } else {
                SqlValue::Text(serde_json::to_string(plan)?)
            };

            push_set!("plan_json", plan_json);
        }

        if let Some(v) = &patch.backend_meta {
            push_set!(
                "backend_meta_json",
                SqlValue::Text(serde_json::to_string(v)?)
            );
        }

        if let Some(v) = patch.updated_at_ms {
            push_set!("updated_at_ms", SqlValue::Integer(u64_to_i64(v)));
        }

        push_patch_int!("last_activity_at_ms", patch.last_activity_at_ms, u64_to_i64);
        push_patch_int!("archived_at_ms", patch.archived_at_ms, u64_to_i64);

        if sets.is_empty() {
            return self.read().get_chat(chat_id);
        }

        values.push(SqlValue::Text(chat_id.as_str().to_string()));

        let sql = format!(
            "UPDATE chats
             SET {}
             WHERE chat_id = ?
             RETURNING {CHAT_SELECT_COLUMNS}",
            sets.join(", ")
        );

        let mut statement = self.raw().prepare(&sql)?;

        statement
            .query_row(params_from_iter(values), map_chat_row)
            .optional()
            .map_err(StorageError::from)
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
