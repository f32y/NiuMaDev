//! OS-native secret key sealing and keystore backends (Windows DPAPI, macOS/iOS Keychain,
//! and Linux Secret Service).

#[cfg(any(target_os = "macos", target_os = "linux"))]
use tracing::warn;

/// Length of sealed symmetric master keys (AES-256).
pub const SECRET_KEY_BYTES: usize = 32;

/// Key-file header tag identifying Windows DPAPI sealed blobs.
pub const KEY_TAG_WINDOWS_DPAPI: u8 = 1;
/// Key-file header tag identifying macOS Keychain account handles.
pub const KEY_TAG_MACOS_KEYCHAIN: u8 = 2;
/// Key-file header tag identifying Linux Secret Service account handles.
pub const KEY_TAG_LINUX_SECRET_SERVICE: u8 = 3;

/// Result of attempting to protect a master key with the current OS keystore.
pub enum SealedMasterKey {
    /// Protected payload and platform tag to write under the `NMDK` header.
    Protected { tag: u8, payload: Vec<u8> },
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
fn random_keychain_account_id() -> String {
    format!("nmt-{}", uuid::Uuid::new_v4().simple())
}

/// Seals a 32-byte master key using the active OS secret protection backend.
///
/// On Windows, DPAPI failure returns `Err`. On macOS/Linux, unavailable keyrings log a warning
/// and return `Ok(SealedMasterKey::FallbackPlaintext)` so headless environments keep working.
pub fn seal_master_key(key: &[u8; SECRET_KEY_BYTES]) -> Result<SealedMasterKey, String> {
    #[cfg(windows)]
    {
        let payload = crate::windows::secret_protect::protect(key)?;

        Ok(SealedMasterKey::Protected {
            tag: KEY_TAG_WINDOWS_DPAPI,
            payload,
        })
    }

    #[cfg(target_os = "macos")]
    {
        let account = random_keychain_account_id();

        if let Err(error) = crate::macos::secret_protect::store_key(&account, key) {
            warn!(
                ?error,
                "macOS Keychain storage unavailable; falling back to local 0600 key file"
            );

            return Ok(SealedMasterKey::FallbackPlaintext);
        }

        Ok(SealedMasterKey::Protected {
            tag: KEY_TAG_MACOS_KEYCHAIN,
            payload: account.into_bytes(),
        })
    }

    #[cfg(target_os = "linux")]
    {
        let account = random_keychain_account_id();

        if let Err(error) = crate::unix::secret_protect::store_linux_key(&account, key) {
            warn!(
                ?error,
                "Linux Secret Service storage unavailable; falling back to local 0600 key file"
            );

            return Ok(SealedMasterKey::FallbackPlaintext);
        }

        Ok(SealedMasterKey::Protected {
            tag: KEY_TAG_LINUX_SECRET_SERVICE,
            payload: account.into_bytes(),
        })
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = key;

        Ok(SealedMasterKey::FallbackPlaintext)
    }
}

/// Unseals a 32-byte master key previously sealed under `tag`.
pub fn unseal_master_key(tag: u8, payload: &[u8]) -> Result<[u8; SECRET_KEY_BYTES], String> {
    match tag {
        KEY_TAG_WINDOWS_DPAPI => {
            #[cfg(windows)]
            {
                crate::windows::secret_protect::unprotect(payload)
            }

            #[cfg(not(windows))]
            {
                let _ = payload;

                Err("secret key protected by Windows DPAPI cannot be opened on this OS".to_string())
            }
        }
        KEY_TAG_MACOS_KEYCHAIN => {
            #[cfg(target_os = "macos")]
            {
                let account = std::str::from_utf8(payload)
                    .map_err(|_| "invalid macOS keychain key handle".to_string())?;

                crate::macos::secret_protect::load_key(account)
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
        KEY_TAG_LINUX_SECRET_SERVICE => {
            #[cfg(target_os = "linux")]
            {
                let account = std::str::from_utf8(payload)
                    .map_err(|_| "invalid Linux secret service key handle".to_string())?;

                crate::unix::secret_protect::load_linux_key(account)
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
        _ => Err("unsupported secret key protection header".to_string()),
    }
}

/// Loads a 32-byte generic password from the iOS Keychain.
#[cfg(target_os = "ios")]
pub fn load_ios_keychain_key(service: &str, account: &str) -> Option<[u8; SECRET_KEY_BYTES]> {
    crate::unix::secret_protect::load_ios_key(service, account)
}

/// Stores a 32-byte generic password in the iOS Keychain.
#[cfg(target_os = "ios")]
pub fn store_ios_keychain_key(service: &str, account: &str, key: &[u8; SECRET_KEY_BYTES]) -> bool {
    crate::unix::secret_protect::store_ios_key(service, account, key)
}
