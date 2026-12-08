use std::result;

use libghostty_vt_sys::Result as VtResultCode;
use thiserror::Error;

pub type VtResult<T> = result::Result<T, VtError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum VtError {
    #[error("libghostty-vt allocation failed")]
    OutOfMemory,
    #[error("libghostty-vt received or returned an invalid value")]
    InvalidValue,
    #[error("buffer is too small for libghostty-vt output")]
    OutOfSpace,
    #[error("libghostty-vt value is absent")]
    NoValue,
    #[error("libghostty-vt I/O error")]
    IoError,
    #[error("libghostty-vt limit exceeded")]
    LimitExceeded,
    #[error("libghostty-vt rejected unsafe operation")]
    Rejected,
    #[error("unknown libghostty-vt result code {0}")]
    Unknown(i32),
}

impl VtError {
    pub(crate) fn from_code(code: VtResultCode::Type) -> VtResult<()> {
        match code {
            VtResultCode::SUCCESS => Ok(()),
            VtResultCode::OUT_OF_MEMORY => Err(Self::OutOfMemory),
            VtResultCode::INVALID_VALUE => Err(Self::InvalidValue),
            VtResultCode::OUT_OF_SPACE => Err(Self::OutOfSpace),
            VtResultCode::NO_VALUE => Err(Self::NoValue),
            VtResultCode::IO_ERROR => Err(Self::IoError),
            VtResultCode::LIMIT_EXCEEDED => Err(Self::LimitExceeded),
            VtResultCode::REJECTED => Err(Self::Rejected),
            other => Err(Self::Unknown(other)),
        }
    }

    /// Decode a query result where `NO_VALUE` indicates absence.
    pub(crate) fn optional(code: VtResultCode::Type) -> VtResult<bool> {
        match code {
            VtResultCode::NO_VALUE => Ok(false),
            other => Self::from_code(other).map(|()| true),
        }
    }
}
