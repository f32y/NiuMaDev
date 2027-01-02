//! Authentication, HMAC ticket minting/verification, CORS, and per-IP rate limiting.

pub use nmd_base::now_ms;
pub use nmd_base::utils::constant_time_eq as timing_safe_eq;

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, AUTHORIZATION, HeaderMap, HeaderValue, ORIGIN, VARY,
};
use nmd_remote_core::protocol::{
    RELAY_HANDSHAKE_HEADER, RELAY_MAX_PIGGYBACK_BYTES, RELAY_WS_HANDSHAKE_PREFIX,
    RELAY_WS_SUBPROTOCOL_V4, RELAY_WS_TICKET_PREFIX,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_CORS_ORIGIN: &str = "https://nmd.f32.io";
pub const WS_SUBPROTOCOL_V4: &str = RELAY_WS_SUBPROTOCOL_V4;
pub const WS_TICKET_PREFIX: &str = RELAY_WS_TICKET_PREFIX;
pub const WS_HANDSHAKE_PREFIX: &str = RELAY_WS_HANDSHAKE_PREFIX;
pub const TICKET_TTL_MS: u64 = 30_000;
pub const FAILED_AUTH_LIMIT_PER_MIN: usize = 20;
pub const AUTH_BURST_LIMIT_PER_MIN: usize = 120;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const RATE_LIMIT_MAX_KEYS: usize = 4096;

#[derive(Clone, Debug)]
pub struct AccessKeysTable {
    entries: HashMap<String, String>,
    raw_json: String,
}

impl AccessKeysTable {
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let parsed: HashMap<String, String> =
            serde_json::from_str(raw).map_err(|err| format!("invalid ACCESS_KEYS JSON: {err}"))?;
        let mut normalized = HashMap::with_capacity(parsed.len());

        for (user, hash_hex) in parsed {
            let trimmed_user = user.trim();
            let trimmed_hash = hash_hex.trim().to_ascii_lowercase();

            if trimmed_user.is_empty()
                || trimmed_hash.len() != 64
                || !trimmed_hash.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(format!(
                    "invalid access key entry for user `{trimmed_user}` (expected 64-char sha256 hex)"
                ));
            }

            normalized.insert(trimmed_user.to_string(), trimmed_hash);
        }

        Ok(Self {
            entries: normalized,
            raw_json: raw.to_string(),
        })
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|err| {
            format!(
                "failed to read access keys file `{}`: {err}",
                path.display()
            )
        })?;

        Self::from_json_str(&raw)
    }

    pub fn raw_json(&self) -> &str {
        &self.raw_json
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains_user(&self, user: &str) -> bool {
        self.entries.contains_key(user)
    }

    pub fn authenticate_bearer(&self, headers: &HeaderMap) -> Option<String> {
        let auth = headers.get(AUTHORIZATION)?.to_str().ok()?;
        let presented = auth.strip_prefix("Bearer ")?.trim();

        if presented.len() < 16 {
            return None;
        }

        let presented_hash = sha256_hex(presented.as_bytes());
        let mut matched_user: Option<String> = None;

        for (user, expected_hex) in &self.entries {
            if timing_safe_eq(presented_hash.as_bytes(), expected_hex.as_bytes()) {
                matched_user = Some(user.clone());
            }
        }

        matched_user
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TicketPayload {
    u: String,
    exp: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuedTicket {
    pub ticket: String,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct ClientSocketAuth {
    pub user: String,
    pub subprotocol: Option<&'static str>,
    pub piggyback_init: Option<Vec<u8>>,
}

pub fn derive_ticket_key(ticket_secret: Option<&str>, access_keys: &AccessKeysTable) -> [u8; 32] {
    let material = ticket_secret
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| access_keys.raw_json());
    let mut hasher = Sha256::new();
    hasher.update(b"nmd-relay-ticket-v4:");
    hasher.update(material.as_bytes());

    hasher.finalize().into()
}

pub fn mint_relay_ticket(user: &str, key: &[u8; 32]) -> IssuedTicket {
    let expires_at_ms = now_ms().saturating_add(TICKET_TTL_MS);
    let payload = TicketPayload {
        u: user.to_string(),
        exp: expires_at_ms,
    };
    let payload_json = serde_json::to_vec(&payload).expect("ticket payload serialization");
    let payload_b64 = URL_SAFE_NO_PAD.encode(&payload_json);
    let sig = hmac_sha256(key, payload_b64.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig);

    IssuedTicket {
        ticket: format!("{payload_b64}.{sig_b64}"),
        expires_at_ms,
    }
}

pub fn verify_relay_ticket(
    ticket: &str,
    key: &[u8; 32],
    access_keys: &AccessKeysTable,
) -> Option<String> {
    let (payload_b64, sig_b64) = ticket.split_once('.')?;

    if sig_b64.contains('.') || payload_b64.is_empty() || sig_b64.is_empty() {
        return None;
    }

    let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64).ok()?;

    if sig_bytes.len() != 32 {
        return None;
    }

    let expected_sig = hmac_sha256(key, payload_b64.as_bytes());

    if !timing_safe_eq(&sig_bytes, &expected_sig) {
        return None;
    }

    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let parsed: TicketPayload = serde_json::from_slice(&payload_bytes).ok()?;

    if parsed.exp <= now_ms() {
        return None;
    }
    if !access_keys.contains_user(&parsed.u) {
        return None;
    }

    Some(parsed.u)
}

fn decode_piggyback_b64url(raw: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim();

    if trimmed.is_empty() || trimmed.len() > RELAY_MAX_PIGGYBACK_BYTES * 2 {
        return None;
    }

    let decoded = URL_SAFE_NO_PAD.decode(trimmed).ok()?;

    if decoded.is_empty() || decoded.len() > RELAY_MAX_PIGGYBACK_BYTES {
        return None;
    }

    Some(decoded)
}

fn extract_piggyback_from_headers(headers: &HeaderMap) -> Option<Vec<u8>> {
    if let Some(raw) = headers
        .get(RELAY_HANDSHAKE_HEADER)
        .and_then(|v| v.to_str().ok())
        && let Some(decoded) = decode_piggyback_b64url(raw)
    {
        return Some(decoded);
    }

    let proto_header = headers.get("sec-websocket-protocol")?.to_str().ok()?;

    for part in proto_header
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(raw_hs) = part.strip_prefix(WS_HANDSHAKE_PREFIX)
            && let Some(decoded) = decode_piggyback_b64url(raw_hs)
        {
            return Some(decoded);
        }
    }

    None
}

pub fn authenticate_client_socket(
    headers: &HeaderMap,
    access_keys: &AccessKeysTable,
    ticket_key: &[u8; 32],
) -> Option<ClientSocketAuth> {
    let piggyback_init = extract_piggyback_from_headers(headers);

    if let Some(user) = access_keys.authenticate_bearer(headers) {
        return Some(ClientSocketAuth {
            user,
            subprotocol: None,
            piggyback_init,
        });
    }

    let proto_header = headers.get("sec-websocket-protocol")?.to_str().ok()?;
    let mut has_v4 = false;
    let mut ticket_value: Option<&str> = None;

    for part in proto_header
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if part == WS_SUBPROTOCOL_V4 {
            has_v4 = true;
        } else if let Some(raw_ticket) = part.strip_prefix(WS_TICKET_PREFIX) {
            ticket_value = Some(raw_ticket);
        }
    }

    if !has_v4 {
        return None;
    }

    let user = verify_relay_ticket(ticket_value?, ticket_key, access_keys)?;

    Some(ClientSocketAuth {
        user,
        subprotocol: Some(WS_SUBPROTOCOL_V4),
        piggyback_init,
    })
}

#[derive(Clone, Debug)]
pub struct CorsPolicy {
    allowed: Vec<String>,
}

impl CorsPolicy {
    pub fn from_csv(raw: Option<&str>) -> Self {
        let allowed: Vec<String> = match raw {
            Some(text) => text
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect(),
            None => vec![DEFAULT_CORS_ORIGIN.to_string()],
        };

        let allowed = if allowed.is_empty() {
            vec![DEFAULT_CORS_ORIGIN.to_string()]
        } else {
            allowed
        };

        Self { allowed }
    }

    pub fn is_allowed(&self, origin: &str) -> bool {
        self.allowed
            .iter()
            .any(|entry| entry == "*" || entry == origin)
    }

    pub fn build_headers(&self, req_headers: &HeaderMap) -> HeaderMap {
        let mut out = HeaderMap::new();

        let Some(origin) = req_headers.get(ORIGIN).and_then(|v| v.to_str().ok()) else {
            return out;
        };

        if self.allowed.iter().any(|entry| entry == "*") {
            out.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
        } else if self.allowed.iter().any(|entry| entry == origin) {
            if let Ok(value) = HeaderValue::from_str(origin) {
                out.insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);
                out.insert(VARY, HeaderValue::from_static("Origin"));
            } else {
                return out;
            }
        } else {
            return out;
        }

        out.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        out.insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Authorization, Content-Type"),
        );
        out.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));

        out
    }
}

pub fn extract_client_ip(
    peer: SocketAddr,
    headers: &HeaderMap,
    trusted_proxies: &[IpAddr],
) -> IpAddr {
    let peer_ip = peer.ip();

    if !trusted_proxies.contains(&peer_ip) {
        return peer_ip;
    }
    if let Some(real_ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.trim().parse::<IpAddr>().ok())
    {
        return real_ip;
    }
    if let Some(forwarded) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(',').next())
        .and_then(|first| first.trim().parse::<IpAddr>().ok())
    {
        return forwarded;
    }

    peer_ip
}

#[derive(Default)]
struct RateStore {
    buckets: HashMap<IpAddr, VecDeque<Instant>>,
    order: VecDeque<IpAddr>,
}

impl RateStore {
    fn prune_bucket(&mut self, ip: IpAddr, now: Instant) -> usize {
        let Some(entries) = self.buckets.get_mut(&ip) else {
            return 0;
        };

        while let Some(&front) = entries.front() {
            if now.saturating_duration_since(front) >= RATE_LIMIT_WINDOW {
                entries.pop_front();
            } else {
                break;
            }
        }

        let len = entries.len();

        if len == 0 {
            self.buckets.remove(&ip);
        }

        len
    }

    fn is_limited(&mut self, ip: IpAddr, limit: usize) -> bool {
        self.prune_bucket(ip, Instant::now()) >= limit
    }

    fn record(&mut self, ip: IpAddr) {
        let now = Instant::now();
        let _ = self.prune_bucket(ip, now);

        let is_new = !self.buckets.contains_key(&ip);
        self.buckets.entry(ip).or_default().push_back(now);

        if is_new {
            self.order.push_back(ip);

            while self.buckets.len() > RATE_LIMIT_MAX_KEYS {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.buckets.remove(&oldest);
            }
        }
    }

    fn allow(&mut self, ip: IpAddr, limit: usize) -> bool {
        if self.is_limited(ip, limit) {
            return false;
        }
        self.record(ip);
        true
    }
}

#[derive(Default)]
pub struct RateLimiter {
    failed_auth: Mutex<RateStore>,
    auth_burst: Mutex<RateStore>,
}

impl RateLimiter {
    pub fn is_failed_auth_limited(&self, ip: IpAddr) -> bool {
        self.failed_auth
            .lock()
            .is_limited(ip, FAILED_AUTH_LIMIT_PER_MIN)
    }

    pub fn record_failed_auth(&self, ip: IpAddr) {
        self.failed_auth.lock().record(ip);
    }

    pub fn allow_auth_burst(&self, ip: IpAddr) -> bool {
        self.auth_burst.lock().allow(ip, AUTH_BURST_LIMIT_PER_MIN)
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex::encode(digest)
}

/// RFC 2104 HMAC-SHA256 implemented directly over `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_LEN: usize = 64;

    let mut key_block = [0u8; BLOCK_LEN];

    if key.len() > BLOCK_LEN {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_LEN];
    let mut opad = [0x5cu8; BLOCK_LEN];

    for i in 0..BLOCK_LEN {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);

    outer.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_sha256_matches_rfc_4231_test_vector_1() {
        let key = [0x0bu8; 20];
        let data = b"Hi There";
        let mac = hmac_sha256(&key, data);
        assert_eq!(
            hex::encode(mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn ticket_round_trip_and_revocation() {
        let key_plain = "0123456789abcdef0123456789abcdef";
        let json = format!(r#"{{"alice":"{}"}}"#, sha256_hex(key_plain.as_bytes()));
        let table = AccessKeysTable::from_json_str(&json).unwrap();
        let ticket_key = derive_ticket_key(None, &table);

        let issued = mint_relay_ticket("alice", &ticket_key);
        assert_eq!(
            verify_relay_ticket(&issued.ticket, &ticket_key, &table).as_deref(),
            Some("alice")
        );
        let empty_table = AccessKeysTable::from_json_str("{}").unwrap();
        assert_eq!(
            verify_relay_ticket(&issued.ticket, &ticket_key, &empty_table),
            None
        );
    }

    #[test]
    fn trusted_proxy_controls_real_ip_extraction() {
        let peer: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", HeaderValue::from_static("203.0.113.10"));
        let trusted = vec!["127.0.0.1".parse().unwrap()];
        assert_eq!(
            extract_client_ip(peer, &headers, &trusted),
            "203.0.113.10".parse::<IpAddr>().unwrap()
        );

        let untrusted_peer: SocketAddr = "198.51.100.2:40000".parse().unwrap();
        assert_eq!(
            extract_client_ip(untrusted_peer, &headers, &trusted),
            "198.51.100.2".parse::<IpAddr>().unwrap()
        );
    }
}
