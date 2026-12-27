//! Linux Secret Service (`secret-tool`) and iOS Keychain (`security-framework`) helpers.

#[cfg(target_os = "linux")]
use std::io::Write;
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};

#[cfg(any(target_os = "linux", target_os = "ios"))]
use crate::secret_protect::SECRET_KEY_BYTES;
#[cfg(target_os = "linux")]
use crate::secret_protect::decode_hex_secret_key;

#[cfg(target_os = "linux")]
pub(crate) fn store_linux_key(
    service: &str,
    label: &str,
    account: &str,
    key: &[u8; SECRET_KEY_BYTES],
) -> Result<(), String> {
    let label_arg = format!("--label={label}");

    let mut child = Command::new("secret-tool")
        .args(["store", &label_arg, "service", service, "account", account])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("failed to spawn secret-tool: {err}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let encoded = hex::encode(key);
        stdin
            .write_all(encoded.as_bytes())
            .map_err(|err| format!("failed writing secret-tool stdin: {err}"))?;
    }

    let status = child
        .wait()
        .map_err(|err| format!("secret-tool failed: {err}"))?;

    if !status.success() {
        return Err("Linux Secret Service rejected storing secret key".to_string());
    }

    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn load_linux_key(
    service: &str,
    account: &str,
) -> Result<[u8; SECRET_KEY_BYTES], String> {
    let output = Command::new("secret-tool")
        .args(["lookup", "service", service, "account", account])
        .output()
        .map_err(|err| format!("failed to run secret-tool: {err}"))?;

    if !output.status.success() {
        return Err("Linux Secret Service key entry not found or locked".to_string());
    }

    let text = String::from_utf8(output.stdout)
        .map_err(|_| "non-UTF-8 secret-tool response".to_string())?;
    decode_hex_secret_key(&text)
}

/// Loads a 32-byte generic password from the iOS Keychain.
#[cfg(target_os = "ios")]
pub fn load_ios_keychain_key(service: &str, account: &str) -> Option<[u8; SECRET_KEY_BYTES]> {
    use security_framework::passwords::get_generic_password;

    get_generic_password(service, account)
        .ok()
        .and_then(|bytes| <[u8; SECRET_KEY_BYTES]>::try_from(bytes).ok())
}

/// Stores a 32-byte generic password in the iOS Keychain.
#[cfg(target_os = "ios")]
pub fn store_ios_keychain_key(service: &str, account: &str, key: &[u8; SECRET_KEY_BYTES]) -> bool {
    use security_framework::passwords::set_generic_password;

    set_generic_password(service, account, key).is_ok()
}
