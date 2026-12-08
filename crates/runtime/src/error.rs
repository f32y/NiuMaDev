use std::io;

use nmd_protocol::error::{DomainError, DomainErrorCode};
use nmd_storage::error::StorageError;
use thiserror::Error;

/// Unified runtime error type mapping cleanly to protocol `DomainError` responses.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("{0}")]
    Domain(#[from] DomainError),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl RuntimeError {
    pub fn domain(code: DomainErrorCode, message: impl Into<String>) -> Self {
        Self::Domain(DomainError::new(code, message))
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::domain(DomainErrorCode::InvalidRequest, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::domain(DomainErrorCode::NotFound, message)
    }

    pub fn not_ready(message: impl Into<String>) -> Self {
        Self::domain(DomainErrorCode::NotReady, message)
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::domain(DomainErrorCode::Busy, message)
    }

    pub fn already_resolved(message: impl Into<String>) -> Self {
        Self::domain(DomainErrorCode::AlreadyResolved, message)
    }

    pub fn auth_required(message: impl Into<String>) -> Self {
        Self::domain(DomainErrorCode::AuthRequired, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::domain(DomainErrorCode::Unsupported, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::domain(DomainErrorCode::Internal, message)
    }

    pub fn code(&self) -> DomainErrorCode {
        match self {
            Self::Domain(error) => error.code,
            Self::Storage(StorageError::InvalidInput(_)) => DomainErrorCode::InvalidRequest,
            Self::Storage(_) | Self::Io(_) | Self::Json(_) => DomainErrorCode::Internal,
        }
    }

    pub fn to_domain_error(&self) -> DomainError {
        match self {
            Self::Domain(error) => error.clone(),
            other => DomainError::new(other.code(), other.to_string()),
        }
    }

    /// Returns a clean user-facing error message without internal error code prefixes.
    pub fn user_message(&self) -> String {
        match self {
            Self::Domain(error) => error.message.clone(),
            other => other.to_string(),
        }
    }
}
