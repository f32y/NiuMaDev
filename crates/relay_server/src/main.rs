use std::env;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use nmd_platform::signal::wait_for_shutdown_or_reload;
use nmd_relay_server::{
    AccessKeysSource, DEFAULT_ACCEPT_TIMEOUT, RelayServer, RelayServerConfig,
    RelayWebTransportConfig, RelayWebTransportTls,
};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let bind_addr: SocketAddr = env::var("BIND_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8787".to_string())
        .parse()
        .context("invalid BIND_ADDR")?;

    let access_keys = if let Ok(path) = env::var("ACCESS_KEYS_FILE")
        && !path.trim().is_empty()
    {
        AccessKeysSource::File(PathBuf::from(path.trim()))
    } else if let Ok(raw) = env::var("ACCESS_KEYS")
        && !raw.trim().is_empty()
    {
        AccessKeysSource::InlineJson(raw)
    } else {
        bail!("either ACCESS_KEYS_FILE or ACCESS_KEYS must be set");
    };

    let ticket_secret = env::var("TICKET_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let cors_origins = env::var("CORS_ORIGINS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let trusted_proxies = match env::var("TRUSTED_PROXIES") {
        Ok(raw) if !raw.trim().is_empty() => raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|entry| {
                entry
                    .parse::<IpAddr>()
                    .with_context(|| format!("invalid IP in TRUSTED_PROXIES: `{entry}`"))
            })
            .collect::<Result<Vec<_>>>()?,
        _ => RelayServerConfig::default_trusted_proxies(),
    };

    let bindings_path = env::var("BINDINGS_FILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let webtransport = if let Ok(raw_wt_addr) = env::var("WT_BIND_ADDR")
        && !raw_wt_addr.trim().is_empty()
    {
        let wt_bind_addr: SocketAddr =
            raw_wt_addr.trim().parse().context("invalid WT_BIND_ADDR")?;

        let cert_file = env::var("WT_CERT_FILE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);

        let key_file = env::var("WT_KEY_FILE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);

        let tls = match (cert_file, key_file) {
            (Some(cert_path), Some(key_path)) => RelayWebTransportTls::PemFiles {
                cert_path,
                key_path,
            },
            _ => RelayWebTransportTls::SelfSigned {
                subject_alt_names: vec!["localhost".to_string(), "127.0.0.1".to_string()],
            },
        };

        Some(RelayWebTransportConfig {
            bind_addr: wt_bind_addr,
            tls,
        })
    } else {
        None
    };

    let config = RelayServerConfig {
        bind_addr,
        access_keys,
        ticket_secret,
        cors_origins,
        trusted_proxies,
        bindings_path,
        accept_timeout: DEFAULT_ACCEPT_TIMEOUT,
        webtransport,
    };
    let server = RelayServer::bind(config).await?;
    info!(addr = %server.local_addr(), "relay server ready");

    wait_for_shutdown_or_reload(|| match server.reload_access_keys() {
        Ok(count) => info!(users = count, "reloaded access keys on SIGHUP"),
        Err(err) => error!(error = %err, "failed to reload access keys on SIGHUP"),
    })
    .await;

    info!("shutting down relay server gracefully");
    server.shutdown().await;

    Ok(())
}
