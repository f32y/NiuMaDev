use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use aes_gcm::aead::inout::InOutBuf;
use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce, Tag};
use nmd_platform::fs::{AtomicWriteOptions, write_file_atomically};
use nmd_platform::secret_protect::{
    KeyProtectionBackend, KeyringIdentity, SealedMasterKey, seal_master_key, unseal_master_key,
};

use crate::error::StorageError;
use crate::provider::{ProviderApiConfig, ProviderConfig, ProviderEnvVar, SecretFieldValue};

const FORMAT_VERSION: u8 = 2;
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const KEY_BYTES: usize = 32;

const KEY_FILE_MAGIC: &[u8; 4] = b"NMDK";
const KEY_TAG_WINDOWS_DPAPI: u8 = 1;
const KEY_TAG_MACOS_KEYCHAIN: u8 = 2;
const KEY_TAG_LINUX_SECRET_SERVICE: u8 = 3;

fn backend_to_key_tag(backend: KeyProtectionBackend) -> u8 {
    match backend {
        KeyProtectionBackend::WindowsDpapi => KEY_TAG_WINDOWS_DPAPI,
        KeyProtectionBackend::MacOsKeychain => KEY_TAG_MACOS_KEYCHAIN,
        KeyProtectionBackend::LinuxSecretService => KEY_TAG_LINUX_SECRET_SERVICE,
    }
}

fn key_tag_to_backend(tag: u8) -> Option<KeyProtectionBackend> {
    match tag {
        KEY_TAG_WINDOWS_DPAPI => Some(KeyProtectionBackend::WindowsDpapi),
        KEY_TAG_MACOS_KEYCHAIN => Some(KeyProtectionBackend::MacOsKeychain),
        KEY_TAG_LINUX_SECRET_SERVICE => Some(KeyProtectionBackend::LinuxSecretService),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretKeyProtection {
    WindowsDpapi,
    MacOsKeychain,
    LinuxSecretService,
    PlaintextFile,
}

pub fn inspect_secret_key_protection(path: &Path) -> Option<SecretKeyProtection> {
    let bytes = fs::read(path).ok()?;

    if bytes.len() > KEY_FILE_MAGIC.len() && bytes.starts_with(KEY_FILE_MAGIC) {
        return match bytes[KEY_FILE_MAGIC.len()] {
            KEY_TAG_WINDOWS_DPAPI => Some(SecretKeyProtection::WindowsDpapi),
            KEY_TAG_MACOS_KEYCHAIN => Some(SecretKeyProtection::MacOsKeychain),
            KEY_TAG_LINUX_SECRET_SERVICE => Some(SecretKeyProtection::LinuxSecretService),
            _ => None,
        };
    }

    (bytes.len() == KEY_BYTES).then_some(SecretKeyProtection::PlaintextFile)
}

pub fn create_ephemeral_secret_key() -> [u8; KEY_BYTES] {
    let mut key = [0u8; KEY_BYTES];

    getrandom::fill(&mut key).expect("OS RNG unavailable");

    key
}

pub fn load_or_create_secret_key(
    path: &Path,
    keyring: &KeyringIdentity,
) -> Result<[u8; KEY_BYTES], StorageError> {
    match fs::read(path) {
        Ok(bytes) if bytes.len() > KEY_FILE_MAGIC.len() && bytes.starts_with(KEY_FILE_MAGIC) => {
            return unseal_protected_key(&bytes, keyring);
        }
        Ok(bytes) if bytes.len() == KEY_BYTES => {
            let mut key = [0u8; KEY_BYTES];

            key.copy_from_slice(&bytes);

            // Upgrade pre-existing raw key files into OS-protected storage on first read.
            let _ = persist_secret_key(path, &key, keyring);

            return Ok(key);
        }
        Ok(_) => {
            return Err(StorageError::Crypto(
                "corrupted secret key file; refusing to overwrite existing key".to_string(),
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(StorageError::Io(error)),
    }

    let key = create_ephemeral_secret_key();

    persist_secret_key(path, &key, keyring)?;

    Ok(key)
}

fn unseal_protected_key(
    raw: &[u8],
    keyring: &KeyringIdentity,
) -> Result<[u8; KEY_BYTES], StorageError> {
    let tag = raw[KEY_FILE_MAGIC.len()];
    let payload = &raw[KEY_FILE_MAGIC.len() + 1..];

    let backend = key_tag_to_backend(tag)
        .ok_or_else(|| StorageError::Crypto("unsupported secret key protection header".into()))?;

    unseal_master_key(backend, payload, keyring).map_err(StorageError::Crypto)
}

fn persist_secret_key(
    path: &Path,
    key: &[u8; KEY_BYTES],
    keyring: &KeyringIdentity,
) -> Result<(), StorageError> {
    match seal_master_key(key, keyring).map_err(StorageError::Crypto)? {
        SealedMasterKey::Protected { backend, payload } => {
            let mut framed = Vec::with_capacity(KEY_FILE_MAGIC.len() + 1 + payload.len());

            framed.extend_from_slice(KEY_FILE_MAGIC);
            framed.push(backend_to_key_tag(backend));
            framed.extend_from_slice(&payload);

            write_key_file_atomic(path, &framed)
        }
        SealedMasterKey::FallbackPlaintext => write_key_file_atomic(path, key),
    }
}

fn write_key_file_atomic(path: &Path, payload: &[u8]) -> Result<(), StorageError> {
    write_file_atomically(
        path,
        payload,
        AtomicWriteOptions {
            create_parents: true,
            mode_0600: true,
            ..AtomicWriteOptions::default()
        },
    )
    .map_err(StorageError::Io)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretScope<'a> {
    Global,
    Provider(&'a str),
}

impl SecretScope<'_> {
    pub fn env_aad(self, env_name: &str) -> String {
        match self {
            Self::Global => global_env_aad(env_name),
            Self::Provider(provider_id) => provider_env_aad(provider_id, env_name),
        }
    }
}

pub fn global_env_aad(env_name: &str) -> String {
    format!("global:{env_name}")
}

pub fn provider_env_aad(provider_id: &str, env_name: &str) -> String {
    format!("provider:{provider_id}:{env_name}")
}

pub fn mcp_secret_aad(server_id: &str, entry_kind: &str, entry_name: &str) -> String {
    format!("mcp:{server_id}:{entry_kind}:{entry_name}")
}

/// AES-256-GCM cipher with binary layout:
/// `[version=2 (1B) | iv (12B) | authTag (16B) | ciphertext]`.
pub struct SecretCipher {
    cipher: Aes256Gcm,
}

impl SecretCipher {
    pub fn new(key: &[u8; KEY_BYTES]) -> Self {
        let key = Key::<Aes256Gcm>::from(*key);

        Self {
            cipher: Aes256Gcm::new(&key),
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

    pub fn encrypt_with_aad(&self, plaintext: &str, aad: &[u8]) -> Result<Vec<u8>, StorageError> {
        self.encrypt_bytes_with_aad(plaintext.as_bytes(), aad)
    }

    pub fn encrypt_bytes_with_aad(
        &self,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, StorageError> {
        let mut nonce_bytes = [0u8; IV_BYTES];

        getrandom::fill(&mut nonce_bytes)
            .map_err(|_| StorageError::Crypto("aes-256-gcm nonce generation failed".to_string()))?;

        let nonce = Nonce::from(nonce_bytes);

        let mut buffer = plaintext.to_vec();

        let tag = self
            .cipher
            .encrypt_inout_detached(&nonce, aad, InOutBuf::from(buffer.as_mut_slice()))
            .map_err(|_| StorageError::Crypto("aes-256-gcm encrypt failed".to_string()))?;

        let mut output = Vec::with_capacity(1 + IV_BYTES + TAG_BYTES + buffer.len());

        output.push(FORMAT_VERSION);
        output.extend_from_slice(nonce.as_slice());
        output.extend_from_slice(tag.as_slice());
        output.extend_from_slice(&buffer);

        Ok(output)
    }

    pub fn decrypt_with_aad(&self, payload: &[u8], aad: &[u8]) -> Option<String> {
        let bytes = self.decrypt_bytes_with_aad(payload, aad)?;

        String::from_utf8(bytes).ok()
    }

    pub fn decrypt_bytes_with_aad(&self, payload: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
        if payload.len() < 1 + IV_BYTES + TAG_BYTES || payload[0] != FORMAT_VERSION {
            return None;
        }

        let nonce = Nonce::try_from(&payload[1..1 + IV_BYTES]).ok()?;
        let tag = Tag::try_from(&payload[1 + IV_BYTES..1 + IV_BYTES + TAG_BYTES]).ok()?;

        let mut buffer = payload[1 + IV_BYTES + TAG_BYTES..].to_vec();

        self.cipher
            .decrypt_inout_detached(&nonce, aad, InOutBuf::from(buffer.as_mut_slice()), &tag)
            .ok()?;

        Some(buffer)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SanitizedEnvSecrets {
    pub(crate) sanitized_env: Vec<ProviderEnvVar>,
    pub(crate) encrypted_secrets: BTreeMap<String, Vec<u8>>,
}

pub(crate) fn prepare_env_vars_for_storage(
    scope: SecretScope<'_>,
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
            let aad = scope.env_aad(name);

            encrypted_secrets.insert(
                name.to_string(),
                cipher.encrypt_with_aad(&raw_entry.value, aad.as_bytes())?,
            );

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

pub(crate) fn redact_env_vars_for_client(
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

/// Decrypted provider credentials resolved from storage (or an unsaved draft) for process spawning.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedProviderSecrets {
    pub env_vars: Vec<ResolvedEnvVar>,
    pub custom_api_key: Option<String>,
    pub custom_api_secret_stored: bool,
}

impl ResolvedProviderSecrets {
    /// Resolves plaintext environment variables and any unsaved plaintext custom API key directly
    /// from a `ProviderConfig` without accessing encrypted storage.
    pub fn from_unsaved_provider(provider: &ProviderConfig) -> Self {
        let env_vars = provider
            .env
            .iter()
            .filter(|entry| entry.enabled)
            .filter_map(|entry| {
                if entry.unset == Some(true) {
                    return Some(ResolvedEnvVar {
                        name: entry.name.clone(),
                        value: String::new(),
                        unset: true,
                        unreadable_secret: false,
                    });
                }

                if !entry.sensitive || !entry.value.is_empty() {
                    return Some(ResolvedEnvVar {
                        name: entry.name.clone(),
                        value: entry.value.clone(),
                        unset: false,
                        unreadable_secret: false,
                    });
                }

                None
            })
            .collect();

        let custom_api_key = provider
            .options
            .custom_api()
            .and_then(|cfg| cfg.plaintext_key())
            .map(str::to_string);

        Self {
            env_vars,
            custom_api_key,
            custom_api_secret_stored: false,
        }
    }
}

/// Result of persisting a provider config alongside its encrypted secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedProviderSecrets {
    pub sanitized: ProviderConfig,
    pub redacted: ProviderConfig,
    pub secrets_changed: bool,
}

pub(crate) fn resolve_stored_env_vars(
    scope: SecretScope<'_>,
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

        let aad = scope.env_aad(&entry.name);

        match cipher.decrypt_with_aad(blob, aad.as_bytes()) {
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

/// Reserved `provider_secrets.env_name` key storing a provider's encrypted Custom API key.
/// Contains `.` so it can never collide with a valid environment variable name.
pub(crate) const PROVIDER_CUSTOM_API_KEY_SECRET_NAME: &str = "__niumadev.custom_api_key";

/// Sanitizes a submitted `ProviderApiConfig` for database storage, encrypting any newly entered
/// API key or preserving an existing encrypted secret when `SecretFieldValue::StoredRedacted`.
pub(crate) fn prepare_custom_api_for_storage(
    scope: SecretScope<'_>,
    submitted: Option<&ProviderApiConfig>,
    existing_secrets: &BTreeMap<String, Vec<u8>>,
    encrypted_secrets: &mut BTreeMap<String, Vec<u8>>,
    cipher: &SecretCipher,
) -> Result<Option<ProviderApiConfig>, StorageError> {
    let Some(raw) = submitted else {
        return Ok(None);
    };

    let endpoint = raw.endpoint.trim().to_string();

    let api_key = if let Some(trimmed_key) = raw.plaintext_key() {
        let aad = scope.env_aad(PROVIDER_CUSTOM_API_KEY_SECRET_NAME);

        encrypted_secrets.insert(
            PROVIDER_CUSTOM_API_KEY_SECRET_NAME.to_string(),
            cipher.encrypt_with_aad(trimmed_key, aad.as_bytes())?,
        );

        SecretFieldValue::StoredRedacted
    } else if raw.is_redacted()
        && let Some(existing_blob) = existing_secrets.get(PROVIDER_CUSTOM_API_KEY_SECRET_NAME)
    {
        encrypted_secrets.insert(
            PROVIDER_CUSTOM_API_KEY_SECRET_NAME.to_string(),
            existing_blob.clone(),
        );

        SecretFieldValue::StoredRedacted
    } else {
        SecretFieldValue::Unset
    };

    let sanitized = ProviderApiConfig {
        endpoint,
        api_key,
        protocol: raw.protocol,
    };

    Ok((!sanitized.is_empty()).then_some(sanitized))
}

/// Returns a client-safe redacted view of a provider's `ProviderApiConfig`.
pub(crate) fn redact_custom_api_for_client(
    api: Option<&ProviderApiConfig>,
    existing_secrets: &BTreeMap<String, Vec<u8>>,
) -> Option<ProviderApiConfig> {
    let has_secret = existing_secrets.contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME)
        || api.is_some_and(ProviderApiConfig::is_redacted);

    let endpoint = api
        .map(|cfg| cfg.endpoint.trim().to_string())
        .unwrap_or_default();

    let protocol = api.and_then(|cfg| cfg.protocol);

    let redacted = ProviderApiConfig::redacted(endpoint, has_secret).with_protocol(protocol);

    (!redacted.is_empty()).then_some(redacted)
}

/// Resolves the plaintext Custom API key for a provider, preferring any unsaved plaintext key
/// present on a draft over the stored encrypted secret.
pub(crate) fn resolve_stored_custom_api_key(
    scope: SecretScope<'_>,
    api: Option<&ProviderApiConfig>,
    encrypted_secrets: &BTreeMap<String, Vec<u8>>,
    cipher: &SecretCipher,
) -> Option<String> {
    let cfg = api?;

    if let Some(trimmed) = cfg.plaintext_key() {
        return Some(trimmed.to_string());
    }

    if !cfg.is_redacted() {
        return None;
    }

    let blob = encrypted_secrets.get(PROVIDER_CUSTOM_API_KEY_SECRET_NAME)?;
    let aad = scope.env_aad(PROVIDER_CUSTOM_API_KEY_SECRET_NAME);

    cipher
        .decrypt_with_aad(blob, aad.as_bytes())
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    const TEST_KEYRING: KeyringIdentity = KeyringIdentity {
        macos_service: "io.f32.NmdStorageTest.secret-key",
        linux_service: "nmd-storage-test",
        linux_label: "NmdStorageTest Secret Key",
        account_prefix: "nmdtest",
    };

    #[test]
    fn secret_key_roundtrips_and_upgrades_plaintext_key_files() {
        let dir = tempdir().expect("temp dir");
        let key_path = dir.path().join("secret.key");

        let created = load_or_create_secret_key(&key_path, &TEST_KEYRING).expect("create key");
        let reloaded = load_or_create_secret_key(&key_path, &TEST_KEYRING).expect("reload key");

        assert_eq!(created, reloaded);

        #[cfg(windows)]
        {
            let on_disk = fs::read(&key_path).expect("read key file");

            assert!(on_disk.starts_with(KEY_FILE_MAGIC));
            assert_eq!(on_disk[KEY_FILE_MAGIC.len()], KEY_TAG_WINDOWS_DPAPI);
            assert!(
                !on_disk.windows(KEY_BYTES).any(|win| win == created),
                "raw 32-byte key must not appear on disk in plaintext"
            );
            assert_eq!(
                inspect_secret_key_protection(&key_path),
                Some(SecretKeyProtection::WindowsDpapi)
            );
        }

        // Legacy 32-byte raw key must return the identical key and upgrade on disk.
        let legacy_path = dir.path().join("legacy.key");
        let legacy_key = [0xABu8; KEY_BYTES];

        fs::write(&legacy_path, legacy_key).expect("write legacy key");

        let loaded_legacy =
            load_or_create_secret_key(&legacy_path, &TEST_KEYRING).expect("upgrade legacy key");

        assert_eq!(loaded_legacy, legacy_key);

        #[cfg(windows)]
        assert_eq!(
            inspect_secret_key_protection(&legacy_path),
            Some(SecretKeyProtection::WindowsDpapi)
        );
    }

    #[test]
    fn corrupted_protected_key_fails_instead_of_silently_regenerating() {
        let dir = tempdir().expect("temp dir");
        let key_path = dir.path().join("broken.key");

        let mut bad = Vec::new();

        bad.extend_from_slice(KEY_FILE_MAGIC);
        bad.push(KEY_TAG_WINDOWS_DPAPI);
        bad.extend_from_slice(b"corrupted-dpapi-blob");

        fs::write(&key_path, bad).expect("write broken key");

        assert!(load_or_create_secret_key(&key_path, &TEST_KEYRING).is_err());
    }

    #[test]
    fn truncated_non_magic_key_file_refuses_to_overwrite() {
        let dir = tempdir().expect("temp dir");
        let key_path = dir.path().join("truncated.key");
        let junk = b"not-a-valid-key";

        fs::write(&key_path, junk).expect("write junk");

        let err = load_or_create_secret_key(&key_path, &TEST_KEYRING).unwrap_err();

        assert!(matches!(err, StorageError::Crypto(_)));
        assert_eq!(fs::read(&key_path).expect("read key"), junk);
    }

    #[test]
    fn aad_prevents_cross_scope_ciphertext_substitution() {
        let cipher = SecretCipher::ephemeral();
        let aad_a = provider_env_aad("claude", "API_KEY");
        let aad_b = provider_env_aad("codex", "API_KEY");

        let ciphertext = cipher
            .encrypt_with_aad("sk-secret-123", aad_a.as_bytes())
            .expect("encrypt");

        assert_eq!(
            cipher.decrypt_with_aad(&ciphertext, aad_a.as_bytes()),
            Some("sk-secret-123".to_string())
        );
        assert_eq!(cipher.decrypt_with_aad(&ciphertext, aad_b.as_bytes()), None);
        assert_eq!(cipher.decrypt_with_aad(&ciphertext, b""), None);
    }

    #[test]
    fn custom_api_key_encrypts_preserves_replaces_and_clears() {
        let cipher = SecretCipher::ephemeral();
        let scope = SecretScope::Provider("codex-custom");
        let existing = BTreeMap::new();

        let mut secrets = BTreeMap::new();

        // 1. Initial save encrypts plaintext key and stores redacted flag.
        let initial = ProviderApiConfig::with_plaintext_key(
            "  https://gateway.example/v1  ",
            "sk-initial-key",
        );

        let sanitized =
            prepare_custom_api_for_storage(scope, Some(&initial), &existing, &mut secrets, &cipher)
                .expect("prepare initial")
                .expect("non-empty api config");

        assert_eq!(sanitized.endpoint, "https://gateway.example/v1");
        assert!(sanitized.plaintext_key().is_none());
        assert!(sanitized.is_redacted());
        assert!(secrets.contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME));

        assert_eq!(
            resolve_stored_custom_api_key(scope, Some(&sanitized), &secrets, &cipher).as_deref(),
            Some("sk-initial-key")
        );

        // 2. Saving endpoint edit with StoredRedacted preserves secret.
        let mut secrets_v2 = BTreeMap::new();

        let edited_endpoint = ProviderApiConfig::redacted("https://gateway-2.example/v1", true);

        let sanitized_v2 = prepare_custom_api_for_storage(
            scope,
            Some(&edited_endpoint),
            &secrets,
            &mut secrets_v2,
            &cipher,
        )
        .expect("prepare v2")
        .expect("non-empty v2");

        assert_eq!(sanitized_v2.endpoint, "https://gateway-2.example/v1");
        assert!(sanitized_v2.is_redacted());
        assert_eq!(
            resolve_stored_custom_api_key(scope, Some(&sanitized_v2), &secrets_v2, &cipher)
                .as_deref(),
            Some("sk-initial-key")
        );

        // 3. Clearing api_key removes the encrypted secret.
        let mut secrets_v3 = BTreeMap::new();

        let cleared_key = ProviderApiConfig::redacted("https://gateway-2.example/v1", false);

        let sanitized_v3 = prepare_custom_api_for_storage(
            scope,
            Some(&cleared_key),
            &secrets_v2,
            &mut secrets_v3,
            &cipher,
        )
        .expect("prepare v3")
        .expect("endpoint remains");

        assert!(!sanitized_v3.is_redacted());
        assert!(!secrets_v3.contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME));
        assert_eq!(
            resolve_stored_custom_api_key(scope, Some(&sanitized_v3), &secrets_v3, &cipher),
            None
        );
    }

    #[test]
    fn custom_api_protocol_override_persists_across_storage_and_redaction() {
        use nmd_protocol::provider::ProviderApiProtocol;

        let cipher = SecretCipher::ephemeral();
        let scope = SecretScope::Provider("codex-proto");
        let existing = BTreeMap::new();

        let mut secrets = BTreeMap::new();

        let initial =
            ProviderApiConfig::with_plaintext_key("https://anthropic-proxy.example", "sk-proto-1")
                .with_protocol(Some(ProviderApiProtocol::Anthropic));

        let sanitized =
            prepare_custom_api_for_storage(scope, Some(&initial), &existing, &mut secrets, &cipher)
                .expect("prepare with protocol")
                .expect("non-empty api config");

        assert_eq!(sanitized.protocol, Some(ProviderApiProtocol::Anthropic));
        assert!(sanitized.is_redacted());

        let redacted =
            redact_custom_api_for_client(Some(&sanitized), &secrets).expect("redacted config");

        assert_eq!(redacted.protocol, Some(ProviderApiProtocol::Anthropic));
        assert_eq!(redacted.endpoint, "https://anthropic-proxy.example");
        assert!(redacted.is_redacted());

        // Protocol override alone keeps ProviderApiConfig non-empty (for env-var endpoints).
        let proto_only =
            ProviderApiConfig::redacted("", false).with_protocol(Some(ProviderApiProtocol::Gemini));

        assert!(!proto_only.is_empty());

        let encoded = serde_json::to_string(&proto_only).expect("serialize");
        let decoded: ProviderApiConfig = serde_json::from_str(&encoded).expect("deserialize");

        assert_eq!(decoded, proto_only);

        // Legacy JSON without `protocol` deserializes with `protocol: None`.
        let legacy: ProviderApiConfig =
            serde_json::from_str(r#"{"endpoint":"https://legacy.example/v1"}"#)
                .expect("deserialize legacy");

        assert_eq!(legacy.protocol, None);
        assert_eq!(legacy.endpoint, "https://legacy.example/v1");
    }

    #[test]
    fn env_secret_aad_rejects_cross_scope_decryption() {
        let cipher = SecretCipher::ephemeral();

        let submitted = vec![ProviderEnvVar {
            id: "g-1".to_string(),
            name: "GLOBAL_TOKEN".to_string(),
            value: "tok-999".to_string(),
            enabled: true,
            sensitive: true,
            unset: None,
            redacted: None,
        }];

        let prepared = prepare_env_vars_for_storage(
            SecretScope::Global,
            &submitted,
            &BTreeMap::new(),
            &cipher,
        )
        .expect("prepare global secret");

        let ok_scope = resolve_stored_env_vars(
            SecretScope::Global,
            &prepared.sanitized_env,
            &prepared.encrypted_secrets,
            &cipher,
        );

        assert_eq!(ok_scope[0].value, "tok-999");
        assert!(!ok_scope[0].unreadable_secret);

        let wrong_scope = resolve_stored_env_vars(
            SecretScope::Provider("claude"),
            &prepared.sanitized_env,
            &prepared.encrypted_secrets,
            &cipher,
        );

        assert!(wrong_scope[0].unreadable_secret);
    }
}
