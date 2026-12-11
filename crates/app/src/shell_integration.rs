//! Windows File Explorer context-menu registration and DLL path verification.
//!
//! Registration writes only under `HKCU\Software\Classes` so portable installations can toggle
//! Explorer integration without elevation. A registration counts as active only when its
//! `InprocServer32` entry points to the `NmdShellExt.dll` beside the currently running binary.

#[cfg(windows)]
use std::env;
use std::path::{Path, PathBuf};

use anyhow::Result;
#[cfg(not(windows))]
use anyhow::bail;
#[cfg(windows)]
use anyhow::{Context as _, bail};
#[cfg(windows)]
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
#[cfg(windows)]
use windows_registry::CURRENT_USER;

/// File name of the in-process COM DLL shipped beside `NiuMaDev.exe`.
pub const SHELL_EXTENSION_DLL_NAME: &str = "NmdShellExt.dll";

/// Shared COM CLSID reused from v1 so enabling v3 integration supersedes legacy entries cleanly.
pub const SHELL_EXTENSION_CLSID: &str = "{f1d94feb-1aa5-4b27-9440-c3bc16247c61}";

#[cfg(any(windows, test))]
const CLASSES_ROOT: &str = r"Software\Classes";

#[cfg(any(windows, test))]
const VERB_ID: &str = "NiuMaDevOpen";

#[cfg(windows)]
const VERB_TITLE: &str = "Open in NiuMaDev";

#[cfg(any(windows, test))]
const ITEM_TYPES: [&str; 2] = [r"Directory", r"Directory\Background"];

#[cfg(any(windows, test))]
const LEGACY_SUFFIXES: [&str; 5] = [
    r"Directory\shell\NiumaTermNewTab",
    r"Directory\Background\shell\NiumaTermNewTab",
    r"CLSID\{f240799c-a056-4f34-a6b0-926b9730ce3f}",
    r"Directory\shell\NiumaTermNewWindow",
    r"Directory\Background\shell\NiumaTermNewWindow",
];

/// Resolves the expected `NmdShellExt.dll` path located alongside `exe_path`.
pub fn shell_extension_path(exe_path: &Path) -> PathBuf {
    exe_path.with_file_name(SHELL_EXTENSION_DLL_NAME)
}

/// Checks whether a registry `InprocServer32` DLL value points to `expected_dll`.
///
/// Both sides are normalized for extended-length prefixes, slash direction, and ASCII case so
/// equivalent Windows paths compare equal while DLLs in other directories or with legacy names
/// report as unregistered.
pub fn dll_path_matches(registered_dll: &str, expected_dll: &Path) -> bool {
    let registered = normalize_windows_path(registered_dll);
    let expected = normalize_windows_path(&path_string(expected_dll));

    !registered.is_empty() && registered.eq_ignore_ascii_case(&expected)
}

/// Registers the Explorer context menu for the currently running executable and its adjacent DLL.
#[cfg(windows)]
pub fn register_shell_integration() -> Result<()> {
    let exe_path = env::current_exe().context("failed to resolve current executable path")?;
    let dll_path = shell_extension_path(&exe_path);

    if !dll_path.is_file() {
        bail!(
            "{SHELL_EXTENSION_DLL_NAME} not found at {}",
            dll_path.display()
        );
    }

    register_shell_integration_under(CLASSES_ROOT, &exe_path, &dll_path)
}

/// Registers the Explorer context menu on Windows only.
#[cfg(not(windows))]
pub fn register_shell_integration() -> Result<()> {
    bail!("Windows Explorer context menu integration is available only on Windows")
}

/// Removes the NiuMaDev Explorer context menu registration and any legacy v1 verb keys.
#[cfg(windows)]
pub fn unregister_shell_integration() -> Result<()> {
    unregister_shell_integration_under(CLASSES_ROOT)
}

/// Removes the Explorer context menu on Windows only.
#[cfg(not(windows))]
pub fn unregister_shell_integration() -> Result<()> {
    bail!("Windows Explorer context menu integration is available only on Windows")
}

/// Returns `true` only when the Explorer verb keys are registered and `InprocServer32` points to
/// the `NmdShellExt.dll` in the current executable's directory.
#[cfg(windows)]
pub fn is_shell_integration_registered() -> bool {
    let Ok(exe_path) = env::current_exe() else {
        return false;
    };

    is_shell_integration_registered_under(CLASSES_ROOT, &exe_path)
}

/// Returns `false` on non-Windows platforms.
#[cfg(not(windows))]
pub fn is_shell_integration_registered() -> bool {
    false
}

#[cfg(windows)]
fn is_shell_integration_registered_under(root: &str, exe_path: &Path) -> bool {
    let expected_dll = shell_extension_path(exe_path);

    let Ok(inproc_key) = CURRENT_USER.open(inproc_server_key_path(root)) else {
        return false;
    };

    let Ok(registered_dll) = inproc_key.get_string("") else {
        return false;
    };

    if !dll_path_matches(&registered_dll, &expected_dll) {
        return false;
    }

    ITEM_TYPES.iter().all(|item_type| {
        let verb_path = verb_key_path(root, item_type);

        if CURRENT_USER
            .open(verb_command_key_path(root, item_type))
            .is_ok()
        {
            return false;
        }

        CURRENT_USER
            .open(&verb_path)
            .and_then(|key| key.get_string("ExplorerCommandHandler"))
            .is_ok_and(|handler| handler.trim().eq_ignore_ascii_case(SHELL_EXTENSION_CLSID))
    })
}

#[cfg(windows)]
fn register_shell_integration_under(root: &str, exe_path: &Path, dll_path: &Path) -> Result<()> {
    let exe_str = normalize_windows_path(&path_string(exe_path));
    let dll_str = normalize_windows_path(&path_string(dll_path));
    let icon = format!("{exe_str},0");

    for suffix in LEGACY_SUFFIXES {
        remove_registry_tree(&format!(r"{root}\{suffix}"))?;
    }

    let clsid_key = CURRENT_USER
        .create(clsid_key_path(root))
        .context("failed to create shell extension CLSID registry key")?;

    clsid_key
        .set_string("", VERB_TITLE)
        .context("failed to set CLSID description")?;

    let inproc_key = clsid_key
        .create("InprocServer32")
        .context("failed to create InprocServer32 registry key")?;

    inproc_key
        .set_string("", &dll_str)
        .context("failed to set InprocServer32 DLL path")?;

    inproc_key
        .set_string("ThreadingModel", "Apartment")
        .context("failed to set InprocServer32 ThreadingModel")?;

    for item_type in ITEM_TYPES {
        let key_path = verb_key_path(root, item_type);

        // Recreate the verb key cleanly so any earlier `command` subkey or extra values are removed
        // and the entry stays in the ExplorerCommandHandler group alongside Open in Terminal.
        remove_registry_tree(&key_path)?;

        let key = CURRENT_USER
            .create(&key_path)
            .with_context(|| format!("failed to create context menu key {key_path}"))?;

        key.set_string("MUIVerb", VERB_TITLE)
            .with_context(|| format!("failed to set MUIVerb on {key_path}"))?;

        key.set_string("Icon", &icon)
            .with_context(|| format!("failed to set Icon on {key_path}"))?;

        key.set_string("ExplorerCommandHandler", SHELL_EXTENSION_CLSID)
            .with_context(|| format!("failed to set ExplorerCommandHandler on {key_path}"))?;
    }

    Ok(())
}

#[cfg(windows)]
fn unregister_shell_integration_under(root: &str) -> Result<()> {
    for path in owned_registry_roots(root) {
        remove_registry_tree(&path)?;
    }

    Ok(())
}

#[cfg(windows)]
fn remove_registry_tree(path: &str) -> Result<()> {
    match CURRENT_USER.remove_tree(path) {
        Ok(()) => Ok(()),
        Err(error)
            if error.code() == ERROR_FILE_NOT_FOUND.to_hresult()
                || error.code() == ERROR_PATH_NOT_FOUND.to_hresult() =>
        {
            Ok(())
        }
        Err(error) => Err(error).with_context(|| format!("failed to remove registry key {path}")),
    }
}

#[cfg(any(windows, test))]
fn clsid_key_path(root: &str) -> String {
    format!(r"{root}\CLSID\{SHELL_EXTENSION_CLSID}")
}

#[cfg(any(windows, test))]
fn inproc_server_key_path(root: &str) -> String {
    format!(r"{root}\CLSID\{SHELL_EXTENSION_CLSID}\InprocServer32")
}

#[cfg(any(windows, test))]
fn verb_key_path(root: &str, item_type: &str) -> String {
    format!(r"{root}\{item_type}\shell\{VERB_ID}")
}

#[cfg(any(windows, test))]
fn verb_command_key_path(root: &str, item_type: &str) -> String {
    format!(r"{root}\{item_type}\shell\{VERB_ID}\command")
}

#[cfg(any(windows, test))]
fn owned_registry_roots(root: &str) -> Vec<String> {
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

fn normalize_windows_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');

    let stripped = if let Some(unc) = trimmed
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| trimmed.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{unc}")
    } else if let Some(local) = trimmed.strip_prefix(r"\\?\") {
        local.to_string()
    } else {
        trimmed.to_string()
    };

    stripped.replace('/', r"\")
}

fn path_string(path: &Path) -> String {
    path.as_os_str().to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[cfg(windows)]
    use uuid::Uuid;
    #[cfg(windows)]
    use windows_registry::CURRENT_USER;

    use super::{
        CLASSES_ROOT, SHELL_EXTENSION_CLSID, SHELL_EXTENSION_DLL_NAME, clsid_key_path,
        dll_path_matches, inproc_server_key_path, owned_registry_roots, shell_extension_path,
        verb_command_key_path, verb_key_path,
    };
    #[cfg(windows)]
    use super::{
        is_shell_integration_registered_under, register_shell_integration_under,
        remove_registry_tree, unregister_shell_integration_under,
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

    #[cfg(windows)]
    struct TempRegistryRoot(String);

    #[cfg(windows)]
    impl Drop for TempRegistryRoot {
        fn drop(&mut self) {
            let _ = remove_registry_tree(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_registry_detects_mismatched_dll_path_as_disabled() {
        let root = TempRegistryRoot(format!(
            r"Software\NiuMaDev\ShellIntegrationTests\{}",
            Uuid::new_v4().simple()
        ));

        let exe_a = Path::new(r"C:\Demo\InstallA\NiuMaDev.exe");
        let dll_a = shell_extension_path(exe_a);
        let exe_b = Path::new(r"D:\Demo\InstallB\NiuMaDev.exe");

        // Seed a legacy v1 verb key to confirm v3 registration removes it.
        let legacy_key = format!(r"{}\Directory\shell\NiumaTermNewTab", root.0);

        CURRENT_USER.create(&legacy_key).unwrap();

        // Seed a stale `command` subkey to confirm registration removes it cleanly and restores
        // `ExplorerCommandHandler`.
        let stale_cmd = CURRENT_USER
            .create(verb_command_key_path(&root.0, r"Directory\Background"))
            .unwrap();

        stale_cmd
            .set_string("DelegateExecute", SHELL_EXTENSION_CLSID)
            .unwrap();

        assert!(!is_shell_integration_registered_under(&root.0, exe_a));

        register_shell_integration_under(&root.0, exe_a, &dll_a).unwrap();

        assert!(is_shell_integration_registered_under(&root.0, exe_a));
        assert!(!is_shell_integration_registered_under(&root.0, exe_b));
        assert!(CURRENT_USER.open(&legacy_key).is_err());
        assert!(
            CURRENT_USER
                .open(verb_command_key_path(&root.0, r"Directory\Background"))
                .is_err()
        );

        // Overwrite InprocServer32 with the legacy v1 DLL name and confirm detection treats it as disabled.
        let inproc = CURRENT_USER
            .create(inproc_server_key_path(&root.0))
            .unwrap();

        inproc
            .set_string("", r"C:\Demo\InstallA\NmtShellExtension.dll")
            .unwrap();

        assert!(!is_shell_integration_registered_under(&root.0, exe_a));

        unregister_shell_integration_under(&root.0).unwrap();

        assert!(!is_shell_integration_registered_under(&root.0, exe_a));
    }
}
