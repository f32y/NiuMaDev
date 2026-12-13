//! OS-native secret key sealing and keystore backends (Windows DPAPI, macOS/iOS Keychain,
//! and Linux Secret Service).

/// Length of sealed symmetric master keys (AES-256).
pub const SECRET_KEY_BYTES: usize = 32;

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

/// Seals a 32-byte key with Windows DPAPI (current-user scope, no UI).
#[cfg(windows)]
pub fn protect_windows_dpapi(key: &[u8; SECRET_KEY_BYTES]) -> Result<Vec<u8>, String> {
    crate::windows::secret_protect::protect(key)
}

/// Unseals a 32-byte key protected by Windows DPAPI.
#[cfg(windows)]
pub fn unprotect_windows_dpapi(blob: &[u8]) -> Result<[u8; SECRET_KEY_BYTES], String> {
    crate::windows::secret_protect::unprotect(blob)
}

/// Stores a 32-byte key in the macOS login Keychain under `account`.
#[cfg(target_os = "macos")]
pub fn store_macos_keychain_key(account: &str, key: &[u8; SECRET_KEY_BYTES]) -> Result<(), String> {
    crate::macos::secret_protect::store_key(account, key)
}

/// Loads a 32-byte key from the macOS login Keychain under `account`.
#[cfg(target_os = "macos")]
pub fn load_macos_keychain_key(account: &str) -> Result<[u8; SECRET_KEY_BYTES], String> {
    crate::macos::secret_protect::load_key(account)
}

/// Stores a 32-byte key in the Linux Secret Service (`secret-tool`) under `account`.
#[cfg(target_os = "linux")]
pub fn store_linux_secret_service_key(
    account: &str,
    key: &[u8; SECRET_KEY_BYTES],
) -> Result<(), String> {
    crate::unix::secret_protect::store_linux_key(account, key)
}

/// Loads a 32-byte key from the Linux Secret Service (`secret-tool`) under `account`.
#[cfg(target_os = "linux")]
pub fn load_linux_secret_service_key(account: &str) -> Result<[u8; SECRET_KEY_BYTES], String> {
    crate::unix::secret_protect::load_linux_key(account)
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
