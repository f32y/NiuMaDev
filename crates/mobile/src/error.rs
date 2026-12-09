use nmd_remote::RemoteTransportError;
use nmd_remote_core::RemoteCoreError;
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
