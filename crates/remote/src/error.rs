use std::io;

use nmd_remote_core::RemoteCoreError;
use nmd_remote_core::protocol::RemoteError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RemoteTransportError {
    #[error("remote core error: {0}")]
    Core(#[from] RemoteCoreError),
    #[error("remote RPC error ({:?}): {}", .0.code, .0.message)]
    Rpc(RemoteError),
    #[error("device was revoked by host")]
    DeviceRevoked,
    #[error("host is offline")]
    HostOffline,
    #[error("relay quota exceeded")]
    RelayQuotaExceeded,
    #[error("protocol version mismatch (host major {host_major})")]
    VersionMismatch { host_major: u8 },
    #[error("connection closed immediately after preface")]
    ClosedAfterPreface,
    #[error("handshake timed out")]
    HandshakeTimeout,
    #[error("request timed out")]
    RequestTimeout,
    #[error("channel closed: {0}")]
    ChannelClosed(String),
    #[error("websocket error: {0}")]
    WebSocket(String),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("configuration error: {0}")]
    Config(String),
    #[error("pairing rejected: {0}")]
    PairingRejected(String),
}
