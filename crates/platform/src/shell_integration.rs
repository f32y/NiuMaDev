//! Windows File Explorer context-menu registration and DLL path verification.

#[cfg(windows)]
use std::path::{Path, PathBuf};

use anyhow::Result;
#[cfg(not(windows))]
use anyhow::bail;

#[cfg(windows)]
use crate::path::strip_windows_verbatim_prefix;
#[cfg(windows)]
use crate::windows::shell_integration as windows_shell_integration;

#[cfg(windows)]
pub(crate) const CLASSES_ROOT: &str = r"Software\Classes";

#[cfg(windows)]
pub(crate) const ITEM_TYPES: [&str; 2] = [r"Directory", r"Directory\Background"];

/// Application-supplied Windows File Explorer shell extension specification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellIntegrationSpec {
    /// File name of the in-process COM DLL shipped beside the executable.
    pub dll_name: &'static str,
    /// COM CLSID string (including braces).
    pub clsid: &'static str,
    /// Explorer shell verb registry key identifier.
    pub verb_id: &'static str,
    /// Display title shown in the Explorer context menu.
    pub verb_title: &'static str,
    /// Legacy registry suffixes under `HKCU\Software\Classes` to clean up on register/unregister.
    pub legacy_suffixes: &'static [&'static str],
}

/// Resolves the expected shell extension DLL path located alongside `exe_path`.
#[cfg(windows)]
pub(crate) fn shell_extension_path(spec: &ShellIntegrationSpec, exe_path: &Path) -> PathBuf {
    exe_path.with_file_name(spec.dll_name)
}

/// Checks whether a registry `InprocServer32` DLL value points to `expected_dll`.
#[cfg(windows)]
pub(crate) fn dll_path_matches(registered_dll: &str, expected_dll: &Path) -> bool {
    let registered = normalize_windows_path(registered_dll);
    let expected = normalize_windows_path(&expected_dll.to_string_lossy());
    !registered.is_empty() && registered.eq_ignore_ascii_case(&expected)
}

/// Registers the Explorer context menu for the currently running executable and its adjacent DLL.
pub fn register_shell_integration(spec: &ShellIntegrationSpec) -> Result<()> {
    #[cfg(windows)]
    {
        windows_shell_integration::register_shell_integration(spec)
    }

    #[cfg(not(windows))]
    {
        let _ = spec;
        bail!("Windows Explorer context menu integration is available only on Windows")
    }
}

/// Removes the Explorer context menu registration and any legacy verb keys listed in `spec`.
pub fn unregister_shell_integration(spec: &ShellIntegrationSpec) -> Result<()> {
    #[cfg(windows)]
    {
        windows_shell_integration::unregister_shell_integration(spec)
    }

    #[cfg(not(windows))]
    {
        let _ = spec;
        bail!("Windows Explorer context menu integration is available only on Windows")
    }
}

/// Returns `true` only when the Explorer verb keys are registered and `InprocServer32` points to
/// the shell extension DLL in the current executable's directory.
pub fn is_shell_integration_registered(spec: &ShellIntegrationSpec) -> bool {
    #[cfg(windows)]
    {
        windows_shell_integration::is_shell_integration_registered(spec)
    }

    #[cfg(not(windows))]
    {
        let _ = spec;
        false
    }
}

#[cfg(windows)]
pub(crate) fn clsid_key_path(spec: &ShellIntegrationSpec, root: &str) -> String {
    format!(r"{root}\CLSID\{}", spec.clsid)
}

#[cfg(windows)]
pub(crate) fn inproc_server_key_path(spec: &ShellIntegrationSpec, root: &str) -> String {
    format!(r"{root}\CLSID\{}\InprocServer32", spec.clsid)
}

#[cfg(windows)]
pub(crate) fn verb_key_path(spec: &ShellIntegrationSpec, root: &str, item_type: &str) -> String {
    format!(r"{root}\{item_type}\shell\{}", spec.verb_id)
}

#[cfg(windows)]
pub(crate) fn verb_command_key_path(
    spec: &ShellIntegrationSpec,
    root: &str,
    item_type: &str,
) -> String {
    format!(r"{root}\{item_type}\shell\{}\command", spec.verb_id)
}

#[cfg(windows)]
pub(crate) fn owned_registry_roots(spec: &ShellIntegrationSpec, root: &str) -> Vec<String> {
    let mut roots = Vec::with_capacity(1 + ITEM_TYPES.len() + spec.legacy_suffixes.len());
    roots.push(clsid_key_path(spec, root));

    for item_type in ITEM_TYPES {
        roots.push(verb_key_path(spec, root, item_type));
    }

    for suffix in spec.legacy_suffixes {
        roots.push(format!(r"{root}\{suffix}"));
    }

    roots
}

#[cfg(windows)]
pub(crate) fn normalize_windows_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    strip_windows_verbatim_prefix(trimmed).replace('/', r"\")
}
