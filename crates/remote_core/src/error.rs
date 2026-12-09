use thiserror::Error;

#[derive(Debug, Error)]
pub enum RemoteCoreError {
    #[error("invalid format: {0}")]
    Malformed(&'static str),
    #[error(
        "unsupported protocol version: offered {offered_min}..={offered_max}, supported {supported}"
    )]
    VersionMismatch {
        offered_min: u8,
        offered_max: u8,
        supported: u8,
    },
    #[error("noise handshake or transport error: {0}")]
    Noise(String),
    #[error("crypto operation failed: {0}")]
    Crypto(&'static str),
    #[error("payload exceeds limit ({actual} > {limit} bytes)")]
    PayloadTooLarge { actual: usize, limit: usize },
    #[error("frame reassembly limit exceeded: {0}")]
    ReassemblyLimit(&'static str),
    #[error("pairing URI error: {0}")]
    PairingUri(String),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("random generator failure")]
    Random,
}

impl From<snow::Error> for RemoteCoreError {
    fn from(value: snow::Error) -> Self {
        Self::Noise(value.to_string())
    }
}
