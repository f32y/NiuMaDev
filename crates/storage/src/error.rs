use std::io::Error as IoError;

use rusqlite::{Error as SqliteError, ErrorCode as SqliteErrorCode};
use serde_json::Error as JsonError;
use thiserror::Error;

/// Coarse semantic classification of underlying SQLite errors without exposing `rusqlite`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseErrorType {
    Interrupted,
    ConstraintViolation,
    Busy,
    Other,
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("database error: {message}")]
    Database {
        message: String,
        ty: DatabaseErrorType,
    },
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
    #[error("database actor shut down")]
    Closed,
}

impl StorageError {
    pub fn is_constraint_violation(&self) -> bool {
        matches!(
            self,
            Self::Database {
                ty: DatabaseErrorType::ConstraintViolation,
                ..
            }
        )
    }
}

impl From<SqliteError> for StorageError {
    fn from(error: SqliteError) -> Self {
        let ty = match &error {
            SqliteError::SqliteFailure(ffi, _) => match ffi.code {
                SqliteErrorCode::OperationInterrupted => DatabaseErrorType::Interrupted,
                SqliteErrorCode::ConstraintViolation => DatabaseErrorType::ConstraintViolation,
                SqliteErrorCode::DatabaseBusy | SqliteErrorCode::DatabaseLocked => {
                    DatabaseErrorType::Busy
                }
                _ => DatabaseErrorType::Other,
            },
            _ => DatabaseErrorType::Other,
        };

        Self::Database {
            message: error.to_string(),
            ty,
        }
    }
}
