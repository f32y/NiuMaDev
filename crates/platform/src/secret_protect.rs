//! OS-native secret key sealing and keystore backends (Windows DPAPI, macOS/iOS Keychain,
//! and Linux Secret Service).

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::str;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use tracing::warn;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use uuid::Uuid;

#[cfg(target_os = "macos")]
use crate::macos::secret_protect as macos_secret_protect;
#[cfg(target_os = "ios")]
use crate::unix::secret_protect as ios_secret_protect;
#[cfg(target_os = "linux")]
use crate::unix::secret_protect as unix_secret_protect;
#[cfg(windows)]
use crate::windows::secret_protect as windows_secret_protect;

/// Length of sealed symmetric master keys (AES-256).
pub const SECRET_KEY_BYTES: usize = 32;

/// Loads a 32-byte generic password from the iOS Keychain (`None` on non-iOS targets).
pub fn load_ios_keychain_key(service: &str, account: &str) -> Option<[u8; SECRET_KEY_BYTES]> {
    #[cfg(target_os = "ios")]
    {
        ios_secret_protect::load_ios_keychain_key(service, account)
    }

    #[cfg(not(target_os = "ios"))]
    {
        let _ = (service, account);
        None
    }
}

/// Stores a 32-byte generic password in the iOS Keychain (`false` on non-iOS targets).
pub fn store_ios_keychain_key(service: &str, account: &str, key: &[u8; SECRET_KEY_BYTES]) -> bool {
    #[cfg(target_os = "ios")]
    {
        ios_secret_protect::store_ios_keychain_key(service, account, key)
    }

    #[cfg(not(target_os = "ios"))]
    {
        let _ = (service, account, key);
        false
    }
}

/// Semantic OS keystore backend used to seal a master key.
///
/// Binary serialization tags (such as `NMDK` header bytes) belong to the storage layer rather than
/// this OS abstraction crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyProtectionBackend {
    WindowsDpapi,
    MacOsKeychain,
    LinuxSecretService,
}

/// Application-supplied keyring metadata for OS keystores that namespace entries by service/label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyringIdentity {
    pub macos_service: &'static str,
    pub linux_service: &'static str,
    pub linux_label: &'static str,
    pub account_prefix: &'static str,
}

/// Result of attempting to protect a master key with the current OS keystore.
pub enum SealedMasterKey {
    /// Protected payload and OS backend identifier.
    Protected {
        backend: KeyProtectionBackend,
        payload: Vec<u8>,
    },
    /// No OS keystore was available (or supported); caller should fall back to a `0600` key file.
    FallbackPlaintext,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn decode_hex_secret_key(raw: &str) -> Result<[u8; SECRET_KEY_BYTES], String> {
    let bytes =
        hex::decode(raw.trim()).map_err(|_| "invalid hex key in OS keystore".to_string())?;

    if bytes.len() != SECRET_KEY_BYTES {
        return Err(format!(
            "OS keystore returned {}-byte key, expected {SECRET_KEY_BYTES}",
            bytes.len()
        ));
    }

    let mut key = [0u8; SECRET_KEY_BYTES];
    key.copy_from_slice(&bytes);

    Ok(key)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn random_keychain_account_id(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

/// Seals a 32-byte master key using the active OS secret protection backend.
///
/// On Windows, DPAPI failure returns `Err`. On macOS/Linux, unavailable keyrings log a warning
/// and return `Ok(SealedMasterKey::FallbackPlaintext)` so headless environments keep working.
pub fn seal_master_key(
    key: &[u8; SECRET_KEY_BYTES],
    identity: &KeyringIdentity,
) -> Result<SealedMasterKey, String> {
    #[cfg(windows)]
    {
        let _ = identity;
        let payload = windows_secret_protect::protect(key)?;
        Ok(SealedMasterKey::Protected {
            backend: KeyProtectionBackend::WindowsDpapi,
            payload,
        })
    }

    #[cfg(target_os = "macos")]
    {
        let account = random_keychain_account_id(identity.account_prefix);

        if let Err(error) = macos_secret_protect::store_key(identity.macos_service, &account, key) {
            warn!(
                ?error,
                "macOS Keychain storage unavailable; falling back to local 0600 key file"
            );
            return Ok(SealedMasterKey::FallbackPlaintext);
        }

        Ok(SealedMasterKey::Protected {
            backend: KeyProtectionBackend::MacOsKeychain,
            payload: account.into_bytes(),
        })
    }

    #[cfg(target_os = "linux")]
    {
        let account = random_keychain_account_id(identity.account_prefix);

        if let Err(error) = unix_secret_protect::store_linux_key(
            identity.linux_service,
            identity.linux_label,
            &account,
            key,
        ) {
            warn!(
                ?error,
                "Linux Secret Service storage unavailable; falling back to local 0600 key file"
            );
            return Ok(SealedMasterKey::FallbackPlaintext);
        }

        Ok(SealedMasterKey::Protected {
            backend: KeyProtectionBackend::LinuxSecretService,
            payload: account.into_bytes(),
        })
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = (key, identity);
        Ok(SealedMasterKey::FallbackPlaintext)
    }
}

/// Unseals a 32-byte master key previously sealed by `backend`.
pub fn unseal_master_key(
    backend: KeyProtectionBackend,
    payload: &[u8],
    identity: &KeyringIdentity,
) -> Result<[u8; SECRET_KEY_BYTES], String> {
    let _ = identity;

    match backend {
        KeyProtectionBackend::WindowsDpapi => {
            #[cfg(windows)]
            {
                windows_secret_protect::unprotect(payload)
            }

            #[cfg(not(windows))]
            {
                let _ = payload;
                Err("secret key protected by Windows DPAPI cannot be opened on this OS".to_string())
            }
        }
        KeyProtectionBackend::MacOsKeychain => {
            #[cfg(target_os = "macos")]
            {
                let account = str::from_utf8(payload)
                    .map_err(|_| "invalid macOS keychain key handle".to_string())?;
                macos_secret_protect::load_key(identity.macos_service, account)
            }

            #[cfg(not(target_os = "macos"))]
            {
                let _ = payload;
                Err(
                    "secret key protected by macOS Keychain cannot be opened on this OS"
                        .to_string(),
                )
            }
        }
        KeyProtectionBackend::LinuxSecretService => {
            #[cfg(target_os = "linux")]
            {
                let account = str::from_utf8(payload)
                    .map_err(|_| "invalid Linux secret service key handle".to_string())?;
                unix_secret_protect::load_linux_key(identity.linux_service, account)
            }

            #[cfg(not(target_os = "linux"))]
            {
                let _ = payload;
                Err(
                    "secret key protected by Linux Secret Service cannot be opened on this OS"
                        .to_string(),
                )
            }
        }
    }
}
