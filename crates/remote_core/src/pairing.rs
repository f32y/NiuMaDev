use std::net::SocketAddr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nmd_protocol::id::DeviceId;
use nmd_protocol::remote::{
    REMOTE_PAIRING_MAJOR, REMOTE_PAIRING_SCHEME, RemoteRelayHint, is_valid_remote_device_id,
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use url::Url;
use zeroize::Zeroize;

use crate::error::RemoteCoreError;
use crate::identity::{derive_device_id, slice_to_key};

pub const PAIRING_PSK_LEN: usize = 32;

/// Self-contained v3 pairing payload encoded in `nmd://pair?v=3&...` URIs and QR codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingUri {
    pub host_id: DeviceId,
    pub host_public_key: [u8; 32],
    pub psk: [u8; PAIRING_PSK_LEN],
    pub host_name: String,
    pub lan_addresses: Vec<String>,
    pub relay: Option<RemoteRelayHint>,
}

impl Drop for PairingUri {
    fn drop(&mut self) {
        self.psk.zeroize();
    }
}

impl PairingUri {
    /// Generates a cryptographically random 32-byte pre-shared key for one pairing session.
    pub fn generate_psk() -> Result<[u8; PAIRING_PSK_LEN], RemoteCoreError> {
        let mut psk = [0u8; PAIRING_PSK_LEN];

        getrandom::fill(&mut psk).map_err(|_| RemoteCoreError::Random)?;

        Ok(psk)
    }

    /// Serializes into a canonical `nmd://pair?v=3&...` URI.
    pub fn to_uri(&self) -> Result<String, RemoteCoreError> {
        if self.lan_addresses.is_empty() && self.relay.is_none() {
            return Err(RemoteCoreError::PairingUri(
                "pairing URI requires at least one LAN address or relay endpoint".to_string(),
            ));
        }

        if derive_device_id(&self.host_public_key) != self.host_id {
            return Err(RemoteCoreError::PairingUri(
                "host_id does not match host_public_key".to_string(),
            ));
        }

        let pk = URL_SAFE_NO_PAD.encode(self.host_public_key);
        let psk = URL_SAFE_NO_PAD.encode(self.psk);
        let encoded_name = utf8_percent_encode(self.host_name.trim(), NON_ALPHANUMERIC);

        let mut uri = format!(
            "{REMOTE_PAIRING_SCHEME}://pair?v={REMOTE_PAIRING_MAJOR}&h={}&pk={pk}&psk={psk}&n={encoded_name}",
            self.host_id.as_str()
        );

        if !self.lan_addresses.is_empty() {
            let joined = self.lan_addresses.join(",");
            let encoded_lan = utf8_percent_encode(&joined, NON_ALPHANUMERIC);

            uri.push_str("&lan=");
            uri.push_str(&encoded_lan.to_string());
        }

        if let Some(relay) = &self.relay {
            let encoded_url = utf8_percent_encode(relay.url.trim(), NON_ALPHANUMERIC);
            let encoded_key = utf8_percent_encode(relay.access_key.trim(), NON_ALPHANUMERIC);

            uri.push_str("&r=");
            uri.push_str(&encoded_url.to_string());
            uri.push_str("&rk=");
            uri.push_str(&encoded_key.to_string());
        }

        Ok(uri)
    }

    /// Parses and validates a `nmd://pair?v=3&...` URI.
    pub fn parse(raw: &str) -> Result<Self, RemoteCoreError> {
        let trimmed = raw.trim();

        let parsed = Url::parse(trimmed)
            .map_err(|err| RemoteCoreError::PairingUri(format!("invalid URL: {err}")))?;

        if parsed.scheme() != REMOTE_PAIRING_SCHEME {
            return Err(RemoteCoreError::PairingUri(format!(
                "expected scheme `{REMOTE_PAIRING_SCHEME}`, got `{}`",
                parsed.scheme()
            )));
        }

        if parsed.host_str() != Some("pair") {
            return Err(RemoteCoreError::PairingUri(
                "pairing URI host must be `pair`".to_string(),
            ));
        }

        let mut version: Option<u32> = None;
        let mut host_id: Option<String> = None;
        let mut pk_raw: Option<String> = None;
        let mut psk_raw: Option<String> = None;
        let mut host_name: Option<String> = None;
        let mut lan_raw: Option<String> = None;
        let mut relay_url: Option<String> = None;
        let mut relay_key: Option<String> = None;

        for (key, value) in parsed.query_pairs() {
            match key.as_ref() {
                "v" => {
                    version = Some(
                        value
                            .parse::<u32>()
                            .map_err(|_| RemoteCoreError::PairingUri("invalid version".into()))?,
                    );
                }
                "h" => host_id = Some(value.into_owned()),
                "pk" => pk_raw = Some(value.into_owned()),
                "psk" => psk_raw = Some(value.into_owned()),
                "n" => host_name = Some(value.into_owned()),
                "lan" => lan_raw = Some(value.into_owned()),
                "r" => relay_url = Some(value.into_owned()),
                "rk" => relay_key = Some(value.into_owned()),
                _ => {}
            }
        }

        if version != Some(REMOTE_PAIRING_MAJOR) {
            return Err(RemoteCoreError::PairingUri(format!(
                "unsupported pairing version: {version:?}, expected {REMOTE_PAIRING_MAJOR}"
            )));
        }

        let host_id_str = host_id
            .filter(|value| is_valid_remote_device_id(value))
            .ok_or_else(|| RemoteCoreError::PairingUri("missing or invalid host ID".into()))?;

        let host_public_key = decode_b64url_32(
            pk_raw
                .as_deref()
                .ok_or_else(|| RemoteCoreError::PairingUri("missing host public key".into()))?,
            "host public key",
        )?;

        let derived_id = derive_device_id(&host_public_key);

        if derived_id.as_str() != host_id_str {
            return Err(RemoteCoreError::PairingUri(
                "host ID does not match host public key".into(),
            ));
        }

        let psk = decode_b64url_32(
            psk_raw
                .as_deref()
                .ok_or_else(|| RemoteCoreError::PairingUri("missing pairing PSK".into()))?,
            "pairing PSK",
        )?;

        let lan_addresses: Vec<String> = lan_raw
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                entry.parse::<SocketAddr>().map_err(|_| {
                    RemoteCoreError::PairingUri(format!("invalid LAN address `{entry}`"))
                })?;

                Ok(entry.to_string())
            })
            .collect::<Result<Vec<_>, RemoteCoreError>>()?;

        let relay = match (relay_url, relay_key) {
            (Some(url), Some(access_key))
                if !url.trim().is_empty() && !access_key.trim().is_empty() =>
            {
                validate_relay_url(&url)?;

                Some(RemoteRelayHint {
                    url: url.trim().to_string(),
                    access_key: access_key.trim().to_string(),
                })
            }
            (None, None) => None,
            _ => {
                return Err(RemoteCoreError::PairingUri(
                    "relay URL and access key must both be provided".into(),
                ));
            }
        };

        if lan_addresses.is_empty() && relay.is_none() {
            return Err(RemoteCoreError::PairingUri(
                "pairing URI has neither LAN addresses nor relay endpoint".into(),
            ));
        }

        let name = host_name
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "NiuMaDev Host".to_string());

        Ok(Self {
            host_id: derived_id,
            host_public_key,
            psk,
            host_name: name,
            lan_addresses,
            relay,
        })
    }
}

fn decode_b64url_32(raw: &str, label: &str) -> Result<[u8; 32], RemoteCoreError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| RemoteCoreError::PairingUri(format!("invalid base64url {label}")))?;

    let key = slice_to_key(&bytes)
        .map_err(|_| RemoteCoreError::PairingUri(format!("{label} must be 32 bytes")))?;

    if URL_SAFE_NO_PAD.encode(key) != raw {
        return Err(RemoteCoreError::PairingUri(format!(
            "non-canonical base64url {label}"
        )));
    }

    Ok(key)
}

fn validate_relay_url(raw: &str) -> Result<(), RemoteCoreError> {
    let parsed = Url::parse(raw.trim())
        .map_err(|err| RemoteCoreError::PairingUri(format!("invalid relay URL: {err}")))?;

    if !matches!(parsed.scheme(), "https" | "http" | "wss" | "ws") {
        return Err(RemoteCoreError::PairingUri(format!(
            "unsupported relay scheme `{}`",
            parsed.scheme()
        )));
    }

    if parsed.host_str().is_none() {
        return Err(RemoteCoreError::PairingUri("relay URL missing host".into()));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceKey;

    #[test]
    fn pairing_uri_roundtrip_and_tamper_detection() {
        let host = DeviceKey::generate().unwrap();
        let psk = PairingUri::generate_psk().unwrap();

        let original = PairingUri {
            host_id: host.device_id(),
            host_public_key: *host.public_bytes(),
            psk,
            host_name: "Yu's Mac Studio".to_string(),
            lan_addresses: vec!["192.168.1.20:47470".to_string()],
            relay: Some(RemoteRelayHint {
                url: "https://relay.example.com".to_string(),
                access_key: "secret-key-123".to_string(),
            }),
        };

        let uri = original.to_uri().unwrap();

        assert!(uri.starts_with("nmd://pair?v=3&"));

        let parsed = PairingUri::parse(&uri).unwrap();

        assert_eq!(parsed, original);

        let tampered = uri.replace(original.host_id.as_str(), "0000000000000000");

        assert!(PairingUri::parse(&tampered).is_err());

        let wrong_scheme = uri.replacen("nmd://", "niumaterm://", 1);

        assert!(PairingUri::parse(&wrong_scheme).is_err());
    }
}
