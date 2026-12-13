//! Windows File Explorer context-menu registration and DLL path verification.

#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};

use anyhow::Result;
#[cfg(not(windows))]
use anyhow::bail;

/// File name of the in-process COM DLL shipped beside `NiuMaDev.exe`.
#[cfg(any(windows, test))]
pub(crate) const SHELL_EXTENSION_DLL_NAME: &str = "NmdShellExt.dll";

/// Shared COM CLSID reused from v1 so enabling v3 integration supersedes legacy entries cleanly.
#[cfg(any(windows, test))]
pub(crate) const SHELL_EXTENSION_CLSID: &str = "{f1d94feb-1aa5-4b27-9440-c3bc16247c61}";

#[cfg(any(windows, test))]
pub(crate) const CLASSES_ROOT: &str = r"Software\Classes";

#[cfg(any(windows, test))]
const VERB_ID: &str = "NiuMaDevOpen";

#[cfg(any(windows, test))]
pub(crate) const ITEM_TYPES: [&str; 2] = [r"Directory", r"Directory\Background"];

#[cfg(any(windows, test))]
pub(crate) const LEGACY_SUFFIXES: [&str; 5] = [
    r"Directory\shell\NiumaTermNewTab",
    r"Directory\Background\shell\NiumaTermNewTab",
    r"CLSID\{f240799c-a056-4f34-a6b0-926b9730ce3f}",
    r"Directory\shell\NiumaTermNewWindow",
    r"Directory\Background\shell\NiumaTermNewWindow",
];

/// Resolves the expected `NmdShellExt.dll` path located alongside `exe_path`.
#[cfg(any(windows, test))]
pub(crate) fn shell_extension_path(exe_path: &Path) -> PathBuf {
    exe_path.with_file_name(SHELL_EXTENSION_DLL_NAME)
}

/// Checks whether a registry `InprocServer32` DLL value points to `expected_dll`.
#[cfg(any(windows, test))]
pub(crate) fn dll_path_matches(registered_dll: &str, expected_dll: &Path) -> bool {
    let registered = normalize_windows_path(registered_dll);
    let expected = normalize_windows_path(&expected_dll.to_string_lossy());

    !registered.is_empty() && registered.eq_ignore_ascii_case(&expected)
}

/// Registers the Explorer context menu for the currently running executable and its adjacent DLL.
pub fn register_shell_integration() -> Result<()> {
    #[cfg(windows)]
    {
        crate::windows::shell_integration::register_shell_integration()
    }

    #[cfg(not(windows))]
    {
        bail!("Windows Explorer context menu integration is available only on Windows")
    }
}

/// Removes the NiuMaDev Explorer context menu registration and any legacy v1 verb keys.
pub fn unregister_shell_integration() -> Result<()> {
    #[cfg(windows)]
    {
        crate::windows::shell_integration::unregister_shell_integration()
    }

    #[cfg(not(windows))]
    {
        bail!("Windows Explorer context menu integration is available only on Windows")
    }
}

/// Returns `true` only when the Explorer verb keys are registered and `InprocServer32` points to
/// the `NmdShellExt.dll` in the current executable's directory.
pub fn is_shell_integration_registered() -> bool {
    #[cfg(windows)]
    {
        crate::windows::shell_integration::is_shell_integration_registered()
    }

    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(any(windows, test))]
pub(crate) fn clsid_key_path(root: &str) -> String {
    format!(r"{root}\CLSID\{SHELL_EXTENSION_CLSID}")
}

#[cfg(any(windows, test))]
pub(crate) fn inproc_server_key_path(root: &str) -> String {
    format!(r"{root}\CLSID\{SHELL_EXTENSION_CLSID}\InprocServer32")
}

#[cfg(any(windows, test))]
pub(crate) fn verb_key_path(root: &str, item_type: &str) -> String {
    format!(r"{root}\{item_type}\shell\{VERB_ID}")
}

#[cfg(any(windows, test))]
pub(crate) fn verb_command_key_path(root: &str, item_type: &str) -> String {
    format!(r"{root}\{item_type}\shell\{VERB_ID}\command")
}

#[cfg(any(windows, test))]
pub(crate) fn owned_registry_roots(root: &str) -> Vec<String> {
    let mut roots = Vec::with_capacity(1 + ITEM_TYPES.len() + LEGACY_SUFFIXES.len());

    roots.push(clsid_key_path(root));

    for item_type in ITEM_TYPES {
        roots.push(verb_key_path(root, item_type));
    }

    for suffix in LEGACY_SUFFIXES {
        roots.push(format!(r"{root}\{suffix}"));
    }

    roots
}

#[cfg(any(windows, test))]
pub(crate) fn normalize_windows_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');

    strip_windows_verbatim_prefix(trimmed).replace('/', r"\")
}

#[cfg(any(windows, test))]
fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if rest.len() >= 4
            && rest.as_bytes()[..3].eq_ignore_ascii_case(b"UNC")
            && rest.as_bytes()[3] == b'\\'
        {
            return format!(r"\\{}", &rest[4..]);
        }

        return rest.to_string();
    }

    if let Some(rest) = raw.strip_prefix("//?/") {
        if rest.len() >= 4
            && rest.as_bytes()[..3].eq_ignore_ascii_case(b"UNC")
            && rest.as_bytes()[3] == b'/'
        {
            return format!("//{}", &rest[4..]);
        }

        return rest.to_string();
    }

    raw.to_string()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        CLASSES_ROOT, SHELL_EXTENSION_CLSID, SHELL_EXTENSION_DLL_NAME, clsid_key_path,
        dll_path_matches, inproc_server_key_path, owned_registry_roots, shell_extension_path,
        verb_command_key_path, verb_key_path,
    };

    #[test]
    fn dll_path_matches_normalizes_case_slashes_quotes_and_extended_prefix() {
        let expected = Path::new(r"C:\App\NiuMaDev\NmdShellExt.dll");

        assert!(dll_path_matches(
            r"C:\App\NiuMaDev\NmdShellExt.dll",
            expected
        ));
        assert!(dll_path_matches(
            r"c:\app\niumadev\nmdshellext.dll",
            expected
        ));
        assert!(dll_path_matches(
            r"C:/App/NiuMaDev/NmdShellExt.dll",
            expected
        ));
        assert!(dll_path_matches(
            r#"  "\\?\C:\App\NiuMaDev\NmdShellExt.dll"  "#,
            expected
        ));
    }

    #[test]
    fn dll_path_matches_rejects_other_directories_and_legacy_dll_names() {
        let expected = Path::new(r"C:\App\NiuMaDev\NmdShellExt.dll");

        assert!(!dll_path_matches(
            r"D:\Other\NiuMaDev\NmdShellExt.dll",
            expected
        ));
        assert!(!dll_path_matches(
            r"C:\App\NiuMaDev\NmtShellExtension.dll",
            expected
        ));
        assert!(!dll_path_matches("", expected));
    }

    #[test]
    fn registry_paths_reuse_v1_clsid_and_clean_up_legacy_verbs() {
        assert_eq!(
            SHELL_EXTENSION_CLSID,
            "{f1d94feb-1aa5-4b27-9440-c3bc16247c61}"
        );
        assert_eq!(SHELL_EXTENSION_DLL_NAME, "NmdShellExt.dll");
        assert_eq!(
            shell_extension_path(Path::new(r"C:\App\NiuMaDev\NiuMaDev.exe")),
            Path::new(r"C:\App\NiuMaDev\NmdShellExt.dll")
        );
        assert_eq!(
            clsid_key_path(CLASSES_ROOT),
            r"Software\Classes\CLSID\{f1d94feb-1aa5-4b27-9440-c3bc16247c61}"
        );
        assert_eq!(
            inproc_server_key_path(CLASSES_ROOT),
            r"Software\Classes\CLSID\{f1d94feb-1aa5-4b27-9440-c3bc16247c61}\InprocServer32"
        );
        assert_eq!(
            verb_key_path(CLASSES_ROOT, "Directory"),
            r"Software\Classes\Directory\shell\NiuMaDevOpen"
        );
        assert_eq!(
            verb_key_path(CLASSES_ROOT, r"Directory\Background"),
            r"Software\Classes\Directory\Background\shell\NiuMaDevOpen"
        );
        assert_eq!(
            verb_command_key_path(CLASSES_ROOT, "Directory"),
            r"Software\Classes\Directory\shell\NiuMaDevOpen\command"
        );
        assert_eq!(
            verb_command_key_path(CLASSES_ROOT, r"Directory\Background"),
            r"Software\Classes\Directory\Background\shell\NiuMaDevOpen\command"
        );

        let roots = owned_registry_roots(CLASSES_ROOT);

        assert!(
            roots
                .iter()
                .any(|root| root == r"Software\Classes\Directory\shell\NiumaTermNewTab")
        );
        assert!(
            roots
                .iter()
                .any(|root| root == r"Software\Classes\Directory\Background\shell\NiumaTermNewTab")
        );
    }
}
