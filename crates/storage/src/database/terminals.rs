use nmd_base::id::{ChatId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_protocol::terminal::normalize_terminal_custom_title;
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};

use super::{DbRead, DbWrite, i64_to_u64, u64_to_i64};
use crate::error::StorageError;
use crate::records::{TerminalPlacement, TerminalRecord};

const TERMINAL_SELECT_COLUMNS: &str = "id, workspace_id, chat_id, profile_id, cwd, shell,
  title, custom_title, hibernated, drawer_open, created_at_ms, updated_at_ms";

const TERMINAL_SELECT_COLUMNS_ALIASED: &str =
    "t.id, t.workspace_id, t.chat_id, t.profile_id, t.cwd, t.shell,
  t.title, t.custom_title, t.hibernated, t.drawer_open, t.created_at_ms, t.updated_at_ms";

fn map_terminal_row(row: &Row<'_>) -> SqliteResult<TerminalRecord> {
    let id: String = row.get(0)?;
    let workspace_id: String = row.get(1)?;
    let chat_id: Option<String> = row.get(2)?;
    let profile_id: Option<String> = row.get(3)?;
    let cwd: String = row.get(4)?;
    let shell: String = row.get(5)?;
    let title: String = row.get(6)?;
    let custom_title: Option<String> = row.get(7)?;
    let hibernated: i64 = row.get(8)?;
    let drawer_open: i64 = row.get(9)?;
    let created_at_ms: i64 = row.get(10)?;
    let updated_at_ms: i64 = row.get(11)?;

    let placement = match chat_id.filter(|value| !value.is_empty()) {
        Some(chat_id) => TerminalPlacement::ChatDrawer {
            chat_id: ChatId::from(chat_id),
            open: drawer_open == 1,
        },
        None => TerminalPlacement::WorkspaceTab,
    };

    Ok(TerminalRecord {
        id: TerminalId::from(id),
        workspace_id: WorkspaceId::from(workspace_id),
        placement,
        profile_id: profile_id
            .filter(|value| !value.is_empty())
            .map(TerminalProfileId::from),
        cwd,
        shell,
        title,
        custom_title: normalize_terminal_custom_title(custom_title.as_deref()),
        hibernated: hibernated == 1,
        created_at_ms: i64_to_u64(created_at_ms),
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

impl DbRead<'_> {
    pub fn list_terminals(&self) -> Result<Vec<TerminalRecord>, StorageError> {
        let sql = format!(
            "SELECT {TERMINAL_SELECT_COLUMNS_ALIASED}
             FROM terminals t
             JOIN workspaces w ON w.id = t.workspace_id
             WHERE w.removed_at_ms IS NULL
             ORDER BY t.created_at_ms ASC, t.id ASC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([], map_terminal_row)?;

        rows.collect::<SqliteResult<Vec<_>>>()
            .map_err(StorageError::from)
    }

    pub fn list_workspace_terminals(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Vec<TerminalRecord>, StorageError> {
        let sql = format!(
            "SELECT {TERMINAL_SELECT_COLUMNS} FROM terminals
             WHERE workspace_id = ?1
             ORDER BY created_at_ms ASC, id ASC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([workspace_id.as_str()], map_terminal_row)?;

        rows.collect::<SqliteResult<Vec<_>>>()
            .map_err(StorageError::from)
    }

    pub fn get_terminal(&self, id: &TerminalId) -> Result<Option<TerminalRecord>, StorageError> {
        let sql = format!("SELECT {TERMINAL_SELECT_COLUMNS} FROM terminals WHERE id = ?1");

        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row([id.as_str()], map_terminal_row)
            .optional()
            .map_err(StorageError::from)
    }

    pub fn get_chat_drawer(
        &self,
        chat_id: &ChatId,
    ) -> Result<Option<TerminalRecord>, StorageError> {
        let sql = format!("SELECT {TERMINAL_SELECT_COLUMNS} FROM terminals WHERE chat_id = ?1");

        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row([chat_id.as_str()], map_terminal_row)
            .optional()
            .map_err(StorageError::from)
    }
}

impl DbWrite<'_> {
    pub fn upsert_terminal(&mut self, record: &TerminalRecord) -> Result<(), StorageError> {
        let (chat_id, drawer_open) = match &record.placement {
            TerminalPlacement::WorkspaceTab => (None, 0i64),
            TerminalPlacement::ChatDrawer { chat_id, open } => {
                (Some(chat_id.as_str()), i64::from(*open))
            }
        };

        let custom_title = normalize_terminal_custom_title(record.custom_title.as_deref());

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO terminals (
               id, workspace_id, chat_id, profile_id, cwd, shell,
               title, custom_title, hibernated, drawer_open, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET
               workspace_id = excluded.workspace_id,
               chat_id = excluded.chat_id,
               profile_id = excluded.profile_id,
               cwd = excluded.cwd,
               shell = excluded.shell,
               title = excluded.title,
               custom_title = excluded.custom_title,
               hibernated = excluded.hibernated,
               drawer_open = excluded.drawer_open,
               created_at_ms = excluded.created_at_ms,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            record.id.as_str(),
            record.workspace_id.as_str(),
            chat_id,
            record.profile_id.as_deref(),
            record.cwd.as_str(),
            record.shell.as_str(),
            record.title.as_str(),
            custom_title.as_deref(),
            i64::from(record.hibernated),
            drawer_open,
            u64_to_i64(record.created_at_ms),
            u64_to_i64(record.updated_at_ms),
        ])?;

        Ok(())
    }

    pub fn update_terminal_meta(
        &mut self,
        id: &TerminalId,
        title: &str,
        cwd: &str,
        shell: &str,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "UPDATE terminals
             SET title = ?2, cwd = ?3, shell = ?4, updated_at_ms = ?5
             WHERE id = ?1",
        )?;

        let changed = statement.execute(params![
            id.as_str(),
            title,
            cwd,
            shell,
            u64_to_i64(updated_at_ms),
        ])?;

        Ok(changed > 0)
    }

    pub fn rename_terminal(
        &mut self,
        id: &TerminalId,
        custom_title: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let normalized = normalize_terminal_custom_title(custom_title);

        let mut statement = self.raw().prepare_cached(
            "UPDATE terminals
             SET custom_title = ?2, updated_at_ms = ?3
             WHERE id = ?1",
        )?;

        let changed = statement.execute(params![
            id.as_str(),
            normalized.as_deref(),
            u64_to_i64(updated_at_ms),
        ])?;

        Ok(changed > 0)
    }

    pub fn set_terminal_hibernated(
        &mut self,
        id: &TerminalId,
        hibernated: bool,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "UPDATE terminals
             SET hibernated = ?2, updated_at_ms = ?3
             WHERE id = ?1",
        )?;

        let changed = statement.execute(params![
            id.as_str(),
            i64::from(hibernated),
            u64_to_i64(updated_at_ms),
        ])?;

        Ok(changed > 0)
    }

    pub fn set_terminal_drawer_open(
        &mut self,
        id: &TerminalId,
        open: bool,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "UPDATE terminals
             SET drawer_open = ?2, updated_at_ms = ?3
             WHERE id = ?1 AND chat_id IS NOT NULL",
        )?;

        let changed = statement.execute(params![
            id.as_str(),
            i64::from(open),
            u64_to_i64(updated_at_ms),
        ])?;

        Ok(changed > 0)
    }

    pub fn promote_drawer_to_tab(
        &mut self,
        id: &TerminalId,
        promoted_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "UPDATE terminals
             SET chat_id = NULL, drawer_open = 0, created_at_ms = ?2, updated_at_ms = ?2
             WHERE id = ?1 AND chat_id IS NOT NULL",
        )?;

        let changed = statement.execute(params![id.as_str(), u64_to_i64(promoted_at_ms)])?;

        Ok(changed > 0)
    }

    pub fn rebind_chat_drawer(
        &mut self,
        from_chat_id: &ChatId,
        to_chat_id: &ChatId,
        updated_at_ms: u64,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "UPDATE terminals
             SET chat_id = ?2, updated_at_ms = ?3
             WHERE chat_id = ?1",
        )?;

        let changed = statement.execute(params![
            from_chat_id.as_str(),
            to_chat_id.as_str(),
            u64_to_i64(updated_at_ms),
        ])?;

        Ok(changed > 0)
    }

    pub fn delete_terminal(&mut self, id: &TerminalId) -> Result<bool, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("DELETE FROM terminals WHERE id = ?1")?;

        let changed = statement.execute([id.as_str()])?;

        Ok(changed > 0)
    }
}
