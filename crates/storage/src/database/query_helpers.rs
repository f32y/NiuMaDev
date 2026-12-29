//! Shared SQLite row decoding (`RowCursor`), dynamic `UPDATE` builder (`UpdateBuilder`),
//! tolerant JSON decoding, and incremental backfill cursor persistence (`BackfillCursor`).

use nmd_base::FieldPatch;
use rusqlite::types::{FromSql, Type, Value as SqlValue};
use rusqlite::{
    Connection, Error as SqlError, OptionalExtension, Params, Result as SqliteResult, Row, params,
    params_from_iter,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::database::{
    DbWrite, i64_to_u64, now_ms, parse_string_array_json, parse_validated_array_json, u64_to_i64,
};
use crate::error::StorageError;

/// Prepares and caches `sql`, maps every returned row, and collects them into `C`.
pub(super) fn query_collect<C, T, P>(
    conn: &Connection,
    sql: &str,
    params: P,
    mapper: impl FnMut(&Row<'_>) -> SqliteResult<T>,
) -> Result<C, StorageError>
where
    C: FromIterator<T>,
    P: Params,
{
    let mut statement = conn.prepare_cached(sql)?;
    let rows = statement.query_map(params, mapper)?;
    rows.collect::<SqliteResult<C>>()
        .map_err(StorageError::from)
}

/// Prepares and caches `sql`, maps every returned row, and collects them into a `Vec`.
pub(super) fn query_all<T, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    mapper: impl FnMut(&Row<'_>) -> SqliteResult<T>,
) -> Result<Vec<T>, StorageError> {
    query_collect(conn, sql, params, mapper)
}

/// Prepares and caches `sql`, mapping the single expected row.
pub(super) fn query_row_cached<T, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    mapper: impl FnOnce(&Row<'_>) -> SqliteResult<T>,
) -> Result<T, StorageError> {
    conn.prepare_cached(sql)?
        .query_row(params, mapper)
        .map_err(StorageError::from)
}

/// Prepares and caches `sql`, returning the single column-0 scalar value.
pub(super) fn query_scalar<T: FromSql, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<T, StorageError> {
    query_row_cached(conn, sql, params, |row| row.get(0))
}

/// Prepares and caches `sql`, returning `Ok(None)` when no row matches.
pub(super) fn query_opt<T, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
    mapper: impl FnMut(&Row<'_>) -> SqliteResult<T>,
) -> Result<Option<T>, StorageError> {
    let mut statement = conn.prepare_cached(sql)?;
    statement
        .query_row(params, mapper)
        .optional()
        .map_err(StorageError::from)
}

/// Prepares and caches `sql`, returning the optional column-0 scalar value.
pub(super) fn query_opt_scalar<T: FromSql, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Option<T>, StorageError> {
    query_opt(conn, sql, params, |row| row.get(0))
}

/// Prepares and caches an existence query (`SELECT 1 FROM ... LIMIT 1`).
pub(super) fn exists_cached<P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<bool, StorageError> {
    Ok(query_opt_scalar::<i64, _>(conn, sql, params)? == Some(1))
}

/// Prepares and caches a single-column text query and wraps each value into `Id`.
pub(super) fn query_ids<Id: From<String>, P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<Id>, StorageError> {
    query_all(conn, sql, params, |row| {
        Ok(Id::from(row.get::<_, String>(0)?))
    })
}

/// Prepares and caches `sql` and executes it, returning the number of affected rows.
pub(super) fn exec_cached<P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<usize, StorageError> {
    Ok(conn.prepare_cached(sql)?.execute(params)?)
}

/// Prepares and caches `sql`, returning `true` if at least one row was affected.
pub(super) fn exec_changed<P: Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<bool, StorageError> {
    Ok(exec_cached(conn, sql, params)? > 0)
}

/// Replaces `*slot` when `value` is `Some`.
pub(super) fn apply_opt<T>(slot: &mut T, value: Option<T>) {
    if let Some(next) = value {
        *slot = next;
    }
}

#[inline(never)]
fn parse_json_value(raw: &str) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_slice(raw.as_bytes())
}

/// Decodes a required JSON column value into `T`, returning a `FromSqlConversionFailure` on
/// invalid JSON.
pub(super) fn decode_json_column<T: DeserializeOwned>(raw: &str, col: usize) -> SqliteResult<T> {
    parse_json_value(raw)
        .and_then(serde_json::from_value)
        .map_err(|err| SqlError::FromSqlConversionFailure(col, Type::Text, Box::new(err)))
}

/// Decodes column 0 (`payload_json`) directly into `T`.
pub(super) fn decode_payload_row<T: DeserializeOwned>(row: &Row<'_>) -> SqliteResult<T> {
    let raw: String = row.get(0)?;
    decode_json_column(&raw, 0)
}

/// Tolerantly decodes a JSON column value, logging a structured warning and returning `None` on
/// corruption so one malformed field never breaks reading the rest of the table.
pub(crate) fn parse_json_logged<T: DeserializeOwned>(raw: &str, context: &str) -> Option<T> {
    match parse_json_value(raw).and_then(serde_json::from_value::<T>) {
        Ok(value) => Some(value),
        Err(error) => {
            warn!(context, %error, "ignoring corrupted JSON column value");
            None
        }
    }
}

/// Sequential column reader over a `rusqlite::Row` that eliminates error-prone numeric column
/// indices (`row.get(0)..row.get(N)`).
pub(crate) struct RowCursor<'a, 'row> {
    row: &'a Row<'row>,
    index: usize,
}

impl<'a, 'row> RowCursor<'a, 'row> {
    pub(crate) fn new(row: &'a Row<'row>) -> Self {
        Self { row, index: 0 }
    }

    pub(crate) fn next<T: FromSql>(&mut self) -> SqliteResult<T> {
        let value = self.row.get(self.index)?;
        self.index += 1;
        Ok(value)
    }

    pub(crate) fn text(&mut self) -> SqliteResult<String> {
        self.next()
    }

    pub(crate) fn opt_text(&mut self) -> SqliteResult<Option<String>> {
        self.next()
    }

    pub(crate) fn opt_non_empty_text(&mut self) -> SqliteResult<Option<String>> {
        Ok(self.opt_text()?.filter(|value| !value.is_empty()))
    }

    pub(crate) fn id<T: From<String>>(&mut self) -> SqliteResult<T> {
        Ok(T::from(self.text()?))
    }

    pub(crate) fn opt_id<T: From<String>>(&mut self) -> SqliteResult<Option<T>> {
        Ok(self.opt_non_empty_text()?.map(T::from))
    }

    pub(crate) fn bool_nonzero(&mut self) -> SqliteResult<bool> {
        Ok(self.next::<i64>()? != 0)
    }

    pub(crate) fn bool_eq_one(&mut self) -> SqliteResult<bool> {
        Ok(self.next::<i64>()? == 1)
    }

    pub(crate) fn u64_ms(&mut self) -> SqliteResult<u64> {
        Ok(i64_to_u64(self.next::<i64>()?))
    }

    pub(crate) fn opt_u64_ms(&mut self) -> SqliteResult<Option<u64>> {
        Ok(self.next::<Option<i64>>()?.map(i64_to_u64))
    }

    pub(crate) fn opt_u32_clamped(&mut self) -> SqliteResult<Option<u32>> {
        Ok(self.next::<Option<i64>>()?.map(|value| value.max(0) as u32))
    }

    pub(super) fn json<T: DeserializeOwned>(&mut self) -> SqliteResult<T> {
        let col = self.index;
        let raw = self.text()?;
        decode_json_column(&raw, col)
    }

    pub(super) fn json_or_default<T: DeserializeOwned + Default>(
        &mut self,
        context: &str,
    ) -> SqliteResult<T> {
        let raw: String = self.text()?;
        Ok(parse_json_logged(&raw, context).unwrap_or_default())
    }

    pub(crate) fn opt_json<T: DeserializeOwned>(
        &mut self,
        context: &str,
    ) -> SqliteResult<Option<T>> {
        let raw: Option<String> = self.opt_text()?;
        Ok(raw
            .as_deref()
            .and_then(|raw| parse_json_logged(raw, context)))
    }

    pub(crate) fn json_array<T: DeserializeOwned>(
        &mut self,
        context: &str,
    ) -> SqliteResult<Vec<T>> {
        let raw: Option<String> = self.opt_text()?;
        Ok(parse_validated_array_json::<T>(raw.as_deref(), context))
    }

    pub(crate) fn string_array(&mut self, context: &str) -> SqliteResult<Vec<String>> {
        let raw: Option<String> = self.opt_text()?;
        Ok(parse_string_array_json(raw.as_deref(), context))
    }
}

/// Dynamic `UPDATE <table> SET col = ?, ... WHERE <pk> = ?` builder for sparse `Patch` structs.
#[derive(Default)]
pub(super) struct UpdateBuilder {
    sets: Vec<String>,
    values: Vec<SqlValue>,
}

impl UpdateBuilder {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }

    pub(super) fn set(&mut self, column: &'static str, value: SqlValue) -> &mut Self {
        self.sets.push(format!("{column} = ?"));
        self.values.push(value);
        self
    }

    pub(super) fn set_text(&mut self, column: &'static str, value: impl Into<String>) -> &mut Self {
        self.set(column, SqlValue::Text(value.into()))
    }

    pub(super) fn set_opt_text(&mut self, column: &'static str, value: Option<&str>) -> &mut Self {
        if let Some(value) = value {
            self.set_text(column, value);
        }
        self
    }

    pub(super) fn set_opt_bool(&mut self, column: &'static str, value: Option<bool>) -> &mut Self {
        if let Some(value) = value {
            self.set(column, SqlValue::Integer(i64::from(value)));
        }
        self
    }

    pub(super) fn set_opt_i64(&mut self, column: &'static str, value: Option<i64>) -> &mut Self {
        if let Some(value) = value {
            self.set(column, SqlValue::Integer(value));
        }
        self
    }

    pub(super) fn set_opt_u64(&mut self, column: &'static str, value: Option<u64>) -> &mut Self {
        if let Some(value) = value {
            self.set(column, SqlValue::Integer(u64_to_i64(value)));
        }
        self
    }

    pub(super) fn set_opt_mapped_text<T>(
        &mut self,
        column: &'static str,
        value: Option<T>,
        map: impl FnOnce(T) -> &'static str,
    ) -> &mut Self {
        if let Some(value) = value {
            self.set_text(column, map(value));
        }
        self
    }

    fn patch_value<T>(
        &mut self,
        column: &'static str,
        patch: &FieldPatch<T>,
        map: impl FnOnce(&T) -> SqlValue,
    ) -> &mut Self {
        match patch {
            FieldPatch::Unchanged => self,
            FieldPatch::Clear => self.set(column, SqlValue::Null),
            FieldPatch::Set(value) => self.set(column, map(value)),
        }
    }

    pub(super) fn patch_text<T: AsRef<str>>(
        &mut self,
        column: &'static str,
        patch: &FieldPatch<T>,
    ) -> &mut Self {
        self.patch_value(column, patch, |v| SqlValue::Text(v.as_ref().to_string()))
    }

    pub(super) fn patch_u32(&mut self, column: &'static str, patch: FieldPatch<u32>) -> &mut Self {
        self.patch_value(column, &patch, |v| SqlValue::Integer(i64::from(*v)))
    }

    pub(super) fn patch_u64(&mut self, column: &'static str, patch: FieldPatch<u64>) -> &mut Self {
        self.patch_value(column, &patch, |v| SqlValue::Integer(u64_to_i64(*v)))
    }

    pub(super) fn set_opt_json<T: Serialize>(
        &mut self,
        column: &'static str,
        value: Option<&T>,
    ) -> Result<&mut Self, StorageError> {
        if let Some(value) = value {
            self.set_text(column, serde_json::to_string(value)?);
        }
        Ok(self)
    }

    pub(super) fn execute_returning<T>(
        mut self,
        conn: &Connection,
        table: &str,
        pk_col: &str,
        pk_value: impl Into<String>,
        returning_cols: &str,
        mapper: impl FnMut(&Row<'_>) -> SqliteResult<T>,
    ) -> Result<Option<T>, StorageError> {
        self.values.push(SqlValue::Text(pk_value.into()));

        let sql = format!(
            "UPDATE {table}
             SET {}
             WHERE {pk_col} = ?
             RETURNING {returning_cols}",
            self.sets.join(", ")
        );
        let mut statement = conn.prepare(&sql)?;
        statement
            .query_row(params_from_iter(self.values), mapper)
            .optional()
            .map_err(StorageError::from)
    }
}

/// Persistent keyset cursor stored in `app_state` for incremental background backfills
/// (shared across global FTS indexing and chat recap statistics).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BackfillCursor {
    pub(super) done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) before_rowid: Option<i64>,
}

impl BackfillCursor {
    pub(super) fn read(conn: &Connection, state_key: &str) -> Result<Self, StorageError> {
        let Some(raw): Option<String> = query_opt_scalar(
            conn,
            "SELECT value_json FROM app_state WHERE key = ?1",
            [state_key],
        )?
        else {
            return Ok(Self {
                done: true,
                before_rowid: None,
            });
        };

        let trimmed = raw.trim();

        if trimmed == "true" {
            return Ok(Self {
                done: true,
                before_rowid: None,
            });
        }
        if trimmed == "false" {
            return Ok(Self {
                done: false,
                before_rowid: None,
            });
        }

        Ok(serde_json::from_str::<Self>(trimmed).unwrap_or(Self {
            done: true,
            before_rowid: None,
        }))
    }

    pub(super) fn write(&self, conn: &Connection, state_key: &str) -> Result<(), StorageError> {
        let encoded = serde_json::to_string(self)?;

        exec_cached(
            conn,
            "INSERT INTO app_state (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
               value_json = excluded.value_json,
               updated_at_ms = excluded.updated_at_ms",
            params![state_key, encoded, u64_to_i64(now_ms())],
        )?;

        Ok(())
    }
}

/// Outcome returned by one incremental reverse-rowid backfill step over `transcript_items`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BackfillBatchOutcome {
    pub(super) indexed_count: usize,
    pub(super) remaining_items: usize,
    pub(super) done: bool,
}

/// Executes one incremental reverse-rowid backfill batch over `transcript_items` inside a
/// transaction, persisting the updated [`BackfillCursor`] under `state_key`.
///
/// `process_batch` receives `(conn, rows)` and returns `(indexed_count, processed_rows, min_rowid)`.
pub(super) fn run_transcript_rowid_backfill<R>(
    writer: &mut DbWrite<'_>,
    state_key: &str,
    select_sql: &str,
    batch_size: usize,
    map_row: impl FnMut(&Row<'_>) -> SqliteResult<R>,
    process_batch: impl FnOnce(&Connection, &[R]) -> Result<(usize, usize, i64), StorageError>,
) -> Result<BackfillBatchOutcome, StorageError> {
    let state = BackfillCursor::read(writer.raw(), state_key)?;

    if state.done {
        return Ok(BackfillBatchOutcome {
            indexed_count: 0,
            remaining_items: 0,
            done: true,
        });
    }

    let safe_batch = batch_size.max(1) as i64;

    writer.transaction(|tx| {
        let rows = query_all(
            tx.raw(),
            select_sql,
            params![state.before_rowid, safe_batch],
            map_row,
        )?;

        if rows.is_empty() {
            BackfillCursor {
                done: true,
                before_rowid: None,
            }
            .write(tx.raw(), state_key)?;

            return Ok(BackfillBatchOutcome {
                indexed_count: 0,
                remaining_items: 0,
                done: true,
            });
        }

        let (indexed_count, processed_rows, min_rowid) = process_batch(tx.raw(), &rows)?;
        let reached_end = processed_rows == rows.len() && (rows.len() as i64) < safe_batch;

        let remaining_items = if reached_end {
            0
        } else {
            let count: i64 = query_scalar(
                tx.raw(),
                "SELECT COUNT(*) FROM transcript_items WHERE rowid < ?1",
                [min_rowid],
            )?;
            count.max(0) as usize
        };

        let done = reached_end || remaining_items == 0;

        BackfillCursor {
            done,
            before_rowid: (!done).then_some(min_rowid),
        }
        .write(tx.raw(), state_key)?;

        Ok(BackfillBatchOutcome {
            indexed_count,
            remaining_items,
            done,
        })
    })
}

#[cfg(test)]
mod tests {
    use nmd_base::FieldPatch;
    use rusqlite::Connection;

    use super::{BackfillCursor, RowCursor, UpdateBuilder};

    #[test]
    fn row_cursor_decodes_sequential_columns_and_handles_corrupt_json() {
        let conn = Connection::open_in_memory().unwrap();

        conn.execute_batch(
            "CREATE TABLE sample (a TEXT, b TEXT, c INTEGER, d INTEGER, e TEXT, f TEXT);
             INSERT INTO sample VALUES ('id-1', '', 1, 42, '{\"bad', '[\"x\",\"y\"]');",
        )
        .unwrap();

        let (id, empty, flag, ts, parsed_json, arr) = conn
            .query_row("SELECT a, b, c, d, e, f FROM sample", [], |row| {
                let mut c = RowCursor::new(row);
                let id: String = c.text()?;
                let empty = c.opt_non_empty_text()?;
                let flag = c.bool_eq_one()?;
                let ts = c.u64_ms()?;
                let parsed_json: Vec<String> = c.json_or_default("sample.e")?;
                let arr = c.string_array("sample.f")?;
                Ok((id, empty, flag, ts, parsed_json, arr))
            })
            .unwrap();

        assert_eq!(id, "id-1");
        assert_eq!(empty, None);
        assert!(flag);
        assert_eq!(ts, 42);
        assert!(parsed_json.is_empty());
        assert_eq!(arr, vec!["x", "y"]);
    }

    #[test]
    fn update_builder_applies_sparse_patches_and_returns_row() {
        let conn = Connection::open_in_memory().unwrap();

        conn.execute_batch(
            "CREATE TABLE items (id TEXT PRIMARY KEY, title TEXT, note TEXT, count INTEGER);
             INSERT INTO items VALUES ('k1', 'old', 'keep', 1);",
        )
        .unwrap();

        let mut builder = UpdateBuilder::new();
        builder
            .set_opt_text("title", Some("new"))
            .patch_text("note", &FieldPatch::<String>::Clear)
            .set_opt_i64("count", Some(7));

        let updated: Option<(String, Option<String>, i64)> = builder
            .execute_returning(&conn, "items", "id", "k1", "title, note, count", |row| {
                let mut c = RowCursor::new(row);
                Ok((c.text()?, c.opt_text()?, c.next()?))
            })
            .unwrap();

        assert_eq!(updated, Some(("new".to_string(), None, 7)));
    }

    #[test]
    fn backfill_cursor_round_trips_and_handles_legacy_bool_strings() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE app_state (key TEXT PRIMARY KEY, value_json TEXT NOT NULL, updated_at_ms INTEGER NOT NULL);",
        )
        .unwrap();

        assert_eq!(
            BackfillCursor::read(&conn, "k").unwrap(),
            BackfillCursor {
                done: true,
                before_rowid: None
            }
        );

        conn.execute("INSERT INTO app_state VALUES ('k', 'false', 1)", [])
            .unwrap();

        assert_eq!(
            BackfillCursor::read(&conn, "k").unwrap(),
            BackfillCursor {
                done: false,
                before_rowid: None
            }
        );

        let next = BackfillCursor {
            done: false,
            before_rowid: Some(123),
        };
        next.write(&conn, "k").unwrap();
        assert_eq!(BackfillCursor::read(&conn, "k").unwrap(), next);
    }
}
