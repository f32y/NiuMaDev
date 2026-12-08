use std::io::Error as IoError;

use rusqlite::Error as SqliteError;
use serde_json::Error as JsonError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] SqliteError),
    #[error("io error: {0}")]
    Io(#[from] IoError),
    #[error("json error: {0}")]
    Json(#[from] JsonError),
    #[error("invalid storage input: {0}")]
    InvalidInput(String),
    #[error("secret encryption failed: {0}")]
    Crypto(String),
    #[error("incompatible database schema: {0}")]
    SchemaMismatch(String),
}
