use std::collections::HashSet;

use nmd_protocol::id::{ChatId, ProviderId, TerminalId, WorkspaceId};
use nmd_protocol::trust::{RepoScriptFileDigest, WorkspaceTrustPolicy};
use nmd_protocol::workspace::WorkspaceConfig;
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};

use super::search::{
    delete_search_docs_for_temporary_workspaces, delete_search_docs_for_workspace,
};
use super::{
    SqliteDatabase, i64_to_u64, parse_string_array_json, parse_validated_array_json, u64_to_i64,
};
use crate::error::StorageError;
use crate::records::RepoScriptTrustRecord;

const WORKSPACE_SELECT_COLUMNS: &str = "id, name, root_path, additional_dirs_json, trust_policy,
  default_provider_id, temporary, created_at_ms, updated_at_ms";

/// Identifiers removed when purging temporary workspaces from SQLite.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TemporaryWorkspacePurge {
    pub workspace_ids: Vec<WorkspaceId>,
    pub chat_ids: Vec<ChatId>,
    pub terminal_ids: Vec<TerminalId>,
}

const REPO_SCRIPT_TRUST_COLUMNS: &str = "workspace_id, target_key, latest_hash,
  previous_hashes_json, always_trust, approved_files_json, approved_at_ms, updated_at_ms";

pub fn normalize_workspace_path_key(raw: &str) -> String {
    let trimmed = raw.trim();

    #[cfg(windows)]
    let normalized = {
        let slashed = trimmed.replace('\\', "/");
        let bytes = slashed.as_bytes();
        let is_drive_root = bytes.len() >= 2 && bytes[1] == b':';

        let stripped = slashed.trim_end_matches('/');

        if is_drive_root && stripped.len() == 2 {
            format!("{stripped}/").to_ascii_lowercase()
        } else if stripped.is_empty() && !slashed.is_empty() {
            "/".to_string()
        } else {
            stripped.to_ascii_lowercase()
        }
    };

    #[cfg(target_os = "macos")]
    let normalized = {
        let stripped = trimmed.trim_end_matches('/');

        if stripped.is_empty() && !trimmed.is_empty() {
            "/".to_string()
        } else {
            stripped.to_lowercase()
        }
    };

    #[cfg(not(any(windows, target_os = "macos")))]
    let normalized = {
        let stripped = trimmed.trim_end_matches('/');

        if stripped.is_empty() && !trimmed.is_empty() {
            "/".to_string()
        } else {
            stripped.to_string()
        }
    };

    normalized
}

fn map_workspace_row(row: &Row<'_>) -> SqliteResult<WorkspaceConfig> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let root_path: String = row.get(2)?;
    let additional_dirs_json: Option<String> = row.get(3)?;
    let trust_policy: Option<String> = row.get(4)?;
    let default_provider_id: Option<String> = row.get(5)?;
    let temporary: i64 = row.get(6)?;
    let created_at_ms: i64 = row.get(7)?;
    let updated_at_ms: i64 = row.get(8)?;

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
        temporary: temporary != 0,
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

impl SqliteDatabase {
    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceConfig>, StorageError> {
        let sql = format!(
            "SELECT {WORKSPACE_SELECT_COLUMNS}
             FROM workspaces
             ORDER BY sort_order ASC, created_at_ms ASC"
        );

        let mut statement = self.conn.prepare_cached(&sql)?;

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

        let mut statement = self.conn.prepare_cached(&sql)?;

        statement
            .query_row([workspace_id.as_str()], map_workspace_row)
            .optional()
            .map_err(StorageError::from)
    }

    pub fn upsert_workspace(
        &self,
        workspace: &WorkspaceConfig,
        sort_order: Option<i64>,
    ) -> Result<(), StorageError> {
        let resolved_sort_order = match sort_order {
            Some(explicit) => explicit,
            None => {
                let existing_sort_order: Option<i64> = {
                    let mut statement = self
                        .conn
                        .prepare_cached("SELECT sort_order FROM workspaces WHERE id = ?1")?;

                    statement
                        .query_row([workspace.id.as_str()], |row| row.get(0))
                        .optional()?
                };

                match existing_sort_order {
                    Some(order) => order,
                    None => {
                        let mut statement = self.conn.prepare_cached(
                            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM workspaces",
                        )?;

                        statement.query_row([], |row| row.get(0))?
                    }
                }
            }
        };

        let root_path_key = normalize_workspace_path_key(&workspace.root_path);
        let additional_dirs_json = serde_json::to_string(&workspace.additional_dirs)?;

        let mut statement = self.conn.prepare_cached(
            "INSERT INTO workspaces (
               id, name, root_path, root_path_key, additional_dirs_json, trust_policy,
               default_provider_id, temporary, sort_order, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               root_path = excluded.root_path,
               root_path_key = excluded.root_path_key,
               additional_dirs_json = excluded.additional_dirs_json,
               trust_policy = excluded.trust_policy,
               default_provider_id = excluded.default_provider_id,
               temporary = excluded.temporary,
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
            i64::from(workspace.temporary),
            resolved_sort_order,
            u64_to_i64(workspace.created_at_ms),
            u64_to_i64(workspace.updated_at_ms),
        ])?;

        Ok(())
    }

    pub fn reorder_workspaces(&self, ordered_ids: &[WorkspaceId]) -> Result<(), StorageError> {
        let existing_ids: Vec<String> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT id FROM workspaces ORDER BY sort_order ASC, created_at_ms ASC",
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

        self.savepoint(|| {
            let mut statement = self
                .conn
                .prepare_cached("UPDATE workspaces SET sort_order = ?1 WHERE id = ?2")?;

            for (index, id) in resolved.iter().enumerate() {
                statement.execute(params![index as i64, id])?;
            }

            Ok(())
        })
    }

    pub fn delete_workspace(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<ChatId>, StorageError> {
        let chat_ids = self.savepoint(|| {
            let chat_ids = self.list_workspace_chat_ids(workspace_id)?;

            // Purge child search docs first so FTS5 delete triggers run before CASCADE.
            delete_search_docs_for_workspace(&self.conn, workspace_id)?;

            let mut statement = self
                .conn
                .prepare_cached("DELETE FROM workspaces WHERE id = ?1")?;

            statement.execute([workspace_id.as_str()])?;

            Ok(chat_ids)
        })?;

        self.incremental_vacuum(200);

        Ok(chat_ids)
    }

    pub fn set_workspace_temporary(
        &self,
        workspace_id: &WorkspaceId,
        temporary: bool,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "UPDATE workspaces SET temporary = ?1, updated_at_ms = ?2 WHERE id = ?3",
        )?;

        let affected = statement.execute(params![
            i64::from(temporary),
            u64_to_i64(updated_at_ms),
            workspace_id.as_str(),
        ])?;

        Ok(affected > 0)
    }

    pub fn delete_temporary_workspaces(&self) -> Result<TemporaryWorkspacePurge, StorageError> {
        let purge = self.savepoint(|| {
            let workspace_ids: Vec<WorkspaceId> = {
                let mut statement = self
                    .conn
                    .prepare_cached("SELECT id FROM workspaces WHERE temporary = 1")?;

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
                let mut statement = self.conn.prepare_cached(
                    "SELECT chat_id
                     FROM chats
                     WHERE workspace_id IN (SELECT id FROM workspaces WHERE temporary = 1)",
                )?;

                let rows = statement.query_map([], |row| {
                    let raw: String = row.get(0)?;

                    Ok(ChatId::from(raw))
                })?;

                rows.collect::<Result<Vec<_>, _>>()?
            };

            let terminal_ids: Vec<TerminalId> = {
                let mut statement = self.conn.prepare_cached(
                    "SELECT id
                     FROM terminals
                     WHERE workspace_id IN (SELECT id FROM workspaces WHERE temporary = 1)",
                )?;

                let rows = statement.query_map([], |row| {
                    let raw: String = row.get(0)?;

                    Ok(TerminalId::from(raw))
                })?;

                rows.collect::<Result<Vec<_>, _>>()?
            };

            delete_search_docs_for_temporary_workspaces(&self.conn)?;

            self.conn
                .execute("DELETE FROM workspaces WHERE temporary = 1", [])?;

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

        let mut statement = self.conn.prepare_cached(&sql)?;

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
                "SELECT {REPO_SCRIPT_TRUST_COLUMNS}
                 FROM repo_script_trust
                 WHERE target_key = ?1
                 ORDER BY updated_at_ms DESC"
            );

            let mut statement = self.conn.prepare_cached(&sql)?;

            let rows = statement.query_map([target_key], map_repo_script_trust_row)?;

            return rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(StorageError::from);
        }

        let sql = format!(
            "SELECT {REPO_SCRIPT_TRUST_COLUMNS}
             FROM repo_script_trust
             ORDER BY updated_at_ms DESC"
        );

        let mut statement = self.conn.prepare_cached(&sql)?;

        let rows = statement.query_map([], map_repo_script_trust_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn upsert_repo_script_trust(
        &self,
        record: &RepoScriptTrustRecord,
    ) -> Result<(), StorageError> {
        let previous_hashes_json = serde_json::to_string(&record.previous_hashes)?;
        let approved_files_json = serde_json::to_string(&record.approved_files)?;

        let mut statement = self.conn.prepare_cached(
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
        &self,
        workspace_id: &WorkspaceId,
        target_key: Option<&str>,
    ) -> Result<bool, StorageError> {
        let changes = if let Some(target_key) = target_key {
            let mut statement = self.conn.prepare_cached(
                "DELETE FROM repo_script_trust WHERE workspace_id = ?1 AND target_key = ?2",
            )?;

            statement.execute(params![workspace_id.as_str(), target_key])?
        } else {
            let mut statement = self
                .conn
                .prepare_cached("DELETE FROM repo_script_trust WHERE workspace_id = ?1")?;

            statement.execute([workspace_id.as_str()])?
        };

        Ok(changes > 0)
    }
}
