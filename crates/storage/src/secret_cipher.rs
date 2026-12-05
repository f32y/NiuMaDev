use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::{AeadCore, AeadInPlace, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Key, Nonce, Tag};
use nmt_protocol::provider::ProviderEnvVar;

use crate::error::StorageError;

pub const GLOBAL_SECRET_OWNER_ID: &str = "__global__";

const FORMAT_VERSION: u8 = 1;
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const KEY_BYTES: usize = 32;

pub fn create_ephemeral_secret_key() -> [u8; KEY_BYTES] {
    let mut key = [0u8; KEY_BYTES];

    OsRng.fill_bytes(&mut key);

    key
}

pub fn load_or_create_secret_key(path: &Path) -> Result<[u8; KEY_BYTES], StorageError> {
    match fs::read(path) {
        Ok(bytes) if bytes.len() == KEY_BYTES => {
            let mut key = [0u8; KEY_BYTES];

            key.copy_from_slice(&bytes);

            return Ok(key);
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(StorageError::Io(error)),
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let key = create_ephemeral_secret_key();
    let temp_path = path.with_extension("key.tmp");

    fs::write(&temp_path, key)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600))?;
    }

    fs::rename(&temp_path, path)?;

    Ok(key)
}

/// AES-256-GCM cipher matching v2 binary layout:
/// `[version=1 (1B) | iv (12B) | authTag (16B) | ciphertext]`.
pub struct SecretCipher {
    cipher: Aes256Gcm,
}

impl SecretCipher {
    pub fn new(key: &[u8; KEY_BYTES]) -> Self {
        let key_ref = Key::<Aes256Gcm>::from_slice(key);

        Self {
            cipher: Aes256Gcm::new(key_ref),
        }
    }

    pub fn from_slice(key: &[u8]) -> Result<Self, StorageError> {
        if key.len() != KEY_BYTES {
            return Err(StorageError::InvalidInput(format!(
                "secret key must be {KEY_BYTES} bytes, got {}",
                key.len()
            )));
        }

        let mut array = [0u8; KEY_BYTES];

        array.copy_from_slice(key);

        Ok(Self::new(&array))
    }

    pub fn ephemeral() -> Self {
        Self::new(&create_ephemeral_secret_key())
    }

    pub fn encrypt(&self, plaintext: &str) -> Result<Vec<u8>, StorageError> {
        self.encrypt_bytes(plaintext.as_bytes())
    }

    pub fn encrypt_bytes(&self, plaintext: &[u8]) -> Result<Vec<u8>, StorageError> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);

        let mut buffer = plaintext.to_vec();

        let tag = self
            .cipher
            .encrypt_in_place_detached(&nonce, b"", &mut buffer)
            .map_err(|_| StorageError::Crypto("aes-256-gcm encrypt failed".to_string()))?;

        let mut output = Vec::with_capacity(1 + IV_BYTES + TAG_BYTES + buffer.len());

        output.push(FORMAT_VERSION);
        output.extend_from_slice(nonce.as_slice());
        output.extend_from_slice(tag.as_slice());
        output.extend_from_slice(&buffer);

        Ok(output)
    }

    pub fn decrypt(&self, payload: &[u8]) -> Option<String> {
        let bytes = self.decrypt_bytes(payload)?;

        String::from_utf8(bytes).ok()
    }

    pub fn decrypt_bytes(&self, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.len() < 1 + IV_BYTES + TAG_BYTES || payload[0] != FORMAT_VERSION {
            return None;
        }

        let nonce = Nonce::from_slice(&payload[1..1 + IV_BYTES]);
        let tag = Tag::from_slice(&payload[1 + IV_BYTES..1 + IV_BYTES + TAG_BYTES]);

        let mut buffer = payload[1 + IV_BYTES + TAG_BYTES..].to_vec();

        self.cipher
            .decrypt_in_place_detached(nonce, b"", &mut buffer, tag)
            .ok()?;

        Some(buffer)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SanitizedEnvSecrets {
    pub sanitized_env: Vec<ProviderEnvVar>,
    pub encrypted_secrets: BTreeMap<String, Vec<u8>>,
}

pub fn prepare_env_vars_for_storage(
    submitted: &[ProviderEnvVar],
    existing_secrets: &BTreeMap<String, Vec<u8>>,
    cipher: &SecretCipher,
) -> Result<SanitizedEnvSecrets, StorageError> {
    let mut sanitized_env = Vec::with_capacity(submitted.len());
    let mut encrypted_secrets = BTreeMap::new();

    for raw_entry in submitted {
        let name = raw_entry.name.trim();

        if name.is_empty() {
            continue;
        }

        let trimmed_id = raw_entry.id.trim();

        let id = if trimmed_id.is_empty() {
            format!("env-{name}")
        } else {
            trimmed_id.to_string()
        };

        let unset = raw_entry.unset == Some(true);
        let sensitive = !unset && raw_entry.sensitive;

        if !sensitive {
            sanitized_env.push(ProviderEnvVar {
                id,
                name: name.to_string(),
                value: if unset {
                    String::new()
                } else {
                    raw_entry.value.clone()
                },
                enabled: raw_entry.enabled,
                sensitive: false,
                unset: if unset { Some(true) } else { None },
                redacted: None,
            });

            continue;
        }

        if !raw_entry.value.is_empty() {
            encrypted_secrets.insert(name.to_string(), cipher.encrypt(&raw_entry.value)?);

            sanitized_env.push(ProviderEnvVar {
                id,
                name: name.to_string(),
                value: String::new(),
                enabled: raw_entry.enabled,
                sensitive: true,
                unset: None,
                redacted: Some(true),
            });

            continue;
        }

        if raw_entry.redacted == Some(true)
            && let Some(existing_blob) = existing_secrets.get(name)
        {
            encrypted_secrets.insert(name.to_string(), existing_blob.clone());

            sanitized_env.push(ProviderEnvVar {
                id,
                name: name.to_string(),
                value: String::new(),
                enabled: raw_entry.enabled,
                sensitive: true,
                unset: None,
                redacted: Some(true),
            });

            continue;
        }

        sanitized_env.push(ProviderEnvVar {
            id,
            name: name.to_string(),
            value: String::new(),
            enabled: raw_entry.enabled,
            sensitive: true,
            unset: None,
            redacted: None,
        });
    }

    Ok(SanitizedEnvSecrets {
        sanitized_env,
        encrypted_secrets,
    })
}

pub fn redact_env_vars_for_client(
    env: &[ProviderEnvVar],
    existing_secrets: &BTreeMap<String, Vec<u8>>,
) -> Vec<ProviderEnvVar> {
    env.iter()
        .map(|entry| {
            if entry.unset == Some(true) {
                return ProviderEnvVar {
                    id: entry.id.clone(),
                    name: entry.name.clone(),
                    value: String::new(),
                    enabled: entry.enabled,
                    sensitive: false,
                    unset: Some(true),
                    redacted: None,
                };
            }

            if !entry.sensitive {
                return ProviderEnvVar {
                    id: entry.id.clone(),
                    name: entry.name.clone(),
                    value: entry.value.clone(),
                    enabled: entry.enabled,
                    sensitive: false,
                    unset: None,
                    redacted: None,
                };
            }

            let has_secret =
                existing_secrets.contains_key(&entry.name) || entry.redacted == Some(true);

            ProviderEnvVar {
                id: entry.id.clone(),
                name: entry.name.clone(),
                value: String::new(),
                enabled: entry.enabled,
                sensitive: true,
                unset: None,
                redacted: if has_secret { Some(true) } else { None },
            }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedEnvVar {
    pub name: String,
    pub value: String,
    pub unset: bool,
    pub unreadable_secret: bool,
}

pub fn resolve_stored_env_vars(
    env: &[ProviderEnvVar],
    encrypted_secrets: &BTreeMap<String, Vec<u8>>,
    cipher: &SecretCipher,
) -> Vec<ResolvedEnvVar> {
    let mut resolved = Vec::new();

    for entry in env {
        if !entry.enabled {
            continue;
        }

        if entry.unset == Some(true) {
            resolved.push(ResolvedEnvVar {
                name: entry.name.clone(),
                value: String::new(),
                unset: true,
                unreadable_secret: false,
            });

            continue;
        }

        if !entry.sensitive || !entry.value.is_empty() {
            resolved.push(ResolvedEnvVar {
                name: entry.name.clone(),
                value: entry.value.clone(),
                unset: false,
                unreadable_secret: false,
            });

            continue;
        }

        let Some(blob) = encrypted_secrets.get(&entry.name) else {
            continue;
        };

        match cipher.decrypt(blob) {
            Some(decrypted) => resolved.push(ResolvedEnvVar {
                name: entry.name.clone(),
                value: decrypted,
                unset: false,
                unreadable_secret: false,
            }),
            None => resolved.push(ResolvedEnvVar {
                name: entry.name.clone(),
                value: String::new(),
                unset: false,
                unreadable_secret: true,
            }),
        }
    }

    resolved
}
