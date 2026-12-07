//! Linux AppImage atomic replacement helper.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

use crate::self_update::{is_install_dir_writable, is_permission_denied};
use crate::zip_install::InstallError;

/// Returns the active AppImage path when running from an AppImage bundle.
pub fn current_appimage_path() -> Option<PathBuf> {
    env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

/// Atomically replaces the active AppImage and launches the updated binary.
pub fn install_and_relaunch(downloaded_path: &Path) -> Result<(), InstallError> {
    let Some(appimage_path) = current_appimage_path() else {
        let fallback_dir = env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("/usr/local/bin"));

        return Err(InstallError::NotWritable {
            install_dir: fallback_dir,
        });
    };

    let install_dir = appimage_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    if !is_install_dir_writable(&install_dir) {
        return Err(InstallError::NotWritable { install_dir });
    }

    let incoming = appimage_path.with_extension("AppImage.nmt-incoming");

    fs::copy(downloaded_path, &incoming).map_err(|err| {
        if is_permission_denied(&err) {
            InstallError::NotWritable {
                install_dir: install_dir.clone(),
            }
        } else {
            InstallError::Unpack(err.to_string())
        }
    })?;

    let mut perms = fs::metadata(&incoming)
        .map_err(|err| InstallError::Unpack(err.to_string()))?
        .permissions();

    perms.set_mode(0o755);

    fs::set_permissions(&incoming, perms).map_err(|err| InstallError::Unpack(err.to_string()))?;

    fs::rename(&incoming, &appimage_path).map_err(|err| {
        let _ = fs::remove_file(&incoming);

        if is_permission_denied(&err) {
            InstallError::NotWritable {
                install_dir: install_dir.clone(),
            }
        } else {
            InstallError::Unpack(err.to_string())
        }
    })?;

    Command::new(&appimage_path)
        .spawn()
        .map_err(|err| InstallError::Relaunch(err.to_string()))?;

    Ok(())
}
