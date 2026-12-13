//! Windows File Explorer context-menu registration under `HKCU\Software\Classes`.

use std::env;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
use windows_registry::CURRENT_USER;

use crate::shell_integration::{
    CLASSES_ROOT, ITEM_TYPES, ShellIntegrationSpec, clsid_key_path, dll_path_matches,
    inproc_server_key_path, normalize_windows_path, owned_registry_roots, shell_extension_path,
    verb_command_key_path, verb_key_path,
};

pub(crate) fn register_shell_integration(spec: &ShellIntegrationSpec) -> Result<()> {
    let exe_path = env::current_exe().context("failed to resolve current executable path")?;
    let dll_path = shell_extension_path(spec, &exe_path);

    if !dll_path.is_file() {
        bail!("{} not found at {}", spec.dll_name, dll_path.display());
    }

    register_shell_integration_under(spec, CLASSES_ROOT, &exe_path, &dll_path)
}

pub(crate) fn unregister_shell_integration(spec: &ShellIntegrationSpec) -> Result<()> {
    unregister_shell_integration_under(spec, CLASSES_ROOT)
}

pub(crate) fn is_shell_integration_registered(spec: &ShellIntegrationSpec) -> bool {
    let Ok(exe_path) = env::current_exe() else {
        return false;
    };

    is_shell_integration_registered_under(spec, CLASSES_ROOT, &exe_path)
}

fn is_shell_integration_registered_under(
    spec: &ShellIntegrationSpec,
    root: &str,
    exe_path: &Path,
) -> bool {
    let expected_dll = shell_extension_path(spec, exe_path);

    let Ok(inproc_key) = CURRENT_USER.open(inproc_server_key_path(spec, root)) else {
        return false;
    };

    let Ok(registered_dll) = inproc_key.get_string("") else {
        return false;
    };

    if !dll_path_matches(&registered_dll, &expected_dll) {
        return false;
    }

    ITEM_TYPES.iter().all(|item_type| {
        let verb_path = verb_key_path(spec, root, item_type);

        if CURRENT_USER
            .open(verb_command_key_path(spec, root, item_type))
            .is_ok()
        {
            return false;
        }

        CURRENT_USER
            .open(&verb_path)
            .and_then(|key| key.get_string("ExplorerCommandHandler"))
            .is_ok_and(|handler| handler.trim().eq_ignore_ascii_case(spec.clsid))
    })
}

fn register_shell_integration_under(
    spec: &ShellIntegrationSpec,
    root: &str,
    exe_path: &Path,
    dll_path: &Path,
) -> Result<()> {
    let exe_str = normalize_windows_path(&exe_path.to_string_lossy());
    let dll_str = normalize_windows_path(&dll_path.to_string_lossy());
    let icon = format!("{exe_str},0");

    for suffix in spec.legacy_suffixes {
        remove_registry_tree(&format!(r"{root}\{suffix}"))?;
    }

    let clsid_key = CURRENT_USER
        .create(clsid_key_path(spec, root))
        .context("failed to create shell extension CLSID registry key")?;

    clsid_key
        .set_string("", spec.verb_title)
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
        let key_path = verb_key_path(spec, root, item_type);

        // Recreate the verb key cleanly so any earlier `command` subkey or extra values are removed
        // and the entry stays in the ExplorerCommandHandler group alongside Open in Terminal.
        remove_registry_tree(&key_path)?;

        let key = CURRENT_USER
            .create(&key_path)
            .with_context(|| format!("failed to create context menu key {key_path}"))?;

        key.set_string("MUIVerb", spec.verb_title)
            .with_context(|| format!("failed to set MUIVerb on {key_path}"))?;

        key.set_string("Icon", &icon)
            .with_context(|| format!("failed to set Icon on {key_path}"))?;

        key.set_string("ExplorerCommandHandler", spec.clsid)
            .with_context(|| format!("failed to set ExplorerCommandHandler on {key_path}"))?;
    }

    Ok(())
}

fn unregister_shell_integration_under(spec: &ShellIntegrationSpec, root: &str) -> Result<()> {
    for path in owned_registry_roots(spec, root) {
        remove_registry_tree(&path)?;
    }

    Ok(())
}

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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use uuid::Uuid;
    use windows_registry::CURRENT_USER;

    use super::{
        is_shell_integration_registered_under, register_shell_integration_under,
        remove_registry_tree, unregister_shell_integration_under,
    };
    use crate::shell_integration::{
        ShellIntegrationSpec, inproc_server_key_path, shell_extension_path, verb_command_key_path,
    };

    const TEST_SPEC: ShellIntegrationSpec = ShellIntegrationSpec {
        dll_name: "DemoShellExt.dll",
        clsid: "{f1d94feb-1aa5-4b27-9440-c3bc16247c61}",
        verb_id: "DemoAppOpen",
        verb_title: "Open in DemoApp",
        legacy_suffixes: &[r"Directory\shell\LegacyNewTab"],
    };

    struct TempRegistryRoot(String);

    impl Drop for TempRegistryRoot {
        fn drop(&mut self) {
            let _ = remove_registry_tree(&self.0);
        }
    }

    #[test]
    fn windows_registry_detects_mismatched_dll_path_as_disabled() {
        let root = TempRegistryRoot(format!(
            r"Software\NmdPlatformTests\ShellIntegration\{}",
            Uuid::new_v4().simple()
        ));

        let exe_a = Path::new(r"C:\Demo\InstallA\Demo.exe");
        let dll_a = shell_extension_path(&TEST_SPEC, exe_a);
        let exe_b = Path::new(r"D:\Demo\InstallB\Demo.exe");

        let legacy_key = format!(r"{}\Directory\shell\LegacyNewTab", root.0);

        CURRENT_USER.create(&legacy_key).unwrap();

        let stale_cmd = CURRENT_USER
            .create(verb_command_key_path(
                &TEST_SPEC,
                &root.0,
                r"Directory\Background",
            ))
            .unwrap();

        stale_cmd
            .set_string("DelegateExecute", TEST_SPEC.clsid)
            .unwrap();

        assert!(!is_shell_integration_registered_under(
            &TEST_SPEC, &root.0, exe_a
        ));

        register_shell_integration_under(&TEST_SPEC, &root.0, exe_a, &dll_a).unwrap();

        assert!(is_shell_integration_registered_under(
            &TEST_SPEC, &root.0, exe_a
        ));
        assert!(!is_shell_integration_registered_under(
            &TEST_SPEC, &root.0, exe_b
        ));
        assert!(CURRENT_USER.open(&legacy_key).is_err());
        assert!(
            CURRENT_USER
                .open(verb_command_key_path(
                    &TEST_SPEC,
                    &root.0,
                    r"Directory\Background",
                ))
                .is_err()
        );

        let inproc = CURRENT_USER
            .create(inproc_server_key_path(&TEST_SPEC, &root.0))
            .unwrap();

        inproc
            .set_string("", r"C:\Demo\InstallA\OtherShellExt.dll")
            .unwrap();

        assert!(!is_shell_integration_registered_under(
            &TEST_SPEC, &root.0, exe_a
        ));

        unregister_shell_integration_under(&TEST_SPEC, &root.0).unwrap();

        assert!(!is_shell_integration_registered_under(
            &TEST_SPEC, &root.0, exe_a
        ));
    }
}
