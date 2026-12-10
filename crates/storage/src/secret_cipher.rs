use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{fs, process};

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::{AeadCore, AeadInPlace, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Key, Nonce, Tag};
use nmd_protocol::provider::{ProviderApiConfig, ProviderEnvVar};

use crate::error::StorageError;

static KEY_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const FORMAT_VERSION: u8 = 2;
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const KEY_BYTES: usize = 32;

const KEY_FILE_MAGIC: &[u8; 4] = b"NMDK";
const KEY_TAG_WINDOWS_DPAPI: u8 = 1;
const KEY_TAG_MACOS_KEYCHAIN: u8 = 2;
const KEY_TAG_LINUX_SECRET_SERVICE: u8 = 3;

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

    OsRng.fill_bytes(&mut key);

    key
}

pub fn load_or_create_secret_key(path: &Path) -> Result<[u8; KEY_BYTES], StorageError> {
    match fs::read(path) {
        Ok(bytes) if bytes.len() > KEY_FILE_MAGIC.len() && bytes.starts_with(KEY_FILE_MAGIC) => {
            return unseal_protected_key(&bytes);
        }
        Ok(bytes) if bytes.len() == KEY_BYTES => {
            let mut key = [0u8; KEY_BYTES];

            key.copy_from_slice(&bytes);

            // Upgrade pre-existing raw key files into OS-protected storage on first read.
            let _ = persist_secret_key(path, &key);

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

    persist_secret_key(path, &key)?;

    Ok(key)
}

fn unseal_protected_key(raw: &[u8]) -> Result<[u8; KEY_BYTES], StorageError> {
    let tag = raw[KEY_FILE_MAGIC.len()];
    let payload = &raw[KEY_FILE_MAGIC.len() + 1..];

    match tag {
        KEY_TAG_WINDOWS_DPAPI => {
            #[cfg(windows)]
            {
                windows_dpapi::unprotect(payload)
            }

            #[cfg(not(windows))]
            {
                let _ = payload;

                Err(StorageError::Crypto(
                    "secret key protected by Windows DPAPI cannot be opened on this OS".to_string(),
                ))
            }
        }
        KEY_TAG_MACOS_KEYCHAIN => {
            #[cfg(target_os = "macos")]
            {
                let account = str::from_utf8(payload).map_err(|_| {
                    StorageError::Crypto("invalid macOS keychain key handle".into())
                })?;

                macos_keychain::load_key(account)
            }

            #[cfg(not(target_os = "macos"))]
            {
                let _ = payload;

                Err(StorageError::Crypto(
                    "secret key protected by macOS Keychain cannot be opened on this OS"
                        .to_string(),
                ))
            }
        }
        KEY_TAG_LINUX_SECRET_SERVICE => {
            #[cfg(target_os = "linux")]
            {
                let account = str::from_utf8(payload).map_err(|_| {
                    StorageError::Crypto("invalid Linux secret service key handle".into())
                })?;

                linux_secret_service::load_key(account)
            }

            #[cfg(not(target_os = "linux"))]
            {
                let _ = payload;

                Err(StorageError::Crypto(
                    "secret key protected by Linux Secret Service cannot be opened on this OS"
                        .to_string(),
                ))
            }
        }
        _ => Err(StorageError::Crypto(
            "unsupported secret key protection header".to_string(),
        )),
    }
}

fn persist_secret_key(path: &Path, key: &[u8; KEY_BYTES]) -> Result<(), StorageError> {
    #[cfg(windows)]
    {
        let protected = windows_dpapi::protect(key)?;

        let mut payload = Vec::with_capacity(KEY_FILE_MAGIC.len() + 1 + protected.len());

        payload.extend_from_slice(KEY_FILE_MAGIC);
        payload.push(KEY_TAG_WINDOWS_DPAPI);
        payload.extend_from_slice(&protected);

        write_key_file_atomic(path, &payload)
    }

    #[cfg(target_os = "macos")]
    {
        let account = random_keychain_account_id();

        if macos_keychain::store_key(&account, key).is_ok() {
            let mut payload = Vec::with_capacity(KEY_FILE_MAGIC.len() + 1 + account.len());

            payload.extend_from_slice(KEY_FILE_MAGIC);
            payload.push(KEY_TAG_MACOS_KEYCHAIN);
            payload.extend_from_slice(account.as_bytes());

            return write_key_file_atomic(path, &payload);
        }

        write_key_file_atomic(path, key)
    }

    #[cfg(target_os = "linux")]
    {
        let account = random_keychain_account_id();

        if linux_secret_service::store_key(&account, key).is_ok() {
            let mut payload = Vec::with_capacity(KEY_FILE_MAGIC.len() + 1 + account.len());

            payload.extend_from_slice(KEY_FILE_MAGIC);
            payload.push(KEY_TAG_LINUX_SECRET_SERVICE);
            payload.extend_from_slice(account.as_bytes());

            return write_key_file_atomic(path, &payload);
        }

        write_key_file_atomic(path, key)
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        write_key_file_atomic(path, key)
    }
}

fn write_key_file_atomic(path: &Path, payload: &[u8]) -> Result<(), StorageError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let seq = KEY_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut temp_name = path.as_os_str().to_os_string();

    temp_name.push(format!(".tmp-{}-{seq}", process::id()));

    let temp_path = PathBuf::from(temp_name);

    if let Err(error) = fs::write(&temp_path, payload) {
        let _ = fs::remove_file(&temp_path);

        return Err(StorageError::Io(error));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if let Err(error) = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&temp_path);

            return Err(StorageError::Io(error));
        }
    }

    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);

        return Err(StorageError::Io(error));
    }

    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn random_keychain_account_id() -> String {
    let mut raw = [0u8; 16];

    OsRng.fill_bytes(&mut raw);

    format!("nmt-{}", hex::encode(raw))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn decode_hex_secret_key(raw: &str) -> Result<[u8; KEY_BYTES], StorageError> {
    let bytes = hex::decode(raw.trim())
        .map_err(|_| StorageError::Crypto("invalid hex key in OS keystore".to_string()))?;

    if bytes.len() != KEY_BYTES {
        return Err(StorageError::Crypto(format!(
            "OS keystore returned {}-byte key, expected {KEY_BYTES}",
            bytes.len()
        )));
    }

    let mut key = [0u8; KEY_BYTES];

    key.copy_from_slice(&bytes);

    Ok(key)
}

#[cfg(windows)]
mod windows_dpapi {
    use std::ffi::c_void;
    use std::{ptr, slice};

    use super::{KEY_BYTES, StorageError};

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x01;
    const DPAPI_ENTROPY: &[u8] = b"NiuMaDev.SecretKey.v3";

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    struct LocalAllocGuard {
        ptr: *mut u8,
        len: usize,
        zeroize: bool,
    }

    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: `self.ptr` was allocated by CryptProtectData/CryptUnprotectData via LocalAlloc.
                unsafe {
                    if self.zeroize && self.len > 0 {
                        ptr::write_bytes(self.ptr, 0, self.len);
                    }

                    LocalFree(self.ptr.cast());
                }
            }
        }
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;

        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    pub(super) fn protect(key: &[u8; KEY_BYTES]) -> Result<Vec<u8>, StorageError> {
        let input = DataBlob {
            cb_data: key.len() as u32,
            pb_data: key.as_ptr().cast_mut(),
        };

        let entropy = DataBlob {
            cb_data: DPAPI_ENTROPY.len() as u32,
            pb_data: DPAPI_ENTROPY.as_ptr().cast_mut(),
        };

        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };

        // SAFETY: Input and entropy slices stay alive for the duration of the FFI call.
        let ok = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };

        if ok == 0 || output.pb_data.is_null() {
            return Err(StorageError::Crypto(
                "Windows DPAPI CryptProtectData failed".to_string(),
            ));
        }

        let len = output.cb_data as usize;

        let _guard = LocalAllocGuard {
            ptr: output.pb_data,
            len,
            zeroize: false,
        };

        // SAFETY: `output.pb_data` is valid for `len` initialized bytes until `_guard` drops.
        let bytes = unsafe { slice::from_raw_parts(output.pb_data, len) };

        Ok(bytes.to_vec())
    }

    pub(super) fn unprotect(blob: &[u8]) -> Result<[u8; KEY_BYTES], StorageError> {
        if blob.is_empty() {
            return Err(StorageError::Crypto(
                "Windows DPAPI secret key payload is empty".to_string(),
            ));
        }

        let input = DataBlob {
            cb_data: u32::try_from(blob.len())
                .map_err(|_| StorageError::Crypto("DPAPI secret key blob too large".to_string()))?,
            pb_data: blob.as_ptr().cast_mut(),
        };

        let entropy = DataBlob {
            cb_data: DPAPI_ENTROPY.len() as u32,
            pb_data: DPAPI_ENTROPY.as_ptr().cast_mut(),
        };

        let mut output = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };

        // SAFETY: Input and entropy slices stay alive for the duration of the FFI call.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };

        if ok == 0 || output.pb_data.is_null() {
            return Err(StorageError::Crypto(
                "Windows DPAPI CryptUnprotectData failed".to_string(),
            ));
        }

        let len = output.cb_data as usize;

        let _guard = LocalAllocGuard {
            ptr: output.pb_data,
            len,
            zeroize: true,
        };

        if len != KEY_BYTES {
            return Err(StorageError::Crypto(format!(
                "Windows DPAPI unprotected {len} bytes, expected {KEY_BYTES}"
            )));
        }

        // SAFETY: `output.pb_data` is valid for `KEY_BYTES` bytes until `_guard` zeroizes and frees it.
        let bytes = unsafe { slice::from_raw_parts(output.pb_data, KEY_BYTES) };

        let mut key = [0u8; KEY_BYTES];

        key.copy_from_slice(bytes);

        Ok(key)
    }
}

#[cfg(target_os = "macos")]
mod macos_keychain {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::{KEY_BYTES, StorageError, decode_hex_secret_key};

    const KEYCHAIN_SERVICE: &str = "io.f32.NiuMaDev.secret-key";

    pub(super) fn store_key(account: &str, key: &[u8; KEY_BYTES]) -> Result<(), StorageError> {
        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| StorageError::Crypto(format!("failed to spawn security CLI: {err}")))?;

        if let Some(mut stdin) = child.stdin.take() {
            let encoded = hex::encode(key);

            writeln!(
                stdin,
                "add-generic-password -U -s {KEYCHAIN_SERVICE} -a {account} -w {encoded}"
            )
            .map_err(|err| {
                StorageError::Crypto(format!("failed writing keychain command: {err}"))
            })?;
        }

        let status = child
            .wait()
            .map_err(|err| StorageError::Crypto(format!("security CLI failed: {err}")))?;

        if !status.success() {
            return Err(StorageError::Crypto(
                "macOS Keychain rejected storing secret key".to_string(),
            ));
        }

        Ok(())
    }

    pub(super) fn load_key(account: &str) -> Result<[u8; KEY_BYTES], StorageError> {
        let output = Command::new("/usr/bin/security")
            .args([
                "find-generic-password",
                "-s",
                KEYCHAIN_SERVICE,
                "-a",
                account,
                "-w",
            ])
            .output()
            .map_err(|err| StorageError::Crypto(format!("failed to read macOS Keychain: {err}")))?;

        if !output.status.success() {
            return Err(StorageError::Crypto(
                "macOS Keychain secret key entry not found or locked".to_string(),
            ));
        }

        let text = String::from_utf8(output.stdout)
            .map_err(|_| StorageError::Crypto("non-UTF-8 macOS Keychain response".to_string()))?;

        decode_hex_secret_key(&text)
    }
}

#[cfg(target_os = "linux")]
mod linux_secret_service {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::{KEY_BYTES, StorageError, decode_hex_secret_key};

    pub(super) fn store_key(account: &str, key: &[u8; KEY_BYTES]) -> Result<(), StorageError> {
        let mut child = Command::new("secret-tool")
            .args([
                "store",
                "--label=NiuMaDev Secret Key",
                "service",
                "niumadev",
                "account",
                account,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| StorageError::Crypto(format!("failed to spawn secret-tool: {err}")))?;

        if let Some(mut stdin) = child.stdin.take() {
            let encoded = hex::encode(key);

            stdin.write_all(encoded.as_bytes()).map_err(|err| {
                StorageError::Crypto(format!("failed writing secret-tool stdin: {err}"))
            })?;
        }

        let status = child
            .wait()
            .map_err(|err| StorageError::Crypto(format!("secret-tool failed: {err}")))?;

        if !status.success() {
            return Err(StorageError::Crypto(
                "Linux Secret Service rejected storing secret key".to_string(),
            ));
        }

        Ok(())
    }

    pub(super) fn load_key(account: &str) -> Result<[u8; KEY_BYTES], StorageError> {
        let output = Command::new("secret-tool")
            .args(["lookup", "service", "niumadev", "account", account])
            .output()
            .map_err(|err| StorageError::Crypto(format!("failed to run secret-tool: {err}")))?;

        if !output.status.success() {
            return Err(StorageError::Crypto(
                "Linux Secret Service key entry not found or locked".to_string(),
            ));
        }

        let text = String::from_utf8(output.stdout)
            .map_err(|_| StorageError::Crypto("non-UTF-8 secret-tool response".to_string()))?;

        decode_hex_secret_key(&text)
    }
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
        self.encrypt_bytes_with_aad(plaintext.as_bytes(), b"")
    }

    pub fn encrypt_with_aad(&self, plaintext: &str, aad: &[u8]) -> Result<Vec<u8>, StorageError> {
        self.encrypt_bytes_with_aad(plaintext.as_bytes(), aad)
    }

    pub fn encrypt_bytes(&self, plaintext: &[u8]) -> Result<Vec<u8>, StorageError> {
        self.encrypt_bytes_with_aad(plaintext, b"")
    }

    pub fn encrypt_bytes_with_aad(
        &self,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, StorageError> {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);

        let mut buffer = plaintext.to_vec();

        let tag = self
            .cipher
            .encrypt_in_place_detached(&nonce, aad, &mut buffer)
            .map_err(|_| StorageError::Crypto("aes-256-gcm encrypt failed".to_string()))?;

        let mut output = Vec::with_capacity(1 + IV_BYTES + TAG_BYTES + buffer.len());

        output.push(FORMAT_VERSION);
        output.extend_from_slice(nonce.as_slice());
        output.extend_from_slice(tag.as_slice());
        output.extend_from_slice(&buffer);

        Ok(output)
    }

    pub fn decrypt(&self, payload: &[u8]) -> Option<String> {
        self.decrypt_with_aad(payload, b"")
    }

    pub fn decrypt_with_aad(&self, payload: &[u8], aad: &[u8]) -> Option<String> {
        let bytes = self.decrypt_bytes_with_aad(payload, aad)?;

        String::from_utf8(bytes).ok()
    }

    pub fn decrypt_bytes(&self, payload: &[u8]) -> Option<Vec<u8>> {
        self.decrypt_bytes_with_aad(payload, b"")
    }

    pub fn decrypt_bytes_with_aad(&self, payload: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
        if payload.len() < 1 + IV_BYTES + TAG_BYTES || payload[0] != FORMAT_VERSION {
            return None;
        }

        let nonce = Nonce::from_slice(&payload[1..1 + IV_BYTES]);
        let tag = Tag::from_slice(&payload[1 + IV_BYTES..1 + IV_BYTES + TAG_BYTES]);

        let mut buffer = payload[1 + IV_BYTES + TAG_BYTES..].to_vec();

        self.cipher
            .decrypt_in_place_detached(nonce, aad, &mut buffer, tag)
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
pub const PROVIDER_CUSTOM_API_KEY_SECRET_NAME: &str = "__niumadev.custom_api_key";

/// Sanitizes a submitted `ProviderApiConfig` for database storage, encrypting any newly entered
/// API key or preserving an existing encrypted secret when `api_key_redacted == Some(true)`.
pub fn prepare_custom_api_for_storage(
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
    let trimmed_key = raw.api_key.trim();

    let api_key_redacted = if !trimmed_key.is_empty() {
        let aad = scope.env_aad(PROVIDER_CUSTOM_API_KEY_SECRET_NAME);

        encrypted_secrets.insert(
            PROVIDER_CUSTOM_API_KEY_SECRET_NAME.to_string(),
            cipher.encrypt_with_aad(trimmed_key, aad.as_bytes())?,
        );

        Some(true)
    } else if raw.api_key_redacted == Some(true)
        && let Some(existing_blob) = existing_secrets.get(PROVIDER_CUSTOM_API_KEY_SECRET_NAME)
    {
        encrypted_secrets.insert(
            PROVIDER_CUSTOM_API_KEY_SECRET_NAME.to_string(),
            existing_blob.clone(),
        );

        Some(true)
    } else {
        None
    };

    let sanitized = ProviderApiConfig {
        endpoint,
        api_key: String::new(),
        api_key_redacted,
    };

    Ok((!sanitized.is_empty()).then_some(sanitized))
}

/// Returns a client-safe redacted view of a provider's `ProviderApiConfig`.
pub fn redact_custom_api_for_client(
    api: Option<&ProviderApiConfig>,
    existing_secrets: &BTreeMap<String, Vec<u8>>,
) -> Option<ProviderApiConfig> {
    let has_secret = existing_secrets.contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME)
        || api.is_some_and(|cfg| cfg.api_key_redacted == Some(true));

    let endpoint = api
        .map(|cfg| cfg.endpoint.trim().to_string())
        .unwrap_or_default();

    let redacted = ProviderApiConfig {
        endpoint,
        api_key: String::new(),
        api_key_redacted: has_secret.then_some(true),
    };

    (!redacted.is_empty()).then_some(redacted)
}

/// Resolves the plaintext Custom API key for a provider, preferring any unsaved plaintext key
/// present on a draft over the stored encrypted secret.
pub fn resolve_stored_custom_api_key(
    scope: SecretScope<'_>,
    api: Option<&ProviderApiConfig>,
    encrypted_secrets: &BTreeMap<String, Vec<u8>>,
    cipher: &SecretCipher,
) -> Option<String> {
    let cfg = api?;
    let trimmed = cfg.api_key.trim();

    if !trimmed.is_empty() {
        return Some(trimmed.to_string());
    }

    if cfg.api_key_redacted != Some(true) {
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

    #[test]
    fn secret_key_roundtrips_and_upgrades_plaintext_key_files() {
        let dir = tempdir().expect("temp dir");
        let key_path = dir.path().join("secret.key");

        let created = load_or_create_secret_key(&key_path).expect("create key");
        let reloaded = load_or_create_secret_key(&key_path).expect("reload key");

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

        let loaded_legacy = load_or_create_secret_key(&legacy_path).expect("upgrade legacy key");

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

        assert!(load_or_create_secret_key(&key_path).is_err());
    }

    #[test]
    fn truncated_non_magic_key_file_refuses_to_overwrite() {
        let dir = tempdir().expect("temp dir");
        let key_path = dir.path().join("truncated.key");
        let junk = b"not-a-valid-key";

        fs::write(&key_path, junk).expect("write junk");

        let err = load_or_create_secret_key(&key_path).unwrap_err();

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
        assert_eq!(cipher.decrypt(&ciphertext), None);
    }

    #[test]
    fn custom_api_key_encrypts_preserves_replaces_and_clears() {
        let cipher = SecretCipher::ephemeral();
        let scope = SecretScope::Provider("codex-custom");
        let existing = BTreeMap::new();

        let mut secrets = BTreeMap::new();

        // 1. Initial save encrypts plaintext key and stores redacted flag.
        let initial = ProviderApiConfig {
            endpoint: "  https://gateway.example/v1  ".to_string(),
            api_key: "sk-initial-key".to_string(),
            api_key_redacted: None,
        };

        let sanitized =
            prepare_custom_api_for_storage(scope, Some(&initial), &existing, &mut secrets, &cipher)
                .expect("prepare initial")
                .expect("non-empty api config");

        assert_eq!(sanitized.endpoint, "https://gateway.example/v1");
        assert!(sanitized.api_key.is_empty());
        assert_eq!(sanitized.api_key_redacted, Some(true));
        assert!(secrets.contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME));

        assert_eq!(
            resolve_stored_custom_api_key(scope, Some(&sanitized), &secrets, &cipher).as_deref(),
            Some("sk-initial-key")
        );

        // 2. Saving endpoint edit with api_key empty + api_key_redacted=true preserves secret.
        let mut secrets_v2 = BTreeMap::new();

        let edited_endpoint = ProviderApiConfig {
            endpoint: "https://gateway-2.example/v1".to_string(),
            api_key: String::new(),
            api_key_redacted: Some(true),
        };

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
        assert_eq!(sanitized_v2.api_key_redacted, Some(true));
        assert_eq!(
            resolve_stored_custom_api_key(scope, Some(&sanitized_v2), &secrets_v2, &cipher)
                .as_deref(),
            Some("sk-initial-key")
        );

        // 3. Clearing api_key_redacted removes the encrypted secret.
        let mut secrets_v3 = BTreeMap::new();

        let cleared_key = ProviderApiConfig {
            endpoint: "https://gateway-2.example/v1".to_string(),
            api_key: String::new(),
            api_key_redacted: None,
        };

        let sanitized_v3 = prepare_custom_api_for_storage(
            scope,
            Some(&cleared_key),
            &secrets_v2,
            &mut secrets_v3,
            &cipher,
        )
        .expect("prepare v3")
        .expect("endpoint remains");

        assert_eq!(sanitized_v3.api_key_redacted, None);
        assert!(!secrets_v3.contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME));
        assert_eq!(
            resolve_stored_custom_api_key(scope, Some(&sanitized_v3), &secrets_v3, &cipher),
            None
        );
    }
}
