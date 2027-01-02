//! Queries a personal v4 Relay's `GET /v4/hosts` endpoint to discover other online computers
//! belonging to the same `access_key` owner.

use std::time::Duration;

use nmd_base::id::DeviceId;
use nmd_remote_core::protocol::{RemoteDevicePlatform, is_valid_remote_device_id};
use reqwest::StatusCode;
use serde::Deserialize;

use crate::error::RemoteTransportError;
use crate::utils::to_http_origin;

const RELAY_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Summary of an online computer reported by a Relay's `GET /v4/hosts` directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayOnlineHost {
    pub host_id: DeviceId,
    pub name: Option<String>,
    pub platform: Option<RemoteDevicePlatform>,
    pub connected_at_ms: u64,
    pub relay_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RelayHostsResponse {
    #[serde(default)]
    hosts: Vec<RelayHostItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RelayHostItem {
    host_id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    connected_at_ms: u64,
}

/// Fetches currently online hosts registered under the same `access_key` on `relay_url`.
///
/// Older Relay deployments that do not expose `GET /v4/hosts` return `404`/`405`/`501` and
/// gracefully degrade to an empty list without failing discovery.
pub async fn fetch_relay_online_hosts(
    http: &reqwest::Client,
    relay_url: &str,
    access_key: &str,
) -> Result<Vec<RelayOnlineHost>, RemoteTransportError> {
    let origin = to_http_origin(relay_url)?;
    let endpoint = format!("{origin}/v4/hosts");

    let resp = http
        .get(&endpoint)
        .header("authorization", format!("Bearer {access_key}"))
        .timeout(RELAY_DISCOVERY_TIMEOUT)
        .send()
        .await
        .map_err(|err| RemoteTransportError::WebSocket(format!("relay host list failed: {err}")))?;

    match resp.status() {
        StatusCode::OK => {}
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => {
            return Ok(Vec::new());
        }
        status => {
            return Err(RemoteTransportError::WebSocket(format!(
                "relay host list returned HTTP {status}"
            )));
        }
    }

    let bytes = resp.bytes().await.map_err(|err| {
        RemoteTransportError::WebSocket(format!("failed reading relay host list: {err}"))
    })?;

    let parsed: RelayHostsResponse = serde_json::from_slice(&bytes).map_err(|err| {
        RemoteTransportError::WebSocket(format!("invalid relay host list JSON: {err}"))
    })?;

    let mut out = Vec::with_capacity(parsed.hosts.len());

    for item in parsed.hosts {
        if !is_valid_remote_device_id(&item.host_id) {
            continue;
        }

        let name = item
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());

        let platform = item.platform.as_deref().and_then(parse_platform_tag);

        out.push(RelayOnlineHost {
            host_id: DeviceId::new(item.host_id),
            name,
            platform,
            connected_at_ms: item.connected_at_ms,
            relay_url: relay_url.to_string(),
        });
    }

    Ok(out)
}

fn parse_platform_tag(raw: &str) -> Option<RemoteDevicePlatform> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "macos" => Some(RemoteDevicePlatform::Macos),
        "windows" => Some(RemoteDevicePlatform::Windows),
        "linux" => Some(RemoteDevicePlatform::Linux),
        "ios" => Some(RemoteDevicePlatform::Ios),
        "web" => Some(RemoteDevicePlatform::Web),
        "android" | "other" => Some(RemoteDevicePlatform::Other),
        _ => None,
    }
}
