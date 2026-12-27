use nmd_base::id::{ChatId, TerminalId, WorkspaceId};
use nmd_protocol::terminal::normalize_terminal_custom_title;
use rusqlite::{Result as SqliteResult, Row, params};

use crate::database::query_helpers::{
    decode_payload_row, exec_cached, exec_changed, query_all, query_opt,
};
use crate::database::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;
use crate::records::{TerminalPlacement, TerminalRecord};

fn map_terminal_row(row: &Row<'_>) -> SqliteResult<TerminalRecord> {
    let mut record: TerminalRecord = decode_payload_row(row)?;
    record.custom_title = normalize_terminal_custom_title(record.custom_title.as_deref());

    Ok(record)
}

impl DbRead<'_> {
    pub fn list_terminals(&self) -> Result<Vec<TerminalRecord>, StorageError> {
        query_all(
            self.raw(),
            "SELECT t.payload_json
             FROM terminals t
             JOIN workspaces w ON w.id = t.workspace_id
             WHERE w.removed_at_ms IS NULL
             ORDER BY t.created_at_ms ASC, t.id ASC",
            [],
            map_terminal_row,
        )
    }

    pub fn list_workspace_terminals(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<TerminalRecord>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json FROM terminals
             WHERE workspace_id = ?1
             ORDER BY created_at_ms ASC, id ASC",
            [workspace_id.as_str()],
            map_terminal_row,
        )
    }

    pub fn get_terminal(&self, id: &TerminalId) -> Result<Option<TerminalRecord>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json FROM terminals WHERE id = ?1",
            [id.as_str()],
            map_terminal_row,
        )
    }

    pub fn get_chat_drawer(
        &self,
        chat_id: &ChatId,
    ) -> Result<Option<TerminalRecord>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json FROM terminals WHERE chat_id = ?1",
            [chat_id.as_str()],
            map_terminal_row,
        )
    }
}

impl DbWrite<'_> {
    pub fn upsert_terminal(&mut self, record: &TerminalRecord) -> Result<(), StorageError> {
        let mut stored = record.clone();
        stored.custom_title = normalize_terminal_custom_title(record.custom_title.as_deref());
        let payload_json = serde_json::to_string(&stored)?;

        exec_cached(
            self.raw(),
            "INSERT INTO terminals (
               id, workspace_id, chat_id, created_at_ms, payload_json, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
               workspace_id = excluded.workspace_id,
               chat_id = excluded.chat_id,
               created_at_ms = excluded.created_at_ms,
               payload_json = excluded.payload_json,
               updated_at_ms = excluded.updated_at_ms",
            params![
                stored.id.as_str(),
                stored.workspace_id.as_str(),
                stored.placement.chat_id().map(ChatId::as_str),
                u64_to_i64(stored.created_at_ms),
                payload_json,
                u64_to_i64(stored.updated_at_ms),
            ],
        )?;

        Ok(())
    }

    fn mutate_terminal(
        &mut self,
        id: &TerminalId,
        updated_at_ms: u64,
        mutate: impl FnOnce(&mut TerminalRecord) -> bool,
    ) -> Result<bool, StorageError> {
        self.transaction(|tx| {
            let Some(mut record) = tx.read().get_terminal(id)? else {
                return Ok(false);
            };

            if !mutate(&mut record) {
                return Ok(false);
            }

            record.updated_at_ms = updated_at_ms;
            let payload_json = serde_json::to_string(&record)?;

            exec_changed(
                tx.raw(),
                "UPDATE terminals
                 SET chat_id = ?2, created_at_ms = ?3, payload_json = ?4, updated_at_ms = ?5
                 WHERE id = ?1",
                params![
                    record.id.as_str(),
                    record.placement.chat_id().map(ChatId::as_str),
                    u64_to_i64(record.created_at_ms),
                    payload_json,
                    u64_to_i64(updated_at_ms),
                ],
            )
        })
    }

    pub fn update_terminal_meta(
        &mut self,
        id: &TerminalId,
        title: &str,
        cwd: &str,
        shell: &str,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        self.mutate_terminal(id, updated_at_ms, |record| {
            record.title = title.to_string();
            record.cwd = cwd.to_string();
            record.shell = shell.to_string();
            true
        })
    }

    pub fn rename_terminal(
        &mut self,
        id: &TerminalId,
        custom_title: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let normalized = normalize_terminal_custom_title(custom_title);

        self.mutate_terminal(id, updated_at_ms, |record| {
            record.custom_title = normalized;
            true
        })
    }

    pub fn set_terminal_hibernated(
        &mut self,
        id: &TerminalId,
        hibernated: bool,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        self.mutate_terminal(id, updated_at_ms, |record| {
            record.hibernated = hibernated;
            true
        })
    }

    pub fn set_terminal_drawer_open(
        &mut self,
        id: &TerminalId,
        open: bool,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        self.mutate_terminal(id, updated_at_ms, |record| {
            let TerminalPlacement::ChatDrawer { open: slot, .. } = &mut record.placement else {
                return false;
            };

            *slot = open;
            true
        })
    }

    pub fn promote_drawer_to_tab(
        &mut self,
        id: &TerminalId,
        promoted_at_ms: u64,
    ) -> Result<bool, StorageError> {
        self.mutate_terminal(id, promoted_at_ms, |record| {
            if !matches!(record.placement, TerminalPlacement::ChatDrawer { .. }) {
                return false;
            }

            record.placement = TerminalPlacement::WorkspaceTab;
            record.created_at_ms = promoted_at_ms;
            true
        })
    }

    pub fn rebind_chat_drawer(
        &mut self,
        from_chat_id: &ChatId,
        to_chat_id: &ChatId,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        self.transaction(|tx| {
            let Some(mut record) = tx.read().get_chat_drawer(from_chat_id)? else {
                return Ok(false);
            };

            if let TerminalPlacement::ChatDrawer { chat_id, .. } = &mut record.placement {
                *chat_id = to_chat_id.clone();
            }

            record.updated_at_ms = updated_at_ms;
            let payload_json = serde_json::to_string(&record)?;

            exec_changed(
                tx.raw(),
                "UPDATE terminals SET chat_id = ?2, payload_json = ?3, updated_at_ms = ?4
                 WHERE id = ?1",
                params![
                    record.id.as_str(),
                    to_chat_id.as_str(),
                    payload_json,
                    u64_to_i64(updated_at_ms),
                ],
            )
        })
    }

    pub fn delete_terminal(&mut self, id: &TerminalId) -> Result<bool, StorageError> {
        exec_changed(
            self.raw(),
            "DELETE FROM terminals WHERE id = ?1",
            [id.as_str()],
        )
    }
}
