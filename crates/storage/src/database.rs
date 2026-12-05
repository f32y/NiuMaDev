mod app_state;
mod background_tasks;
mod chats;
mod external_cache;
mod mcp;
mod providers;
mod remote;
mod subagents;
mod transcripts;
mod workspaces;

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::error::StorageError;
use crate::migrations::run_migrations;
use crate::records::StorageStats;

pub struct SqliteDatabase {
    pub(super) conn: Connection,
    db_path: Option<PathBuf>,
    savepoint_depth: Cell<u32>,
}

impl SqliteDatabase {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(&path)?;

        configure_connection(&conn, true)?;
        run_migrations(&conn)?;

        Ok(Self {
            conn,
            db_path: Some(path),
            savepoint_depth: Cell::new(0),
        })
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;

        configure_connection(&conn, false)?;
        run_migrations(&conn)?;

        Ok(Self {
            conn,
            db_path: None,
            savepoint_depth: Cell::new(0),
        })
    }

    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    pub fn schema_version(&self) -> Result<i32, StorageError> {
        let version: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;

        Ok(version)
    }

    pub fn shrink_memory(&self) -> Result<(), StorageError> {
        let _ = self
            .conn
            .execute_batch("PRAGMA wal_checkpoint(PASSIVE); PRAGMA shrink_memory;");

        Ok(())
    }

    pub fn get_storage_stats(&self) -> Result<StorageStats, StorageError> {
        let workspace_count = self.count_rows("SELECT COUNT(*) FROM workspaces")?;

        let open_chat_count =
            self.count_rows("SELECT COUNT(*) FROM sessions WHERE lifecycle = 'open'")?;

        let archived_chat_count =
            self.count_rows("SELECT COUNT(*) FROM sessions WHERE lifecycle = 'archived'")?;

        let transcript_item_count = self.count_rows("SELECT COUNT(*) FROM transcript_items")?;
        let deleted_tombstone_count = self.count_rows("SELECT COUNT(*) FROM deleted_sessions")?;

        Ok(StorageStats {
            db_path: self.db_path.clone(),
            db_size_bytes: self.db_path.as_deref().and_then(measure_db_size_bytes),
            workspace_count,
            open_chat_count,
            archived_chat_count,
            transcript_item_count,
            deleted_tombstone_count,
        })
    }

    pub(crate) fn savepoint<T>(
        &self,
        action: impl FnOnce() -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let depth = self.savepoint_depth.get();
        let name = format!("sp_{depth}");

        self.savepoint_depth.set(depth + 1);
        self.conn.execute_batch(&format!("SAVEPOINT {name}"))?;

        let result = action();

        self.savepoint_depth.set(depth);

        match result {
            Ok(value) => {
                self.conn
                    .execute_batch(&format!("RELEASE SAVEPOINT {name}"))?;

                Ok(value)
            }
            Err(error) => {
                let _ = self.conn.execute_batch(&format!(
                    "ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name};"
                ));

                Err(error)
            }
        }
    }

    fn count_rows(&self, sql: &str) -> Result<u64, StorageError> {
        let mut statement = self.conn.prepare_cached(sql)?;

        let count: i64 = statement.query_row([], |row| row.get(0))?;

        Ok(i64_to_u64(count))
    }
}

fn configure_connection(conn: &Connection, enable_wal: bool) -> Result<(), StorageError> {
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;

    if enable_wal {
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    }

    conn.execute_batch("PRAGMA cache_size = -4000;")?;

    Ok(())
}

fn measure_db_size_bytes(path: &Path) -> Option<u64> {
    let mut total = fs::metadata(path).ok()?.len();
    let mut wal_name = path.as_os_str().to_os_string();

    wal_name.push("-wal");

    if let Ok(wal_meta) = fs::metadata(PathBuf::from(wal_name)) {
        total = total.saturating_add(wal_meta.len());
    }

    Some(total)
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

pub(super) fn i64_to_u64(value: i64) -> u64 {
    value.max(0) as u64
}

pub(super) fn u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub(super) fn parse_string_array_json(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };

    let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };

    entries
        .into_iter()
        .filter_map(|entry| match entry {
            Value::String(text) if !text.is_empty() => Some(text),
            _ => None,
        })
        .collect()
}

pub(super) fn parse_validated_array_json<T: DeserializeOwned>(raw: Option<&str>) -> Vec<T> {
    let Some(raw) = raw else {
        return Vec::new();
    };

    let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };

    entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<T>(entry).ok())
        .collect()
}

pub(super) fn parse_json_object(raw: &str) -> Map<String, Value> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}
