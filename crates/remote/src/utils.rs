//! Shared transport utilities used across `nmd_remote` modules.

use url::Url;

use crate::error::RemoteTransportError;

/// Shared AAD used to encrypt outbound peer relay access keys in `remote_outbound_peers`.
#[cfg(feature = "host")]
pub(crate) const OUTBOUND_RELAY_KEY_AAD: &[u8] = b"remote:outbound_relay_access_key";

/// Converts an `http(s)://` or `ws(s)://` relay base URL into a normalized `ws(s)://origin` string.
pub fn to_ws_origin(raw_url: &str) -> Result<String, RemoteTransportError> {
    let mut parsed = Url::parse(raw_url.trim())
        .map_err(|err| RemoteTransportError::Config(format!("invalid relay URL: {err}")))?;

    let ws_scheme = match parsed.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        other => {
            return Err(RemoteTransportError::Config(format!(
                "unsupported relay scheme `{other}`"
            )));
        }
    };

    parsed
        .set_scheme(ws_scheme)
        .map_err(|()| RemoteTransportError::Config("failed to set relay ws scheme".into()))?;

    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// Converts an `http(s)://` or `ws(s)://` relay base URL into a normalized `http(s)://origin` string.
#[cfg(feature = "host")]
pub fn to_http_origin(raw_url: &str) -> Result<String, RemoteTransportError> {
    let mut parsed = Url::parse(raw_url.trim())
        .map_err(|err| RemoteTransportError::Config(format!("invalid relay URL: {err}")))?;

    let http_scheme = match parsed.scheme() {
        "https" | "wss" => "https",
        "http" | "ws" => "http",
        other => {
            return Err(RemoteTransportError::Config(format!(
                "unsupported relay scheme `{other}`"
            )));
        }
    };

    parsed
        .set_scheme(http_scheme)
        .map_err(|()| RemoteTransportError::Config("failed to set relay http scheme".into()))?;

    Ok(parsed.as_str().trim_end_matches('/').to_string())
}
