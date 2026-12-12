pub mod app_state;
pub mod background_tasks;
pub mod chats;
pub mod external_cache;
pub mod mcp;
pub mod providers;
pub mod remote;
pub mod search;
pub mod subagents;
pub mod terminals;
pub mod transcripts;
pub mod workspaces;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io};

use rusqlite::Connection;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tracing::{info, warn};

use crate::error::StorageError;
use crate::migrations::{get_schema_version, run_migrations};
use crate::records::StorageStats;

static SAVEPOINT_COUNTER: AtomicU64 = AtomicU64::new(1);

const PREPARED_STATEMENT_CACHE_CAPACITY: usize = 64;

pub struct SqliteDatabase {
    conn: Connection,
    db_path: Option<PathBuf>,
}

impl SqliteDatabase {
    /// Migrates a SQLite database file (together with any `-wal` or `-journal` sidecars) from
    /// `legacy_path` to `target_path` when `target_path` does not yet exist and `legacy_path`
    /// does. Returns `Ok(true)` if migration was performed, or `Ok(false)` if skipped.
    ///
    /// Durable sidecars (`-wal`, `-journal`) are moved before the main database file so an
    /// interrupted migration can resume on the next launch without losing uncheckpointed WAL
    /// frames. Any `-shm` shared-memory index files are removed so SQLite rebuilds a fresh index
    /// from the migrated WAL on open.
    pub fn migrate_file_if_needed(
        legacy_path: impl AsRef<Path>,
        target_path: impl AsRef<Path>,
    ) -> Result<bool, StorageError> {
        let legacy_path = legacy_path.as_ref();
        let target_path = target_path.as_ref();

        if legacy_path == target_path {
            return Ok(false);
        }

        if target_path.try_exists()? {
            if legacy_path.try_exists()? {
                warn!(
                    legacy = %legacy_path.display(),
                    target = %target_path.display(),
                    "both legacy and target SQLite databases exist; keeping target database unchanged"
                );
            }

            return Ok(false);
        }

        if !legacy_path.try_exists()? {
            return Ok(false);
        }

        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }

        remove_file_if_exists(&sqlite_sidecar_path(target_path, "-shm"))?;

        let mut moved_sidecars = Vec::new();

        for suffix in ["-wal", "-journal"] {
            let legacy_sidecar = sqlite_sidecar_path(legacy_path, suffix);

            if legacy_sidecar.try_exists()? {
                let target_sidecar = sqlite_sidecar_path(target_path, suffix);

                if let Err(error) = fs::rename(&legacy_sidecar, &target_sidecar) {
                    rollback_renamed_files(&moved_sidecars);

                    return Err(error.into());
                }

                moved_sidecars.push((legacy_sidecar, target_sidecar));
            }
        }

        if let Err(error) = fs::rename(legacy_path, target_path) {
            rollback_renamed_files(&moved_sidecars);

            return Err(error.into());
        }

        let legacy_shm = sqlite_sidecar_path(legacy_path, "-shm");

        if let Err(error) = remove_file_if_exists(&legacy_shm) {
            warn!(
                path = %legacy_shm.display(),
                %error,
                "failed to remove legacy SQLite -shm sidecar after migration"
            );
        }

        info!(
            legacy = %legacy_path.display(),
            target = %target_path.display(),
            "migrated legacy SQLite database file"
        );

        Ok(true)
    }

    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = db_path.as_ref().to_path_buf();

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let conn = Connection::open(&path)?;

        configure_connection(&conn, true)?;
        run_migrations(&conn)?;

        Ok(Self {
            conn,
            db_path: Some(path),
        })
    }

    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;

        configure_connection(&conn, false)?;
        run_migrations(&conn)?;

        Ok(Self {
            conn,
            db_path: None,
        })
    }

    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    pub fn schema_version(&self) -> Result<u32, StorageError> {
        get_schema_version(&self.conn)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn incremental_vacuum(&self, pages: u32) {
        if self.db_path.is_none() {
            return;
        }

        let sql = format!("PRAGMA incremental_vacuum({pages});");

        if let Err(error) = self.conn.execute_batch(&sql) {
            warn!(%error, pages, "sqlite incremental_vacuum failed");
        }
    }

    pub fn savepoint<T>(
        &self,
        f: impl FnOnce() -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let id = SAVEPOINT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("nmt_sp_{id}");

        self.conn.execute_batch(&format!("SAVEPOINT {name};"))?;

        match f() {
            Ok(value) => {
                self.conn
                    .execute_batch(&format!("RELEASE SAVEPOINT {name};"))?;

                Ok(value)
            }
            Err(error) => {
                let _ = self
                    .conn
                    .execute_batch(&format!("ROLLBACK TO SAVEPOINT {name};"));

                let _ = self
                    .conn
                    .execute_batch(&format!("RELEASE SAVEPOINT {name};"));

                Err(error)
            }
        }
    }

    pub fn get_storage_stats(&self) -> Result<StorageStats, StorageError> {
        let workspace_count: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM workspaces")?
            .query_row([], |row| row.get(0))?;

        let open_chat_count: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM chats WHERE lifecycle != 'archived'")?
            .query_row([], |row| row.get(0))?;

        let archived_chat_count: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM chats WHERE lifecycle = 'archived'")?
            .query_row([], |row| row.get(0))?;

        let transcript_item_count: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM transcript_items")?
            .query_row([], |row| row.get(0))?;

        let deleted_tombstone_count: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM deleted_chats")?
            .query_row([], |row| row.get(0))?;

        let db_size_bytes = self
            .db_path
            .as_deref()
            .and_then(|path| fs::metadata(path).ok().map(|meta| meta.len()));

        Ok(StorageStats {
            db_path: self.db_path.clone(),
            db_size_bytes,
            workspace_count: i64_to_u64(workspace_count),
            open_chat_count: i64_to_u64(open_chat_count),
            archived_chat_count: i64_to_u64(archived_chat_count),
            transcript_item_count: i64_to_u64(transcript_item_count),
            deleted_tombstone_count: i64_to_u64(deleted_tombstone_count),
        })
    }

    /// Returns the row count of `deleted_chats` without scanning other tables.
    pub fn count_deleted_tombstones(&self) -> Result<u64, StorageError> {
        let count: i64 = self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM deleted_chats")?
            .query_row([], |row| row.get(0))?;

        Ok(i64_to_u64(count))
    }

    pub fn clear_transcript_cache(&self) -> Result<usize, StorageError> {
        let changes = self.savepoint(|| {
            search::delete_all_search_docs(&self.conn)?;

            let mut stmt = self.conn.prepare_cached("DELETE FROM transcript_items")?;

            let deleted = stmt.execute([])?;

            self.conn
                .prepare_cached(
                    "DELETE FROM transcript_media_refs WHERE source_kind IN ('transcript', 'subagent')",
                )?
                .execute([])?;

            self.clear_all_subagents()?;
            self.clear_all_background_tasks()?;

            Ok(deleted)
        })?;

        self.incremental_vacuum(200);

        Ok(changes)
    }
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();

    os.push(suffix);

    PathBuf::from(os)
}

fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn rollback_renamed_files(moved: &[(PathBuf, PathBuf)]) {
    for (legacy, target) in moved.iter().rev() {
        if let Err(error) = fs::rename(target, legacy) {
            warn!(
                from = %target.display(),
                to = %legacy.display(),
                %error,
                "failed to roll back moved SQLite sidecar during migration failure"
            );
        }
    }
}

fn configure_connection(conn: &Connection, is_file: bool) -> Result<(), StorageError> {
    conn.pragma_update(None, "foreign_keys", "ON")?;

    if is_file {
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }

    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.set_prepared_statement_cache_capacity(PREPARED_STATEMENT_CACHE_CAPACITY);

    Ok(())
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

pub(super) fn u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub(super) fn i64_to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

pub(super) fn parse_string_array_json(raw: Option<&str>, context: &str) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };

    match serde_json::from_str::<Vec<String>>(raw) {
        Ok(items) => items,
        Err(error) => {
            warn!(context, %error, "failed to parse string array JSON");

            Vec::new()
        }
    }
}

pub(super) fn parse_validated_array_json<T: DeserializeOwned>(
    raw: Option<&str>,
    context: &str,
) -> Vec<T> {
    let Some(raw) = raw else {
        return Vec::new();
    };

    let values = match serde_json::from_str::<Vec<Value>>(raw) {
        Ok(values) => values,
        Err(error) => {
            warn!(context, %error, "failed to parse JSON array");

            return Vec::new();
        }
    };

    let mut parsed = Vec::with_capacity(values.len());

    for (index, item) in values.into_iter().enumerate() {
        match serde_json::from_value::<T>(item) {
            Ok(decoded) => parsed.push(decoded),
            Err(error) => {
                warn!(context, index, %error, "skipping invalid JSON array element");
            }
        }
    }

    parsed
}

#[allow(dead_code)]
pub(super) fn parse_json_object(raw: &str, context: &str) -> Map<String, Value> {
    match serde_json::from_str::<Map<String, Value>>(raw) {
        Ok(map) => map,
        Err(error) => {
            warn!(context, %error, "failed to parse JSON object");

            Map::new()
        }
    }
}
