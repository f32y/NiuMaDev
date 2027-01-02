use std::net::SocketAddr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nmd_base::id::DeviceId;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use url::Url;
use zeroize::Zeroize;

use crate::error::RemoteCoreError;
use crate::identity::{derive_device_id, slice_to_key};
use crate::protocol::{
    REMOTE_PAIRING_MAJOR, REMOTE_PAIRING_SCHEME, RemotePairingMode, RemoteRelayHint,
    is_valid_remote_device_id,
};

pub const PAIRING_PSK_LEN: usize = 32;

/// Self-contained v3 pairing payload encoded in `nmd://pair?v=3&...` URIs and QR codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingUri {
    pub host_id: DeviceId,
    pub host_public_key: [u8; 32],
    pub psk: [u8; PAIRING_PSK_LEN],
    pub host_name: String,
    pub lan_addresses: Vec<String>,
    pub lan_wt_cert_hashes: Vec<String>,
    pub lan_wss_urls: Vec<String>,
    pub relay: Option<RemoteRelayHint>,
    pub mode: RemotePairingMode,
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
        if self.lan_addresses.is_empty() && self.lan_wss_urls.is_empty() && self.relay.is_none() {
            return Err(RemoteCoreError::PairingUri(
                "pairing URI requires at least one LAN address, LAN WSS URL, or relay endpoint"
                    .to_string(),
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

        if !self.lan_wt_cert_hashes.is_empty() {
            for hash in &self.lan_wt_cert_hashes {
                decode_b64url_32(hash, "WebTransport certificate hash")?;
            }

            let joined = self.lan_wt_cert_hashes.join(",");
            let encoded_wt = utf8_percent_encode(&joined, NON_ALPHANUMERIC);
            uri.push_str("&wt=");
            uri.push_str(&encoded_wt.to_string());
        }

        if !self.lan_wss_urls.is_empty() {
            for entry in &self.lan_wss_urls {
                validate_lan_wss_url(entry)?;
            }

            let joined = self.lan_wss_urls.join(",");
            let encoded_wss = utf8_percent_encode(&joined, NON_ALPHANUMERIC);
            uri.push_str("&lanwss=");
            uri.push_str(&encoded_wss.to_string());
        }

        if let Some(relay) = &self.relay {
            validate_relay_url(&relay.url)?;
            let primary = relay.url.trim();
            let encoded_url = utf8_percent_encode(primary, NON_ALPHANUMERIC);
            let encoded_key = utf8_percent_encode(relay.access_key.trim(), NON_ALPHANUMERIC);
            uri.push_str("&r=");
            uri.push_str(&encoded_url.to_string());
            uri.push_str("&rk=");
            uri.push_str(&encoded_key.to_string());
            let mut fallbacks = Vec::new();

            for entry in &relay.fallback_urls {
                let trimmed = entry.trim();
                if trimmed.is_empty() || trimmed == primary || fallbacks.contains(&trimmed) {
                    continue;
                }
                validate_relay_url(trimmed)?;
                fallbacks.push(trimmed);
            }

            if !fallbacks.is_empty() {
                let joined = fallbacks.join(",");
                let encoded_rf = utf8_percent_encode(&joined, NON_ALPHANUMERIC);
                uri.push_str("&rf=");
                uri.push_str(&encoded_rf.to_string());
            }
        }

        if self.mode == RemotePairingMode::Mutual {
            uri.push_str("&mode=mutual");
        }

        Ok(uri)
    }

    /// Serializes into a Web Remote pairing link placing sensitive secrets in the URL fragment
    /// (`https://<origin>/#pair=...`) so Cloudflare Pages and proxies never receive them.
    pub fn to_web_url(&self, web_origin: &str) -> Result<String, RemoteCoreError> {
        let origin = Url::parse(web_origin.trim())
            .map_err(|err| RemoteCoreError::PairingUri(format!("invalid web app URL: {err}")))?;

        if !matches!(origin.scheme(), "https" | "http") || origin.host_str().is_none() {
            return Err(RemoteCoreError::PairingUri(
                "web app URL must be a valid http(s) origin".into(),
            ));
        }

        let uri = self.to_uri()?;
        let encoded = utf8_percent_encode(&uri, NON_ALPHANUMERIC);
        let base = origin.as_str().trim_end_matches('/');

        Ok(format!("{base}/#pair={encoded}"))
    }

    /// Parses and validates either a `nmd://pair?v=3&...` URI or a Web `#pair=...` link.
    pub fn parse(raw: &str) -> Result<Self, RemoteCoreError> {
        let normalized = unwrap_web_pair_fragment(raw.trim())?;
        let trimmed = normalized.trim();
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
        let mut wt_raw: Option<String> = None;
        let mut lan_wss_raw: Option<String> = None;
        let mut relay_url: Option<String> = None;
        let mut relay_fallbacks_raw: Option<String> = None;
        let mut relay_key: Option<String> = None;
        let mut mode = RemotePairingMode::Unidirectional;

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
                "wt" => wt_raw = Some(value.into_owned()),
                "lanwss" => lan_wss_raw = Some(value.into_owned()),
                "r" => relay_url = Some(value.into_owned()),
                "rf" => relay_fallbacks_raw = Some(value.into_owned()),
                "rk" => relay_key = Some(value.into_owned()),
                "mode" if value == "mutual" => {
                    mode = RemotePairingMode::Mutual;
                }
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

        let lan_wt_cert_hashes: Vec<String> = wt_raw
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                decode_b64url_32(entry, "WebTransport certificate hash")?;
                Ok(entry.to_string())
            })
            .collect::<Result<Vec<_>, RemoteCoreError>>()?;

        let lan_wss_urls: Vec<String> = lan_wss_raw
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                validate_lan_wss_url(entry)?;
                Ok(entry.to_string())
            })
            .collect::<Result<Vec<_>, RemoteCoreError>>()?;

        let relay = match (relay_url, relay_key) {
            (Some(url), Some(access_key))
                if !url.trim().is_empty() && !access_key.trim().is_empty() =>
            {
                let primary = url.trim().to_string();
                validate_relay_url(&primary)?;
                let mut fallback_urls = Vec::new();

                for entry in relay_fallbacks_raw
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                {
                    validate_relay_url(entry)?;
                    if entry != primary && !fallback_urls.iter().any(|existing| existing == entry) {
                        fallback_urls.push(entry.to_string());
                    }
                }

                Some(RemoteRelayHint {
                    url: primary,
                    access_key: access_key.trim().to_string(),
                    fallback_urls,
                })
            }
            (None, None) => None,
            _ => {
                return Err(RemoteCoreError::PairingUri(
                    "relay URL and access key must both be provided".into(),
                ));
            }
        };

        if lan_addresses.is_empty() && lan_wss_urls.is_empty() && relay.is_none() {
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
            lan_wt_cert_hashes,
            lan_wss_urls,
            relay,
            mode,
        })
    }
}

fn unwrap_web_pair_fragment(raw: &str) -> Result<String, RemoteCoreError> {
    if let Some(rest) = raw.strip_prefix("#pair=") {
        return percent_decode_str(rest)
            .decode_utf8()
            .map(|v| v.into_owned())
            .map_err(|_| RemoteCoreError::PairingUri("invalid UTF-8 in #pair fragment".into()));
    }
    if (raw.starts_with("https://") || raw.starts_with("http://"))
        && let Ok(parsed) = Url::parse(raw)
        && let Some(fragment) = parsed.fragment()
        && let Some(rest) = fragment.strip_prefix("pair=")
    {
        return percent_decode_str(rest)
            .decode_utf8()
            .map(|v| v.into_owned())
            .map_err(|_| RemoteCoreError::PairingUri("invalid UTF-8 in #pair fragment".into()));
    }

    Ok(raw.to_string())
}

fn validate_lan_wss_url(raw: &str) -> Result<(), RemoteCoreError> {
    let parsed = Url::parse(raw.trim())
        .map_err(|err| RemoteCoreError::PairingUri(format!("invalid LAN WSS URL: {err}")))?;

    if !matches!(parsed.scheme(), "wss" | "https") {
        return Err(RemoteCoreError::PairingUri(format!(
            "LAN WSS URL must use wss:// or https://, got `{}`",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none() {
        return Err(RemoteCoreError::PairingUri(
            "LAN WSS URL missing host".into(),
        ));
    }

    Ok(())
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

        let wt_hash = URL_SAFE_NO_PAD.encode([0x5au8; 32]);

        let original = PairingUri {
            host_id: host.device_id(),
            host_public_key: *host.public_bytes(),
            psk,
            host_name: "Yu's Mac Studio".to_string(),
            lan_addresses: vec!["192.168.1.20:47470".to_string()],
            lan_wt_cert_hashes: vec![wt_hash],
            lan_wss_urls: vec!["wss://studio.example.ts.net/v3".to_string()],
            relay: Some(RemoteRelayHint {
                url: "https://relay-vps.example.com".to_string(),
                access_key: "secret-key-123".to_string(),
                fallback_urls: vec!["https://relay.example.com".to_string()],
            }),
            mode: RemotePairingMode::Unidirectional,
        };
        let uri = original.to_uri().unwrap();

        assert!(uri.starts_with("nmd://pair?v=4&"));
        assert!(!uri.contains("mode=mutual"));

        let parsed = PairingUri::parse(&uri).unwrap();
        assert_eq!(parsed, original);
        let web_url = original.to_web_url("https://nmd.f32.io").unwrap();
        assert!(web_url.starts_with("https://nmd.f32.io/#pair="));
        assert_eq!(PairingUri::parse(&web_url).unwrap(), original);

        let mut mutual = original.clone();
        mutual.mode = RemotePairingMode::Mutual;
        let mutual_uri = mutual.to_uri().unwrap();
        assert!(mutual_uri.contains("&mode=mutual"));
        assert_eq!(PairingUri::parse(&mutual_uri).unwrap(), mutual);
        let tampered = uri.replace(original.host_id.as_str(), "0000000000000000");
        assert!(PairingUri::parse(&tampered).is_err());
        let wrong_scheme = uri.replacen("nmd://", "niumaterm://", 1);
        assert!(PairingUri::parse(&wrong_scheme).is_err());
    }
}
