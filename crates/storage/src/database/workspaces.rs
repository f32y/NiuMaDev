use std::collections::HashSet;

use nmt_protocol::id::{ChatId, ProviderId, WorkspaceId};
use nmt_protocol::trust::{RepoScriptFileDigest, WorkspaceTrustPolicy};
use nmt_protocol::workspace::WorkspaceConfig;
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};

use super::{
    SqliteDatabase, i64_to_u64, parse_string_array_json, parse_validated_array_json, u64_to_i64,
};
use crate::error::StorageError;
use crate::records::RepoScriptTrustRecord;

const REPO_SCRIPT_TRUST_COLUMNS: &str =
    "workspace_id, target_key, latest_hash, previous_hashes_json,
  always_trust, approved_files_json, approved_at_ms, updated_at_ms";

fn map_workspace_row(row: &Row<'_>) -> SqliteResult<WorkspaceConfig> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let root_path: String = row.get(2)?;
    let additional_dirs_json: String = row.get(3)?;
    let trust_policy: Option<String> = row.get(4)?;
    let default_provider_id: Option<String> = row.get(5)?;
    let default_model: Option<String> = row.get(6)?;
    let default_thought_level: Option<String> = row.get(7)?;
    let created_at_ms: i64 = row.get(8)?;
    let updated_at_ms: i64 = row.get(9)?;

    Ok(WorkspaceConfig {
        id: WorkspaceId::from(id),
        name,
        root_path,
        additional_dirs: parse_string_array_json(Some(&additional_dirs_json)),
        trust_policy: (trust_policy.as_deref() == Some("agent-asks"))
            .then_some(WorkspaceTrustPolicy::AgentAsks),
        default_provider_id: default_provider_id
            .filter(|value| !value.is_empty())
            .map(ProviderId::from),
        default_model: default_model.filter(|value| !value.is_empty()),
        default_thought_level: default_thought_level.filter(|value| !value.is_empty()),
        created_at_ms: i64_to_u64(created_at_ms),
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

fn map_repo_script_trust_row(row: &Row<'_>) -> SqliteResult<RepoScriptTrustRecord> {
    let workspace_id: String = row.get(0)?;
    let target_key: String = row.get(1)?;
    let latest_hash: Option<String> = row.get(2)?;
    let previous_hashes_json: String = row.get(3)?;
    let always_trust: i64 = row.get(4)?;
    let approved_files_json: String = row.get(5)?;
    let approved_at_ms: i64 = row.get(6)?;
    let updated_at_ms: i64 = row.get(7)?;

    Ok(RepoScriptTrustRecord {
        workspace_id: WorkspaceId::from(workspace_id),
        target_key,
        latest_hash,
        previous_hashes: parse_string_array_json(Some(&previous_hashes_json)),
        always_trust: always_trust == 1,
        approved_files: parse_validated_array_json::<RepoScriptFileDigest>(Some(
            &approved_files_json,
        )),
        approved_at_ms: i64_to_u64(approved_at_ms),
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

impl SqliteDatabase {
    pub fn get_workspace(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<WorkspaceConfig>, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, name, root_path, additional_dirs_json, trust_policy, default_provider_id,
                    default_model, default_thought_level, created_at_ms, updated_at_ms
             FROM workspaces
             WHERE id = ?1",
        )?;

        statement
            .query_row([workspace_id.as_str()], map_workspace_row)
            .optional()
            .map_err(StorageError::from)
    }

    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceConfig>, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, name, root_path, additional_dirs_json, trust_policy, default_provider_id,
                    default_model, default_thought_level, created_at_ms, updated_at_ms
             FROM workspaces
             ORDER BY sort_order ASC, created_at_ms ASC",
        )?;

        let rows = statement.query_map([], map_workspace_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn upsert_workspace(
        &self,
        workspace: &WorkspaceConfig,
        sort_order: Option<i64>,
    ) -> Result<(), StorageError> {
        let existing_order: Option<i64> = {
            let mut statement = self
                .conn
                .prepare_cached("SELECT sort_order FROM workspaces WHERE id = ?1")?;

            statement
                .query_row([workspace.id.as_str()], |row| row.get(0))
                .optional()?
        };

        let resolved_order = match sort_order.or(existing_order) {
            Some(order) => order,
            None => {
                let mut statement = self
                    .conn
                    .prepare_cached("SELECT COALESCE(MAX(sort_order), -1) FROM workspaces")?;

                let max_order: i64 = statement.query_row([], |row| row.get(0))?;

                max_order + 1
            }
        };

        let trust_policy = match workspace.trust_policy {
            Some(WorkspaceTrustPolicy::AgentAsks) => "agent-asks",
            _ => "pre-trust",
        };

        let additional_dirs_json = serde_json::to_string(&workspace.additional_dirs)?;

        let mut statement = self.conn.prepare_cached(
            "INSERT INTO workspaces (
               id, name, root_path, additional_dirs_json, trust_policy, default_provider_id,
               default_model, default_thought_level, sort_order, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               root_path = excluded.root_path,
               additional_dirs_json = excluded.additional_dirs_json,
               trust_policy = excluded.trust_policy,
               default_provider_id = excluded.default_provider_id,
               default_model = excluded.default_model,
               default_thought_level = excluded.default_thought_level,
               sort_order = excluded.sort_order,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            workspace.id.as_str(),
            workspace.name,
            workspace.root_path,
            additional_dirs_json,
            trust_policy,
            workspace.default_provider_id.as_deref(),
            workspace.default_model.as_deref(),
            workspace.default_thought_level.as_deref(),
            resolved_order,
            u64_to_i64(workspace.created_at_ms),
            u64_to_i64(workspace.updated_at_ms),
        ])?;

        Ok(())
    }

    pub fn reorder_workspaces(&self, workspace_ids: &[WorkspaceId]) -> Result<(), StorageError> {
        let existing_ids: Vec<String> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT id FROM workspaces ORDER BY sort_order ASC, created_at_ms ASC",
            )?;

            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;

            rows.collect::<Result<Vec<_>, _>>()?
        };

        if existing_ids.is_empty() {
            return Ok(());
        }

        let mut remaining: HashSet<String> = existing_ids.iter().cloned().collect();
        let mut resolved = Vec::with_capacity(existing_ids.len());

        for id in workspace_ids {
            if remaining.remove(id.as_str()) {
                resolved.push(id.as_str().to_string());
            }
        }

        for id in existing_ids {
            if remaining.remove(&id) {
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
        self.savepoint(|| {
            let chat_ids = self.list_workspace_chat_ids(workspace_id)?;

            let mut statement = self
                .conn
                .prepare_cached("DELETE FROM workspaces WHERE id = ?1")?;

            statement.execute([workspace_id.as_str()])?;

            Ok(chat_ids)
        })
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
