//! Shared transport utilities used across `nmd_remote` modules.

use std::sync::{Arc, OnceLock};

use rustls::client::{ClientSessionMemoryCache, Resumption};
use rustls::crypto::aws_lc_rs::default_provider;
use rustls::{ClientConfig, RootCertStore};
use tokio_tungstenite::Connector;
use url::Url;
use webpki_roots::TLS_SERVER_ROOTS;

use crate::error::RemoteTransportError;

/// Shared AAD used to encrypt outbound peer relay access keys in `remote_outbound_peers`.
#[cfg(feature = "host")]
pub(crate) const OUTBOUND_RELAY_KEY_AAD: &[u8] = b"remote:outbound_relay_access_key";

/// Returns a `RootCertStore` preloaded with the bundled WebPKI trust anchors.
pub(crate) fn webpki_root_cert_store() -> RootCertStore {
    RootCertStore {
        roots: TLS_SERVER_ROOTS.to_vec(),
    }
}

/// Returns a process-shared `rustls::ClientConfig` with WebPKI roots and an in-memory TLS 1.3
/// session ticket cache so repeated WSS dials reuse TLS sessions without extra RTTs.
pub(crate) fn shared_tls_connector() -> Connector {
    static TLS_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();

    let cfg = TLS_CONFIG.get_or_init(|| {
        let provider = Arc::new(default_provider());
        let roots = webpki_root_cert_store();

        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("valid TLS protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();

        config.resumption = Resumption::store(Arc::new(ClientSessionMemoryCache::new(64)));

        Arc::new(config)
    });

    Connector::Rustls(Arc::clone(cfg))
}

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
