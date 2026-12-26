use nmd_remote::RemoteTransportError;
use nmd_remote_core::RemoteCoreError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error, uniffi::Error)]
pub enum MobileError {
    #[error("{message}")]
    InvalidInput { message: String },
    #[error("{message}")]
    NotConnected { message: String },
    #[error("{message}")]
    PairingFailed { message: String },
    #[error("{message}")]
    RpcFailed { message: String },
    #[error("{message}")]
    Storage { message: String },
    #[error("{message}")]
    Internal { message: String },
}

impl From<RemoteCoreError> for MobileError {
    fn from(err: RemoteCoreError) -> Self {
        match err {
            RemoteCoreError::PairingUri(msg) => Self::PairingFailed { message: msg },
            other => Self::InvalidInput {
                message: other.to_string(),
            },
        }
    }
}

impl From<RemoteTransportError> for MobileError {
    fn from(err: RemoteTransportError) -> Self {
        match err {
            RemoteTransportError::ChannelClosed(_)
            | RemoteTransportError::HostOffline
            | RemoteTransportError::RequestTimeout => Self::NotConnected {
                message: err.to_string(),
            },
            RemoteTransportError::Rpc(rpc) => Self::RpcFailed {
                message: rpc.message,
            },
            RemoteTransportError::Storage(msg) => Self::Storage { message: msg },
            other => Self::Internal {
                message: other.to_string(),
            },
        }
    }
}

pub(crate) fn decode_json<T: DeserializeOwned>(value: Value) -> Result<T, MobileError> {
    serde_json::from_value(value).map_err(|err| MobileError::Internal {
        message: err.to_string(),
    })
}

pub(crate) fn encode_json<T: Serialize>(value: &T) -> Result<String, MobileError> {
    serde_json::to_string(value).map_err(|err| MobileError::Internal {
        message: err.to_string(),
    })
}
