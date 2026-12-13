//! Windows File Explorer context-menu registration and DLL path verification.

#[cfg(any(windows, test))]
use std::path::{Path, PathBuf};

use anyhow::Result;
#[cfg(not(windows))]
use anyhow::bail;

#[cfg(any(windows, test))]
pub(crate) const CLASSES_ROOT: &str = r"Software\Classes";

#[cfg(any(windows, test))]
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
#[cfg(any(windows, test))]
pub(crate) fn shell_extension_path(spec: &ShellIntegrationSpec, exe_path: &Path) -> PathBuf {
    exe_path.with_file_name(spec.dll_name)
}

/// Checks whether a registry `InprocServer32` DLL value points to `expected_dll`.
#[cfg(any(windows, test))]
pub(crate) fn dll_path_matches(registered_dll: &str, expected_dll: &Path) -> bool {
    let registered = normalize_windows_path(registered_dll);
    let expected = normalize_windows_path(&expected_dll.to_string_lossy());

    !registered.is_empty() && registered.eq_ignore_ascii_case(&expected)
}

/// Registers the Explorer context menu for the currently running executable and its adjacent DLL.
pub fn register_shell_integration(spec: &ShellIntegrationSpec) -> Result<()> {
    #[cfg(windows)]
    {
        crate::windows::shell_integration::register_shell_integration(spec)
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
        crate::windows::shell_integration::unregister_shell_integration(spec)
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
        crate::windows::shell_integration::is_shell_integration_registered(spec)
    }

    #[cfg(not(windows))]
    {
        let _ = spec;

        false
    }
}

#[cfg(any(windows, test))]
pub(crate) fn clsid_key_path(spec: &ShellIntegrationSpec, root: &str) -> String {
    format!(r"{root}\CLSID\{}", spec.clsid)
}

#[cfg(any(windows, test))]
pub(crate) fn inproc_server_key_path(spec: &ShellIntegrationSpec, root: &str) -> String {
    format!(r"{root}\CLSID\{}\InprocServer32", spec.clsid)
}

#[cfg(any(windows, test))]
pub(crate) fn verb_key_path(spec: &ShellIntegrationSpec, root: &str, item_type: &str) -> String {
    format!(r"{root}\{item_type}\shell\{}", spec.verb_id)
}

#[cfg(any(windows, test))]
pub(crate) fn verb_command_key_path(
    spec: &ShellIntegrationSpec,
    root: &str,
    item_type: &str,
) -> String {
    format!(r"{root}\{item_type}\shell\{}\command", spec.verb_id)
}

#[cfg(any(windows, test))]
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
        CLASSES_ROOT, ShellIntegrationSpec, clsid_key_path, dll_path_matches,
        inproc_server_key_path, owned_registry_roots, shell_extension_path, verb_command_key_path,
        verb_key_path,
    };

    const TEST_SPEC: ShellIntegrationSpec = ShellIntegrationSpec {
        dll_name: "DemoShellExt.dll",
        clsid: "{f1d94feb-1aa5-4b27-9440-c3bc16247c61}",
        verb_id: "DemoAppOpen",
        verb_title: "Open in DemoApp",
        legacy_suffixes: &[
            r"Directory\shell\LegacyNewTab",
            r"Directory\Background\shell\LegacyNewTab",
        ],
    };

    #[test]
    fn dll_path_matches_normalizes_case_slashes_quotes_and_extended_prefix() {
        let expected = Path::new(r"C:\App\Demo\DemoShellExt.dll");

        assert!(dll_path_matches(r"C:\App\Demo\DemoShellExt.dll", expected));
        assert!(dll_path_matches(r"c:\app\demo\demoshellext.dll", expected));
        assert!(dll_path_matches(r"C:/App/Demo/DemoShellExt.dll", expected));
        assert!(dll_path_matches(
            r#"  "\\?\C:\App\Demo\DemoShellExt.dll"  "#,
            expected
        ));
    }

    #[test]
    fn dll_path_matches_rejects_other_directories_and_legacy_dll_names() {
        let expected = Path::new(r"C:\App\Demo\DemoShellExt.dll");

        assert!(!dll_path_matches(
            r"D:\Other\Demo\DemoShellExt.dll",
            expected
        ));
        assert!(!dll_path_matches(
            r"C:\App\Demo\LegacyShellExt.dll",
            expected
        ));
        assert!(!dll_path_matches("", expected));
    }

    #[test]
    fn registry_paths_derive_from_spec_and_clean_up_legacy_verbs() {
        assert_eq!(
            shell_extension_path(&TEST_SPEC, Path::new(r"C:\App\Demo\Demo.exe")),
            Path::new(r"C:\App\Demo\DemoShellExt.dll")
        );
        assert_eq!(
            clsid_key_path(&TEST_SPEC, CLASSES_ROOT),
            r"Software\Classes\CLSID\{f1d94feb-1aa5-4b27-9440-c3bc16247c61}"
        );
        assert_eq!(
            inproc_server_key_path(&TEST_SPEC, CLASSES_ROOT),
            r"Software\Classes\CLSID\{f1d94feb-1aa5-4b27-9440-c3bc16247c61}\InprocServer32"
        );
        assert_eq!(
            verb_key_path(&TEST_SPEC, CLASSES_ROOT, "Directory"),
            r"Software\Classes\Directory\shell\DemoAppOpen"
        );
        assert_eq!(
            verb_key_path(&TEST_SPEC, CLASSES_ROOT, r"Directory\Background"),
            r"Software\Classes\Directory\Background\shell\DemoAppOpen"
        );
        assert_eq!(
            verb_command_key_path(&TEST_SPEC, CLASSES_ROOT, "Directory"),
            r"Software\Classes\Directory\shell\DemoAppOpen\command"
        );
        assert_eq!(
            verb_command_key_path(&TEST_SPEC, CLASSES_ROOT, r"Directory\Background"),
            r"Software\Classes\Directory\Background\shell\DemoAppOpen\command"
        );

        let roots = owned_registry_roots(&TEST_SPEC, CLASSES_ROOT);

        assert!(
            roots
                .iter()
                .any(|root| root == r"Software\Classes\Directory\shell\LegacyNewTab")
        );
        assert!(
            roots
                .iter()
                .any(|root| root == r"Software\Classes\Directory\Background\shell\LegacyNewTab")
        );
    }
}
