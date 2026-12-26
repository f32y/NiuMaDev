use std::collections::HashSet;

use nmd_base::id::{ChatId, TerminalId, WorkspaceId};
use nmd_platform::path::normalize_path_for_compare;
use nmd_protocol::trust::RepoScriptFileDigest;
use rusqlite::{Connection, Result as SqliteResult, Row, params};

use super::query_helpers::{
    RowCursor, exec_cached, exec_changed, query_all, query_ids, query_opt, query_scalar,
};
use super::search::{
    delete_search_docs_for_temporary_workspaces, delete_search_docs_for_workspace,
};
use super::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;
use crate::records::{RepoScriptTrustRecord, WorkspaceConfig};

const TEMP_STD_WORKSPACES_WHERE: &str =
    "COALESCE(json_extract(payload_json, '$.temporary'), 0) = 1 AND workspace_type = 'standard'";

const ACTIVE_STD_ORDER_BY: &str = "COALESCE(json_extract(payload_json, '$.pinned'), 0) DESC,
  sort_order ASC,
  COALESCE(json_extract(payload_json, '$.createdAtMs'), 0) ASC";

/// Identifiers removed when purging temporary workspaces from SQLite.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TemporaryWorkspacePurge {
    pub workspace_ids: Vec<WorkspaceId>,
    pub chat_ids: Vec<ChatId>,
    pub terminal_ids: Vec<TerminalId>,
}

const REPO_SCRIPT_TRUST_COLUMNS_ALIASED: &str = "t.workspace_id, t.target_key, t.latest_hash,
  t.previous_hashes_json, t.always_trust, t.approved_files_json, t.approved_at_ms, t.updated_at_ms";

const REPO_SCRIPT_TRUST_COLUMNS: &str = "workspace_id, target_key, latest_hash,
  previous_hashes_json, always_trust, approved_files_json, approved_at_ms, updated_at_ms";

pub fn normalize_workspace_path_key(raw: &str) -> String {
    normalize_path_for_compare(raw)
}

fn next_active_sort_order(conn: &Connection) -> Result<i64, StorageError> {
    query_scalar(
        conn,
        "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM workspaces WHERE removed_at_ms IS NULL",
        [],
    )
}

fn map_workspace_row(row: &Row<'_>) -> SqliteResult<WorkspaceConfig> {
    let mut c = RowCursor::new(row);
    let mut workspace: WorkspaceConfig = c.json()?;
    workspace.default_provider_id = c.opt_id()?;

    Ok(workspace)
}

fn map_repo_script_trust_row(row: &Row<'_>) -> SqliteResult<RepoScriptTrustRecord> {
    let mut c = RowCursor::new(row);

    Ok(RepoScriptTrustRecord {
        workspace_id: c.id()?,
        target_key: c.text()?,
        latest_hash: c.opt_text()?,
        previous_hashes: c.string_array("repo_script_trust.previous_hashes_json")?,
        always_trust: c.bool_eq_one()?,
        approved_files: c
            .json_array::<RepoScriptFileDigest>("repo_script_trust.approved_files_json")?,
        approved_at_ms: c.u64_ms()?,
        updated_at_ms: c.u64_ms()?,
    })
}

impl DbRead<'_> {
    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceConfig>, StorageError> {
        let sql = format!(
            "SELECT payload_json, default_provider_id FROM workspaces
             WHERE removed_at_ms IS NULL AND workspace_type = 'standard'
             ORDER BY {ACTIVE_STD_ORDER_BY}"
        );
        query_all(self.raw(), &sql, [], map_workspace_row)
    }

    pub fn list_bot_home_workspaces(&self) -> Result<Vec<WorkspaceConfig>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, default_provider_id FROM workspaces
             WHERE removed_at_ms IS NULL AND workspace_type = 'bot_home'
             ORDER BY sort_order ASC, COALESCE(json_extract(payload_json, '$.createdAtMs'), 0) ASC",
            [],
            map_workspace_row,
        )
    }

    pub fn list_removed_workspaces(&self) -> Result<Vec<WorkspaceConfig>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, default_provider_id FROM workspaces
             WHERE removed_at_ms IS NOT NULL AND workspace_type = 'standard'
             ORDER BY removed_at_ms DESC, updated_at_ms DESC",
            [],
            map_workspace_row,
        )
    }

    pub fn get_workspace(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<WorkspaceConfig>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json, default_provider_id FROM workspaces WHERE id = ?1",
            [workspace_id.as_str()],
            map_workspace_row,
        )
    }

    pub fn get_repo_script_trust(
        &self,
        workspace_id: &WorkspaceId,
        target_key: &str,
    ) -> Result<Option<RepoScriptTrustRecord>, StorageError> {
        let sql = format!(
            "SELECT {REPO_SCRIPT_TRUST_COLUMNS}
             FROM repo_script_trust
             WHERE workspace_id = ?1 AND target_key = ?2"
        );

        query_opt(
            self.raw(),
            &sql,
            params![workspace_id.as_str(), target_key],
            map_repo_script_trust_row,
        )
    }

    pub fn list_repo_script_trusts(
        &self,
        target_key: Option<&str>,
    ) -> Result<Vec<RepoScriptTrustRecord>, StorageError> {
        let sql = format!(
            "SELECT {REPO_SCRIPT_TRUST_COLUMNS_ALIASED}
             FROM repo_script_trust t
             JOIN workspaces w ON w.id = t.workspace_id
             WHERE w.removed_at_ms IS NULL AND (?1 IS NULL OR t.target_key = ?1)
             ORDER BY t.updated_at_ms DESC, t.workspace_id ASC, t.target_key ASC"
        );

        query_all(self.raw(), &sql, [target_key], map_repo_script_trust_row)
    }

    pub fn list_workspace_repo_script_trusts(
        &self,
        workspace_id: &WorkspaceId,
        target_key: Option<&str>,
    ) -> Result<Vec<RepoScriptTrustRecord>, StorageError> {
        let sql = format!(
            "SELECT {REPO_SCRIPT_TRUST_COLUMNS}
             FROM repo_script_trust
             WHERE workspace_id = ?1 AND (?2 IS NULL OR target_key = ?2)
             ORDER BY updated_at_ms DESC, target_key ASC"
        );

        query_all(
            self.raw(),
            &sql,
            params![workspace_id.as_str(), target_key],
            map_repo_script_trust_row,
        )
    }
}

impl DbWrite<'_> {
    pub fn upsert_workspace(
        &mut self,
        workspace: &WorkspaceConfig,
        sort_order: Option<i64>,
    ) -> Result<(), StorageError> {
        let existing: Option<(i64, u64)> = query_opt(
            self.raw(),
            "SELECT sort_order, COALESCE(json_extract(payload_json, '$.createdAtMs'), 0)
             FROM workspaces WHERE id = ?1",
            [workspace.id.as_str()],
            |row| {
                let mut c = RowCursor::new(row);
                Ok((c.next()?, c.u64_ms()?))
            },
        )?;

        let mut stored = workspace.clone();

        if let Some((_, created_at_ms)) = existing {
            stored.created_at_ms = created_at_ms;
        }

        let resolved_sort_order = match sort_order.or_else(|| existing.map(|(order, _)| order)) {
            Some(order) => order,
            None => next_active_sort_order(self.raw())?,
        };

        let root_path_key = normalize_workspace_path_key(&stored.root_path);
        let payload_json = serde_json::to_string(&stored)?;

        exec_cached(
            self.raw(),
            "INSERT INTO workspaces (
               id, root_path, root_path_key, default_provider_id, workspace_type,
               sort_order, payload_json, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               root_path = excluded.root_path,
               root_path_key = excluded.root_path_key,
               default_provider_id = excluded.default_provider_id,
               workspace_type = excluded.workspace_type,
               sort_order = excluded.sort_order,
               payload_json = excluded.payload_json,
               updated_at_ms = excluded.updated_at_ms",
            params![
                stored.id.as_str(),
                stored.root_path,
                root_path_key,
                stored.default_provider_id.as_deref(),
                stored.workspace_type.as_str(),
                resolved_sort_order,
                payload_json,
                u64_to_i64(stored.updated_at_ms),
            ],
        )?;

        Ok(())
    }

    fn mutate_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
        updated_at_ms: u64,
        mutate: impl FnOnce(&mut WorkspaceConfig),
    ) -> Result<bool, StorageError> {
        self.transaction(|tx| {
            let Some(mut workspace) = tx.read().get_workspace(workspace_id)? else {
                return Ok(false);
            };

            mutate(&mut workspace);
            workspace.updated_at_ms = updated_at_ms;
            let payload_json = serde_json::to_string(&workspace)?;

            exec_changed(
                tx.raw(),
                "UPDATE workspaces SET payload_json = ?1, updated_at_ms = ?2 WHERE id = ?3",
                params![
                    payload_json,
                    u64_to_i64(updated_at_ms),
                    workspace_id.as_str()
                ],
            )
        })
    }

    pub(super) fn rename_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
        name: &str,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        self.mutate_workspace(workspace_id, updated_at_ms, |ws| ws.name = name.to_string())
    }

    pub fn set_workspace_pinned(
        &mut self,
        workspace_id: &WorkspaceId,
        pinned: bool,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        self.mutate_workspace(workspace_id, updated_at_ms, |ws| ws.pinned = pinned)
    }

    pub fn set_workspace_temporary(
        &mut self,
        workspace_id: &WorkspaceId,
        temporary: bool,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        self.mutate_workspace(workspace_id, updated_at_ms, |ws| ws.temporary = temporary)
    }

    pub fn reorder_workspaces(&mut self, ordered_ids: &[WorkspaceId]) -> Result<(), StorageError> {
        let sql = format!(
            "SELECT id FROM workspaces
             WHERE removed_at_ms IS NULL AND workspace_type = 'standard'
             ORDER BY {ACTIVE_STD_ORDER_BY}"
        );
        let existing_ids: Vec<String> = query_all(self.raw(), &sql, [], |row| row.get(0))?;
        let existing_set: HashSet<&str> = existing_ids.iter().map(String::as_str).collect();
        let mut seen = HashSet::new();
        let mut resolved = Vec::with_capacity(existing_ids.len());

        for id in ordered_ids {
            let raw = id.as_str();
            if existing_set.contains(raw) && seen.insert(raw.to_string()) {
                resolved.push(raw.to_string());
            }
        }

        for id in existing_ids {
            if seen.insert(id.clone()) {
                resolved.push(id);
            }
        }

        self.transaction(|tx| {
            let mut statement = tx
                .raw()
                .prepare_cached("UPDATE workspaces SET sort_order = ?1 WHERE id = ?2")?;

            for (index, id) in resolved.iter().enumerate() {
                statement.execute(params![index as i64, id])?;
            }

            Ok(())
        })
    }

    pub fn delete_workspace(
        &mut self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<ChatId>, StorageError> {
        let chat_ids = self.transaction(|tx| {
            let chat_ids = tx.read().list_workspace_chat_ids(workspace_id)?;

            // Purge child search docs first so FTS5 delete triggers run before CASCADE.
            delete_search_docs_for_workspace(tx.raw(), workspace_id)?;

            exec_cached(
                tx.raw(),
                "DELETE FROM workspaces WHERE id = ?1",
                [workspace_id.as_str()],
            )?;

            Ok(chat_ids)
        })?;

        self.incremental_vacuum(200);

        Ok(chat_ids)
    }

    /// Soft-removes a workspace from active views while preserving all child rows
    /// (conversations, transcripts, drafts, terminals, MCP servers, and trust records).
    pub fn remove_workspace_keep_data(
        &mut self,
        workspace_id: &WorkspaceId,
        removed_at_ms: u64,
    ) -> Result<bool, StorageError> {
        self.transaction(|tx| {
            let Some(mut workspace) = query_opt(
                tx.raw(),
                "SELECT payload_json, default_provider_id
                 FROM workspaces WHERE id = ?1 AND removed_at_ms IS NULL",
                [workspace_id.as_str()],
                map_workspace_row,
            )?
            else {
                return Ok(false);
            };

            workspace.pinned = false;
            workspace.temporary = false;
            workspace.updated_at_ms = removed_at_ms;
            let payload_json = serde_json::to_string(&workspace)?;

            exec_changed(
                tx.raw(),
                "UPDATE workspaces
                 SET removed_at_ms = ?1, payload_json = ?2, updated_at_ms = ?1
                 WHERE id = ?3 AND removed_at_ms IS NULL",
                params![
                    u64_to_i64(removed_at_ms),
                    payload_json,
                    workspace_id.as_str()
                ],
            )
        })
    }

    /// Restores a previously soft-removed workspace back into active views, placing it at
    /// the end of the active sort order while keeping its original ID and child data intact.
    pub fn restore_workspace(&mut self, workspace: &WorkspaceConfig) -> Result<bool, StorageError> {
        self.transaction(|tx| {
            let Some(mut existing) = tx.read().get_workspace(&workspace.id)? else {
                return Ok(false);
            };

            let next_sort_order = next_active_sort_order(tx.raw())?;
            let root_path_key = normalize_workspace_path_key(&workspace.root_path);
            existing.name = workspace.name.clone();
            existing.root_path = workspace.root_path.clone();
            existing.temporary = workspace.temporary;
            existing.pinned = workspace.pinned;
            existing.updated_at_ms = workspace.updated_at_ms;
            let payload_json = serde_json::to_string(&existing)?;

            exec_changed(
                tx.raw(),
                "UPDATE workspaces
                 SET root_path = ?1, root_path_key = ?2, sort_order = ?3,
                     payload_json = ?4, updated_at_ms = ?5, removed_at_ms = NULL
                 WHERE id = ?6",
                params![
                    existing.root_path,
                    root_path_key,
                    next_sort_order,
                    payload_json,
                    u64_to_i64(existing.updated_at_ms),
                    existing.id.as_str(),
                ],
            )
        })
    }

    pub fn delete_temporary_workspaces(&mut self) -> Result<TemporaryWorkspacePurge, StorageError> {
        let purge = self.transaction(|tx| {
            let select_ws = format!("SELECT id FROM workspaces WHERE {TEMP_STD_WORKSPACES_WHERE}");
            let workspace_ids: Vec<WorkspaceId> = query_ids(tx.raw(), &select_ws, [])?;

            if workspace_ids.is_empty() {
                return Ok(TemporaryWorkspacePurge::default());
            }

            let chat_ids = query_ids(
                tx.raw(),
                &format!("SELECT chat_id FROM chats WHERE workspace_id IN ({select_ws})"),
                [],
            )?;

            let terminal_ids = query_ids(
                tx.raw(),
                &format!("SELECT id FROM terminals WHERE workspace_id IN ({select_ws})"),
                [],
            )?;

            delete_search_docs_for_temporary_workspaces(tx.raw())?;

            exec_cached(
                tx.raw(),
                &format!("DELETE FROM workspaces WHERE {TEMP_STD_WORKSPACES_WHERE}"),
                [],
            )?;

            Ok(TemporaryWorkspacePurge {
                workspace_ids,
                chat_ids,
                terminal_ids,
            })
        })?;

        if !purge.workspace_ids.is_empty() {
            self.incremental_vacuum(200);
        }

        Ok(purge)
    }

    pub fn upsert_repo_script_trust(
        &mut self,
        record: &RepoScriptTrustRecord,
    ) -> Result<(), StorageError> {
        let previous_hashes_json = serde_json::to_string(&record.previous_hashes)?;
        let approved_files_json = serde_json::to_string(&record.approved_files)?;

        exec_cached(
            self.raw(),
            "INSERT INTO repo_script_trust (
               workspace_id, target_key, latest_hash, previous_hashes_json,
               always_trust, approved_files_json, approved_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(workspace_id, target_key) DO UPDATE SET
               latest_hash = excluded.latest_hash,
               previous_hashes_json = excluded.previous_hashes_json,
               always_trust = excluded.always_trust,
               approved_files_json = excluded.approved_files_json,
               approved_at_ms = excluded.approved_at_ms,
               updated_at_ms = excluded.updated_at_ms",
            params![
                record.workspace_id.as_str(),
                record.target_key,
                record.latest_hash.as_deref(),
                previous_hashes_json,
                i64::from(record.always_trust),
                approved_files_json,
                u64_to_i64(record.approved_at_ms),
                u64_to_i64(record.updated_at_ms),
            ],
        )?;

        Ok(())
    }

    pub fn delete_repo_script_trust(
        &mut self,
        workspace_id: &WorkspaceId,
        target_key: Option<&str>,
    ) -> Result<bool, StorageError> {
        exec_changed(
            self.raw(),
            "DELETE FROM repo_script_trust
             WHERE workspace_id = ?1 AND (?2 IS NULL OR target_key = ?2)",
            params![workspace_id.as_str(), target_key],
        )
    }
}
