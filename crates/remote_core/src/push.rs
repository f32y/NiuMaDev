use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use nmd_protocol::id::{ChatId, DeviceId};
use nmd_protocol::remote::{REMOTE_PUSH_PAYLOAD_VERSION, RemotePushKind, RemotePushPayload};
use sha2::{Digest, Sha256};

use crate::error::RemoteCoreError;

const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

/// Upper bound on base64-encoded sealed push payloads accepted by the relay and APNs.
pub const MAX_SEALED_PUSH_B64_LEN: usize = 3072;

/// Plaintext JSON byte ceiling ensuring nonce + ciphertext + tag stays under `MAX_SEALED_PUSH_B64_LEN`.
const MAX_PUSH_JSON_BYTES: usize = 2200;

const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 300;

/// Encrypts a push notification payload with ChaCha20-Poly1305 using `host_id` as AAD.
pub fn seal_push_payload(
    key_bytes: &[u8; 32],
    payload: &RemotePushPayload,
) -> Result<String, RemoteCoreError> {
    let mut nonce_bytes = [0u8; NONCE_LEN];

    getrandom::fill(&mut nonce_bytes).map_err(|_| RemoteCoreError::Random)?;

    seal_push_payload_with_nonce(key_bytes, payload, &nonce_bytes)
}

/// Deterministic variant used by tests to verify AEAD output against fixed nonces.
pub fn seal_push_payload_with_nonce(
    key_bytes: &[u8; 32],
    payload: &RemotePushPayload,
    nonce_bytes: &[u8; NONCE_LEN],
) -> Result<String, RemoteCoreError> {
    let json = serde_json::to_vec(payload)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key_bytes));
    let nonce = Nonce::from_slice(nonce_bytes);
    let aad = payload.host.as_str().as_bytes();

    let ciphertext = cipher
        .encrypt(nonce, Payload { msg: &json, aad })
        .map_err(|_| RemoteCoreError::Crypto("push payload encryption failed"))?;

    let mut combined = Vec::with_capacity(NONCE_LEN + ciphertext.len());

    combined.extend_from_slice(nonce_bytes);
    combined.extend_from_slice(&ciphertext);

    let encoded = STANDARD.encode(&combined);

    if encoded.len() > MAX_SEALED_PUSH_B64_LEN {
        return Err(RemoteCoreError::PayloadTooLarge {
            actual: encoded.len(),
            limit: MAX_SEALED_PUSH_B64_LEN,
        });
    }

    Ok(encoded)
}

/// Decrypts and authenticates a sealed push payload, rejecting version or host mismatches.
pub fn open_push_payload(
    key_bytes: &[u8; 32],
    expected_host: &DeviceId,
    sealed_b64: &str,
) -> Result<RemotePushPayload, RemoteCoreError> {
    if sealed_b64.len() > MAX_SEALED_PUSH_B64_LEN {
        return Err(RemoteCoreError::PayloadTooLarge {
            actual: sealed_b64.len(),
            limit: MAX_SEALED_PUSH_B64_LEN,
        });
    }

    let combined = STANDARD
        .decode(sealed_b64.trim())
        .map_err(|_| RemoteCoreError::Malformed("invalid base64 sealed push"))?;

    if combined.len() < NONCE_LEN + TAG_LEN {
        return Err(RemoteCoreError::Malformed(
            "sealed push shorter than nonce + tag",
        ));
    }

    let cipher = ChaCha20Poly1305::new(Key::from_slice(key_bytes));
    let nonce = Nonce::from_slice(&combined[..NONCE_LEN]);
    let ciphertext = &combined[NONCE_LEN..];
    let aad = expected_host.as_str().as_bytes();

    let plaintext = cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| RemoteCoreError::Crypto("push payload decryption failed"))?;

    let payload: RemotePushPayload = serde_json::from_slice(&plaintext)?;

    if payload.v != REMOTE_PUSH_PAYLOAD_VERSION {
        return Err(RemoteCoreError::Malformed(
            "unsupported push payload version",
        ));
    }

    if &payload.host != expected_host {
        return Err(RemoteCoreError::Malformed("push payload host mismatch"));
    }

    Ok(payload)
}

/// Builds a push payload whose serialized JSON is guaranteed to fit inside the APNs sealed budget.
pub fn build_bounded_push_payload(
    host: DeviceId,
    chat_id: ChatId,
    kind: RemotePushKind,
    title: &str,
    body: &str,
    at: u64,
) -> RemotePushPayload {
    let mut trimmed_title = truncate_chars(title.trim(), MAX_TITLE_CHARS);
    let mut trimmed_body = truncate_chars(body.trim(), MAX_BODY_CHARS);

    let mut payload = RemotePushPayload {
        v: REMOTE_PUSH_PAYLOAD_VERSION,
        host,
        chat_id,
        kind,
        title: trimmed_title.clone(),
        body: trimmed_body.clone(),
        at,
    };

    while serde_json::to_vec(&payload)
        .map(|bytes| bytes.len() > MAX_PUSH_JSON_BYTES)
        .unwrap_or(false)
    {
        let body_len = trimmed_body.chars().count();

        if body_len > 16 {
            trimmed_body = truncate_chars(&trimmed_body, body_len / 2);
            payload.body = trimmed_body.clone();
        } else {
            let title_len = trimmed_title.chars().count();

            if title_len <= 16 {
                break;
            }

            trimmed_title = truncate_chars(&trimmed_title, title_len / 2);
            payload.title = trimmed_title.clone();
        }
    }

    payload
}

/// Derives an APNs-safe `apns-collapse-id` (1..=64 ASCII `[0-9A-Za-z_-]`) for a chat ID.
pub fn derive_collapse_id(chat_id: &ChatId) -> String {
    let raw = chat_id.as_str();

    let is_safe = !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');

    if is_safe {
        return raw.to_string();
    }

    let digest = Sha256::digest(raw.as_bytes());

    let mut hex_out = String::with_capacity(32);

    for byte in &digest[..16] {
        use std::fmt::Write;

        let _ = write!(&mut hex_out, "{byte:02x}");
    }

    hex_out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();

    out.push('…');

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_push_roundtrip_and_aad_protection() {
        let key = [0x11u8; 32];
        let host = DeviceId::from("0123456789abcdef");
        let other_host = DeviceId::from("fedcba9876543210");

        let payload = build_bounded_push_payload(
            host.clone(),
            ChatId::from("chat-1"),
            RemotePushKind::ApprovalNeeded,
            "Approval needed",
            "Run cargo test",
            1_750_000_000_000,
        );

        let sealed = seal_push_payload(&key, &payload).unwrap();
        let opened = open_push_payload(&key, &host, &sealed).unwrap();

        assert_eq!(opened, payload);
        assert!(open_push_payload(&key, &other_host, &sealed).is_err());

        let wrong_key = [0x22u8; 32];

        assert!(open_push_payload(&wrong_key, &host, &sealed).is_err());
    }

    #[test]
    fn bounded_push_handles_huge_unicode_body() {
        let key = [0x33u8; 32];
        let host = DeviceId::from("0123456789abcdef");
        let huge = "测试内容🚀".repeat(1000);

        let payload = build_bounded_push_payload(
            host.clone(),
            ChatId::from("chat-unicode"),
            RemotePushKind::TurnFinished,
            &huge,
            &huge,
            1_750_000_000_000,
        );

        let sealed = seal_push_payload(&key, &payload).unwrap();

        assert!(sealed.len() <= MAX_SEALED_PUSH_B64_LEN);

        let opened = open_push_payload(&key, &host, &sealed).unwrap();

        assert_eq!(opened.title.chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn collapse_id_sanitizes_long_or_special_chat_ids() {
        assert_eq!(derive_collapse_id(&ChatId::from("chat_1-ok")), "chat_1-ok");

        let hashed = derive_collapse_id(&ChatId::from("chat/with spaces:and:colons"));

        assert_eq!(hashed.len(), 32);
        assert!(hashed.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
