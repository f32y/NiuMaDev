//! Domain error types for `nmd_bot`.

use std::io;

use nmd_chat::ChatError;
use nmd_storage::StorageError;
use thiserror::Error;

pub type BotResult<T> = Result<T, BotError>;

#[derive(Debug, Error)]
pub enum BotError {
    #[error("Not found: {0}")]
    NotFound(String),
    #[error("Conflict: {0}")]
    Conflict(String),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    #[error("Storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("Chat runtime error: {0}")]
    Chat(#[from] ChatError),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("Internal bot runtime error: {0}")]
    Internal(String),
}
