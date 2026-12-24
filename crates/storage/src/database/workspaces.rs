use std::collections::HashSet;

use nmd_base::id::{BotId, ChatId, ProviderId, TerminalId, WorkspaceId};
use nmd_platform::path::normalize_path_for_compare;
use nmd_protocol::trust::{RepoScriptFileDigest, WorkspaceTrustPolicy};
use nmd_protocol::workspace::WorkspaceType;
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};

use super::search::{
    delete_search_docs_for_temporary_workspaces, delete_search_docs_for_workspace,
};
use super::{
    DbRead, DbWrite, i64_to_u64, parse_string_array_json, parse_validated_array_json, u64_to_i64,
};
use crate::error::StorageError;
use crate::records::{RepoScriptTrustRecord, WorkspaceConfig};

const WORKSPACE_SELECT_COLUMNS: &str = "id, name, root_path, additional_dirs_json, trust_policy,
  default_provider_id, workspace_type, bot_id, temporary, pinned, created_at_ms, updated_at_ms";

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

fn map_workspace_row(row: &Row<'_>) -> SqliteResult<WorkspaceConfig> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let root_path: String = row.get(2)?;
    let additional_dirs_json: Option<String> = row.get(3)?;
    let trust_policy: Option<String> = row.get(4)?;
    let default_provider_id: Option<String> = row.get(5)?;
    let workspace_type_raw: Option<String> = row.get(6)?;
    let bot_id: Option<String> = row.get(7)?;
    let temporary: i64 = row.get(8)?;
    let pinned: i64 = row.get(9)?;
    let created_at_ms: i64 = row.get(10)?;
    let updated_at_ms: i64 = row.get(11)?;

    Ok(WorkspaceConfig {
        id: WorkspaceId::from(id),
        name,
        root_path,
        additional_dirs: parse_string_array_json(
            additional_dirs_json.as_deref(),
            "workspaces.additional_dirs_json",
        ),
        trust_policy: trust_policy
            .as_deref()
            .map(|value| WorkspaceTrustPolicy::parse(Some(value))),
        default_provider_id: default_provider_id
            .filter(|value| !value.is_empty())
            .map(ProviderId::from),
        workspace_type: WorkspaceType::parse(workspace_type_raw.as_deref()),
        bot_id: bot_id.filter(|value| !value.is_empty()).map(BotId::from),
        temporary: temporary != 0,
        pinned: pinned != 0,
        created_at_ms: i64_to_u64(created_at_ms),
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

fn map_repo_script_trust_row(row: &Row<'_>) -> SqliteResult<RepoScriptTrustRecord> {
    let workspace_id: String = row.get(0)?;
    let target_key: String = row.get(1)?;
    let latest_hash: Option<String> = row.get(2)?;
    let previous_hashes_json: Option<String> = row.get(3)?;
    let always_trust: i64 = row.get(4)?;
    let approved_files_json: Option<String> = row.get(5)?;
    let approved_at_ms: i64 = row.get(6)?;
    let updated_at_ms: i64 = row.get(7)?;

    Ok(RepoScriptTrustRecord {
        workspace_id: WorkspaceId::from(workspace_id),
        target_key,
        latest_hash,
        previous_hashes: parse_string_array_json(
            previous_hashes_json.as_deref(),
            "repo_script_trust.previous_hashes_json",
        ),
        always_trust: always_trust == 1,
        approved_files: parse_validated_array_json::<RepoScriptFileDigest>(
            approved_files_json.as_deref(),
            "repo_script_trust.approved_files_json",
        ),
        approved_at_ms: i64_to_u64(approved_at_ms),
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

impl DbRead<'_> {
    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceConfig>, StorageError> {
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLUMNS}
             FROM workspaces
             WHERE removed_at_ms IS NULL AND workspace_type = 'standard'
             ORDER BY pinned DESC, sort_order ASC, created_at_ms ASC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([], map_workspace_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn list_bot_home_workspaces(&self) -> Result<Vec<WorkspaceConfig>, StorageError> {
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLUMNS}
             FROM workspaces
             WHERE removed_at_ms IS NULL AND workspace_type = 'bot_home'
             ORDER BY sort_order ASC, created_at_ms ASC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([], map_workspace_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn list_removed_workspaces(&self) -> Result<Vec<WorkspaceConfig>, StorageError> {
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLUMNS}
             FROM workspaces
             WHERE removed_at_ms IS NOT NULL AND workspace_type = 'standard'
             ORDER BY removed_at_ms DESC, updated_at_ms DESC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([], map_workspace_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn get_workspace(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<WorkspaceConfig>, StorageError> {
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLUMNS}
             FROM workspaces
             WHERE id = ?1"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row([workspace_id.as_str()], map_workspace_row)
            .optional()
            .map_err(StorageError::from)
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

        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row(
                params![workspace_id.as_str(), target_key],
                map_repo_script_trust_row,
            )
            .optional()
            .map_err(StorageError::from)
    }

    pub fn list_repo_script_trusts(
        &self,
        target_key: Option<&str>,
    ) -> Result<Vec<RepoScriptTrustRecord>, StorageError> {
        if let Some(target_key) = target_key {
            let sql = format!(
                "SELECT {REPO_SCRIPT_TRUST_COLUMNS_ALIASED}
                 FROM repo_script_trust t
                 JOIN workspaces w ON w.id = t.workspace_id
                 WHERE w.removed_at_ms IS NULL AND t.target_key = ?1
                 ORDER BY t.updated_at_ms DESC, t.workspace_id ASC, t.target_key ASC"
            );

            let mut statement = self.raw().prepare_cached(&sql)?;

            let rows = statement.query_map([target_key], map_repo_script_trust_row)?;

            return rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(StorageError::from);
        }

        let sql = format!(
            "SELECT {REPO_SCRIPT_TRUST_COLUMNS_ALIASED}
             FROM repo_script_trust t
             JOIN workspaces w ON w.id = t.workspace_id
             WHERE w.removed_at_ms IS NULL
             ORDER BY t.updated_at_ms DESC, t.workspace_id ASC, t.target_key ASC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([], map_repo_script_trust_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn list_workspace_repo_script_trusts(
        &self,
        workspace_id: &WorkspaceId,
        target_key: Option<&str>,
    ) -> Result<Vec<RepoScriptTrustRecord>, StorageError> {
        if let Some(target_key) = target_key {
            let sql = format!(
                "SELECT {REPO_SCRIPT_TRUST_COLUMNS}
                 FROM repo_script_trust
                 WHERE workspace_id = ?1 AND target_key = ?2
                 ORDER BY updated_at_ms DESC, target_key ASC"
            );

            let mut statement = self.raw().prepare_cached(&sql)?;

            let rows = statement.query_map(
                params![workspace_id.as_str(), target_key],
                map_repo_script_trust_row,
            )?;

            return rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(StorageError::from);
        }

        let sql = format!(
            "SELECT {REPO_SCRIPT_TRUST_COLUMNS}
             FROM repo_script_trust
             WHERE workspace_id = ?1
             ORDER BY updated_at_ms DESC, target_key ASC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([workspace_id.as_str()], map_repo_script_trust_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }
}

impl DbWrite<'_> {
    pub fn upsert_workspace(
        &mut self,
        workspace: &WorkspaceConfig,
        sort_order: Option<i64>,
    ) -> Result<(), StorageError> {
        let resolved_sort_order = match sort_order {
            Some(explicit) => explicit,
            None => {
                let existing_sort_order: Option<i64> = {
                    let mut statement = self
                        .raw()
                        .prepare_cached("SELECT sort_order FROM workspaces WHERE id = ?1")?;

                    statement
                        .query_row([workspace.id.as_str()], |row| row.get(0))
                        .optional()?
                };

                match existing_sort_order {
                    Some(order) => order,
                    None => {
                        let mut statement = self.raw().prepare_cached(
                            "SELECT COALESCE(MAX(sort_order), -1) + 1
                             FROM workspaces
                             WHERE removed_at_ms IS NULL",
                        )?;

                        statement.query_row([], |row| row.get(0))?
                    }
                }
            }
        };

        let root_path_key = normalize_workspace_path_key(&workspace.root_path);
        let additional_dirs_json = serde_json::to_string(&workspace.additional_dirs)?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO workspaces (
               id, name, root_path, root_path_key, additional_dirs_json, trust_policy,
               default_provider_id, workspace_type, bot_id, temporary, pinned, sort_order,
               created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               root_path = excluded.root_path,
               root_path_key = excluded.root_path_key,
               additional_dirs_json = excluded.additional_dirs_json,
               trust_policy = excluded.trust_policy,
               default_provider_id = excluded.default_provider_id,
               workspace_type = excluded.workspace_type,
               bot_id = excluded.bot_id,
               temporary = excluded.temporary,
               pinned = excluded.pinned,
               sort_order = excluded.sort_order,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            workspace.id.as_str(),
            workspace.name,
            workspace.root_path,
            root_path_key,
            additional_dirs_json,
            workspace.trust_policy.map(WorkspaceTrustPolicy::as_str),
            workspace.default_provider_id.as_deref(),
            workspace.workspace_type.as_str(),
            workspace.bot_id.as_deref(),
            i64::from(workspace.temporary),
            i64::from(workspace.pinned),
            resolved_sort_order,
            u64_to_i64(workspace.created_at_ms),
            u64_to_i64(workspace.updated_at_ms),
        ])?;

        Ok(())
    }

    pub fn set_workspace_pinned(
        &mut self,
        workspace_id: &WorkspaceId,
        pinned: bool,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "UPDATE workspaces
             SET pinned = ?1, updated_at_ms = ?2
             WHERE id = ?3",
        )?;

        let updated = statement.execute(params![
            i64::from(pinned),
            u64_to_i64(updated_at_ms),
            workspace_id.as_str(),
        ])?;

        Ok(updated > 0)
    }

    pub fn reorder_workspaces(&mut self, ordered_ids: &[WorkspaceId]) -> Result<(), StorageError> {
        let existing_ids: Vec<String> = {
            let mut statement = self.raw().prepare_cached(
                "SELECT id FROM workspaces
                 WHERE removed_at_ms IS NULL AND workspace_type = 'standard'
                 ORDER BY pinned DESC, sort_order ASC, created_at_ms ASC",
            )?;

            let rows = statement.query_map([], |row| row.get(0))?;

            rows.collect::<Result<Vec<_>, _>>()?
        };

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

            let mut statement = tx
                .raw()
                .prepare_cached("DELETE FROM workspaces WHERE id = ?1")?;

            statement.execute([workspace_id.as_str()])?;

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
        let mut statement = self.raw().prepare_cached(
            "UPDATE workspaces
             SET removed_at_ms = ?1, pinned = 0, temporary = 0, updated_at_ms = ?1
             WHERE id = ?2 AND removed_at_ms IS NULL",
        )?;

        let affected =
            statement.execute(params![u64_to_i64(removed_at_ms), workspace_id.as_str(),])?;

        Ok(affected > 0)
    }

    /// Restores a previously soft-removed workspace back into active views, placing it at
    /// the end of the active sort order while keeping its original ID and child data intact.
    pub fn restore_workspace(&mut self, workspace: &WorkspaceConfig) -> Result<bool, StorageError> {
        let next_sort_order: i64 = {
            let mut statement = self.raw().prepare_cached(
                "SELECT COALESCE(MAX(sort_order), -1) + 1
                 FROM workspaces
                 WHERE removed_at_ms IS NULL",
            )?;

            statement.query_row([], |row| row.get(0))?
        };

        let root_path_key = normalize_workspace_path_key(&workspace.root_path);

        let mut statement = self.raw().prepare_cached(
            "UPDATE workspaces
             SET name = ?1,
                 root_path = ?2,
                 root_path_key = ?3,
                 temporary = ?4,
                 pinned = ?5,
                 sort_order = ?6,
                 updated_at_ms = ?7,
                 removed_at_ms = NULL
             WHERE id = ?8",
        )?;

        let affected = statement.execute(params![
            workspace.name,
            workspace.root_path,
            root_path_key,
            i64::from(workspace.temporary),
            i64::from(workspace.pinned),
            next_sort_order,
            u64_to_i64(workspace.updated_at_ms),
            workspace.id.as_str(),
        ])?;

        Ok(affected > 0)
    }

    pub fn set_workspace_temporary(
        &mut self,
        workspace_id: &WorkspaceId,
        temporary: bool,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "UPDATE workspaces SET temporary = ?1, updated_at_ms = ?2 WHERE id = ?3",
        )?;

        let affected = statement.execute(params![
            i64::from(temporary),
            u64_to_i64(updated_at_ms),
            workspace_id.as_str(),
        ])?;

        Ok(affected > 0)
    }

    pub fn delete_temporary_workspaces(&mut self) -> Result<TemporaryWorkspacePurge, StorageError> {
        let purge = self.transaction(|tx| {
            let workspace_ids: Vec<WorkspaceId> = {
                let mut statement = tx.raw().prepare_cached(
                    "SELECT id FROM workspaces WHERE temporary = 1 AND workspace_type = 'standard'",
                )?;

                let rows = statement.query_map([], |row| {
                    let raw: String = row.get(0)?;

                    Ok(WorkspaceId::from(raw))
                })?;

                rows.collect::<Result<Vec<_>, _>>()?
            };

            if workspace_ids.is_empty() {
                return Ok(TemporaryWorkspacePurge::default());
            }

            let chat_ids: Vec<ChatId> = {
                let mut statement = tx.raw().prepare_cached(
                    "SELECT chat_id
                     FROM chats
                     WHERE workspace_id IN (
                       SELECT id FROM workspaces WHERE temporary = 1 AND workspace_type = 'standard'
                     )",
                )?;

                let rows = statement.query_map([], |row| {
                    let raw: String = row.get(0)?;

                    Ok(ChatId::from(raw))
                })?;

                rows.collect::<Result<Vec<_>, _>>()?
            };

            let terminal_ids: Vec<TerminalId> = {
                let mut statement = tx.raw().prepare_cached(
                    "SELECT id
                     FROM terminals
                     WHERE workspace_id IN (
                       SELECT id FROM workspaces WHERE temporary = 1 AND workspace_type = 'standard'
                     )",
                )?;

                let rows = statement.query_map([], |row| {
                    let raw: String = row.get(0)?;

                    Ok(TerminalId::from(raw))
                })?;

                rows.collect::<Result<Vec<_>, _>>()?
            };

            delete_search_docs_for_temporary_workspaces(tx.raw())?;

            tx.raw().execute(
                "DELETE FROM workspaces WHERE temporary = 1 AND workspace_type = 'standard'",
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

        let mut statement = self.raw().prepare_cached(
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
        )?;

        statement.execute(params![
            record.workspace_id.as_str(),
            record.target_key,
            record.latest_hash.as_deref(),
            previous_hashes_json,
            i64::from(record.always_trust),
            approved_files_json,
            u64_to_i64(record.approved_at_ms),
            u64_to_i64(record.updated_at_ms),
        ])?;

        Ok(())
    }

    pub fn delete_repo_script_trust(
        &mut self,
        workspace_id: &WorkspaceId,
        target_key: Option<&str>,
    ) -> Result<bool, StorageError> {
        let changes = if let Some(target_key) = target_key {
            let mut statement = self.raw().prepare_cached(
                "DELETE FROM repo_script_trust WHERE workspace_id = ?1 AND target_key = ?2",
            )?;

            statement.execute(params![workspace_id.as_str(), target_key])?
        } else {
            let mut statement = self
                .raw()
                .prepare_cached("DELETE FROM repo_script_trust WHERE workspace_id = ?1")?;

            statement.execute([workspace_id.as_str()])?
        };

        Ok(changes > 0)
    }
}
