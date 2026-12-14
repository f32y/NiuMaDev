//! Read-only SQLite helpers for inspecting external third-party session databases without leaking
//! `rusqlite` into higher-level runtime crates.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

#[cfg(any(test, feature = "test-support"))]
use crate::error::StorageError;

/// Raw row projected from Desktop Antigravity's `conversation_summaries.db`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AntigravitySummaryRow {
    pub conversation_id: String,
    pub title: String,
    pub preview: String,
    pub step_count: i64,
    pub last_modified_time: String,
    pub workspace_uris: String,
    pub parent_conversation_id: String,
    pub nesting_depth: i64,
}

/// Reads all rows from a third-party Antigravity `conversation_summaries.db` file in read-only mode.
///
/// Returns an empty list if the file does not exist or cannot be queried.
pub fn read_antigravity_summaries_db(
    db_path: &Path,
    busy_timeout: Duration,
) -> Vec<AntigravitySummaryRow> {
    if !db_path.is_file() {
        return Vec::new();
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let Ok(conn) = Connection::open_with_flags(db_path, flags) else {
        return Vec::new();
    };

    let _ = conn.busy_timeout(busy_timeout);

    let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, title, preview, step_count, last_modified_time, \
         workspace_uris, parent_conversation_id, nesting_depth \
         FROM conversation_summaries",
    ) else {
        return Vec::new();
    };

    let Ok(rows) = stmt.query_map([], |row| {
        Ok(AntigravitySummaryRow {
            conversation_id: row.get(0)?,
            title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            preview: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            step_count: row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            last_modified_time: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            workspace_uris: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            parent_conversation_id: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            nesting_depth: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
        })
    }) else {
        return Vec::new();
    };

    rows.flatten().collect()
}

/// Creates and seeds an Antigravity `conversation_summaries.db` fixture for tests.
#[cfg(any(test, feature = "test-support"))]
pub fn write_antigravity_summaries_db_for_test(
    db_path: &Path,
    rows: &[AntigravitySummaryRow],
) -> Result<(), StorageError> {
    use rusqlite::params;

    let conn = Connection::open(db_path)?;

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL DEFAULT '',
            preview TEXT NOT NULL DEFAULT '',
            step_count INTEGER NOT NULL DEFAULT 0,
            last_modified_time TEXT NOT NULL,
            workspace_uris TEXT NOT NULL,
            parent_conversation_id TEXT NOT NULL DEFAULT '',
            nesting_depth INTEGER NOT NULL DEFAULT 0
        );",
    )?;

    for row in rows {
        conn.execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.conversation_id,
                row.title,
                row.preview,
                row.step_count,
                row.last_modified_time,
                row.workspace_uris,
                row.parent_conversation_id,
                row.nesting_depth,
            ],
        )?;
    }

    Ok(())
}
