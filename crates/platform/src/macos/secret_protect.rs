//! macOS Keychain secret-key persistence via `/usr/bin/security`.

use std::io::Write;
use std::process::{Command, Stdio};

use crate::secret_protect::{SECRET_KEY_BYTES, decode_hex_secret_key};

const KEYCHAIN_SERVICE: &str = "io.f32.NiuMaDev.secret-key";

pub(crate) fn store_key(account: &str, key: &[u8; SECRET_KEY_BYTES]) -> Result<(), String> {
    let mut child = Command::new("/usr/bin/security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("failed to spawn security CLI: {err}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let encoded = hex::encode(key);

        writeln!(
            stdin,
            "add-generic-password -U -s {KEYCHAIN_SERVICE} -a {account} -w {encoded}"
        )
        .map_err(|err| format!("failed writing keychain command: {err}"))?;
    }

    let status = child
        .wait()
        .map_err(|err| format!("security CLI failed: {err}"))?;

    if !status.success() {
        return Err("macOS Keychain rejected storing secret key".to_string());
    }

    Ok(())
}

pub(crate) fn load_key(account: &str) -> Result<[u8; SECRET_KEY_BYTES], String> {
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
        .map_err(|err| format!("failed to read macOS Keychain: {err}"))?;

    if !output.status.success() {
        return Err("macOS Keychain secret key entry not found or locked".to_string());
    }

    let text = String::from_utf8(output.stdout)
        .map_err(|_| "non-UTF-8 macOS Keychain response".to_string())?;

    decode_hex_secret_key(&text)
}
