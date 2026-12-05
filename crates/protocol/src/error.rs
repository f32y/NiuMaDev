use std::fmt::{Display, Formatter, Result as FmtResult};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomainErrorCode {
    InvalidRequest,
    Forbidden,
    NotFound,
    NotReady,
    Busy,
    AlreadyResolved,
    AuthRequired,
    Unsupported,
    Internal,
}

impl Display for DomainErrorCode {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        let label = match self {
            Self::InvalidRequest => "invalid_request",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::NotReady => "not_ready",
            Self::Busy => "busy",
            Self::AlreadyResolved => "already_resolved",
            Self::AuthRequired => "auth_required",
            Self::Unsupported => "unsupported",
            Self::Internal => "internal",
        };

        formatter.write_str(label)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Error)]
#[serde(rename_all = "camelCase")]
#[error("{code}: {message}")]
pub struct DomainError {
    pub code: DomainErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl DomainError {
    pub fn new(code: DomainErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());

        self
    }
}
