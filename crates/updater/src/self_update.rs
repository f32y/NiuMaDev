//! Atomic in-place file replacement with rollback and startup backup cleanup.
//!
//! Windows forbids overwriting or deleting a running executable, while allowing it to be renamed
//! on the same NTFS volume. Incoming files are copied beside the target with `.nmd-incoming`,
//! existing files are renamed to `.nmd-previous`, and incoming files take their place. On any
//! failure, earlier swaps are rolled back in reverse order.

use std::error::Error;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::{fmt, fs, io, process};

use thiserror::Error;

pub const PREVIOUS_SUFFIX: &str = ".nmd-previous";
pub const INCOMING_SUFFIX: &str = ".nmd-incoming";
const LEGACY_PREVIOUS_SUFFIX: &str = ".nmt-previous";
const LEGACY_INCOMING_SUFFIX: &str = ".nmt-incoming";

#[derive(Debug)]
pub enum ReplaceFilesError {
    Copy {
        name: String,
        source: io::Error,
    },
    Replace {
        name: String,
        source: io::Error,
        rollback_errors: Vec<String>,
    },
}

impl ReplaceFilesError {
    pub fn is_permission_denied(&self) -> bool {
        match self {
            Self::Copy { source, .. } | Self::Replace { source, .. } => {
                is_permission_denied(source)
            }
        }
    }
}

impl fmt::Display for ReplaceFilesError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Copy { name, source } => write!(formatter, "copying {name} failed: {source}"),
            Self::Replace {
                name,
                source,
                rollback_errors,
            } => {
                write!(formatter, "replacing {name} failed: {source}")?;

                for error in rollback_errors {
                    write!(formatter, "; restoration failed: {error}")?;
                }

                Ok(())
            }
        }
    }
}

impl Error for ReplaceFilesError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Copy { source, .. } | Self::Replace { source, .. } => Some(source),
        }
    }
}

/// Errors produced while staging, replacing, or relaunching an in-place application update.
#[derive(Debug, Error)]
pub enum InstallError {
    #[error("installation directory is not writable: {}", install_dir.display())]
    NotWritable { install_dir: PathBuf },
    #[error("invalid update archive: {0}")]
    InvalidArchive(String),
    #[error("failed to unpack update archive: {0}")]
    Unpack(String),
    #[error("failed to install update: {0}")]
    Install(String),
    #[error("failed to replace installed files: {0}")]
    Replace(#[from] ReplaceFilesError),
    #[error("failed to relaunch updated application: {0}")]
    Relaunch(String),
}

impl InstallError {
    pub fn is_not_writable(&self) -> bool {
        matches!(self, Self::NotWritable { .. })
            || matches!(self, Self::Replace(err) if err.is_permission_denied())
    }
}

/// Reports whether an `io::Error` indicates missing write permissions on the install directory.
pub fn is_permission_denied(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }

    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5), ERROR_WRITE_PROTECT (19)
        matches!(error.raw_os_error(), Some(5 | 19))
    }

    #[cfg(not(windows))]
    {
        // EACCES (13), EROFS (30), EPERM (1)
        matches!(error.raw_os_error(), Some(1 | 13 | 30))
    }
}

/// Probes whether the current user can create and delete files inside `install_dir`.
pub fn is_install_dir_writable(install_dir: &Path) -> bool {
    if !install_dir.is_dir() {
        return false;
    }

    let probe_path = install_dir.join(format!(".nmd-write-probe-{}.tmp", process::id()));

    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(file) => {
            drop(file);

            let _ = fs::remove_file(&probe_path);

            true
        }
        Err(_) => false,
    }
}

/// Atomically replaces `names` in `install` from files staged in `staging`.
pub fn replace_files(
    staging: &Path,
    install: &Path,
    names: &[&str],
) -> Result<(), ReplaceFilesError> {
    copy_in(staging, install, names)?;

    swap(install, names)
}

fn copy_in(staging: &Path, install: &Path, names: &[&str]) -> Result<(), ReplaceFilesError> {
    for name in names {
        let incoming = install.join(format!("{name}{INCOMING_SUFFIX}"));

        if let Err(source) = fs::copy(staging.join(name), &incoming) {
            discard_incoming(install, names);

            return Err(ReplaceFilesError::Copy {
                name: (*name).to_string(),
                source,
            });
        }
    }

    Ok(())
}

fn swap(install: &Path, names: &[&str]) -> Result<(), ReplaceFilesError> {
    let mut done: Vec<(&str, bool)> = Vec::new();

    for name in names {
        match replace(install, name) {
            Ok(had_previous) => done.push((name, had_previous)),
            Err(mut failure) => {
                failure.rollback_errors.extend(undo(install, &done));

                if failure.rollback_errors.is_empty() {
                    discard_incoming(install, names);
                }

                return Err(ReplaceFilesError::Replace {
                    name: (*name).to_string(),
                    source: failure.source,
                    rollback_errors: failure.rollback_errors,
                });
            }
        }
    }

    Ok(())
}

struct SwapFailure {
    source: io::Error,
    rollback_errors: Vec<String>,
}

fn replace(install: &Path, name: &str) -> Result<bool, SwapFailure> {
    let target = install.join(name);
    let previous = install.join(format!("{name}{PREVIOUS_SUFFIX}"));
    let incoming = install.join(format!("{name}{INCOMING_SUFFIX}"));
    let had_previous = target.exists();

    if had_previous {
        if previous.exists() {
            let _ = fs::remove_file(&previous);
        }

        fs::rename(&target, &previous).map_err(|source| SwapFailure {
            source,
            rollback_errors: Vec::new(),
        })?;
    }

    match fs::rename(&incoming, &target) {
        Ok(()) => Ok(had_previous),
        Err(source) => {
            let mut rollback_errors = Vec::new();

            if had_previous && let Err(error) = fs::rename(&previous, &target) {
                rollback_errors.push(format!(
                    "{} to {}: {error}",
                    previous.display(),
                    target.display()
                ));
            }

            Err(SwapFailure {
                source,
                rollback_errors,
            })
        }
    }
}

fn undo(install: &Path, done: &[(&str, bool)]) -> Vec<String> {
    let mut errors = Vec::new();

    for (name, had_previous) in done.iter().rev() {
        let target = install.join(name);
        let incoming = install.join(format!("{name}{INCOMING_SUFFIX}"));

        if let Err(error) = fs::rename(&target, &incoming) {
            errors.push(format!(
                "{} to {}: {error}",
                target.display(),
                incoming.display()
            ));

            continue;
        }

        if *had_previous {
            let previous = install.join(format!("{name}{PREVIOUS_SUFFIX}"));

            if let Err(error) = fs::rename(&previous, &target) {
                errors.push(format!(
                    "{} to {}: {error}",
                    previous.display(),
                    target.display()
                ));
            }
        }
    }

    errors
}

fn discard_incoming(install: &Path, names: &[&str]) {
    for name in names {
        let _ = fs::remove_file(install.join(format!("{name}{INCOMING_SUFFIX}")));
    }
}

/// Removes `.nmd-previous` (and legacy `.nmt-previous`) backups once a replacement has settled cleanly.
pub fn discard_previous(install: &Path) {
    let Ok(entries) =
        fs::read_dir(install).and_then(|entries| entries.collect::<io::Result<Vec<_>>>())
    else {
        return;
    };

    // Preserve backups if incoming files remain from an incomplete restoration.
    if entries.iter().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();

        name.ends_with(INCOMING_SUFFIX) || name.ends_with(LEGACY_INCOMING_SUFFIX)
    }) {
        return;
    }

    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();

        let original = name
            .strip_suffix(PREVIOUS_SUFFIX)
            .or_else(|| name.strip_suffix(LEGACY_PREVIOUS_SUFFIX));

        if let Some(original) = original
            && install.join(original).is_file()
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Removes downloaded update packages, `.part` files, and staging folders under `updates_dir`.
pub fn cleanup_updates_dir(updates_dir: &Path) {
    let Ok(entries) = fs::read_dir(updates_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();

        if path.is_dir() {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::{
        INCOMING_SUFFIX, LEGACY_PREVIOUS_SUFFIX, PREVIOUS_SUFFIX, discard_previous,
        is_install_dir_writable, replace_files,
    };

    #[test]
    fn replaces_files_atomically_and_clears_previous_backups() {
        let staging = TempDir::new().unwrap();
        let install = TempDir::new().unwrap();

        fs::write(install.path().join("NiuMaDev.exe"), b"old-exe").unwrap();
        fs::write(staging.path().join("NiuMaDev.exe"), b"new-exe").unwrap();
        fs::write(staging.path().join("extra.dll"), b"new-dll").unwrap();

        replace_files(
            staging.path(),
            install.path(),
            &["NiuMaDev.exe", "extra.dll"],
        )
        .unwrap();

        assert_eq!(
            fs::read(install.path().join("NiuMaDev.exe")).unwrap(),
            b"new-exe"
        );
        assert_eq!(
            fs::read(install.path().join("extra.dll")).unwrap(),
            b"new-dll"
        );
        assert_eq!(
            fs::read(
                install
                    .path()
                    .join(format!("NiuMaDev.exe{PREVIOUS_SUFFIX}"))
            )
            .unwrap(),
            b"old-exe"
        );

        discard_previous(install.path());

        assert!(
            !install
                .path()
                .join(format!("NiuMaDev.exe{PREVIOUS_SUFFIX}"))
                .exists()
        );
    }

    #[test]
    fn rolls_back_earlier_files_when_copy_fails() {
        let staging = TempDir::new().unwrap();
        let install = TempDir::new().unwrap();

        fs::write(install.path().join("NiuMaDev.exe"), b"old-exe").unwrap();
        fs::write(staging.path().join("NiuMaDev.exe"), b"new-exe").unwrap();

        let err = replace_files(
            staging.path(),
            install.path(),
            &["NiuMaDev.exe", "missing.dll"],
        )
        .unwrap_err();

        assert!(err.to_string().contains("missing.dll"));
        assert_eq!(
            fs::read(install.path().join("NiuMaDev.exe")).unwrap(),
            b"old-exe"
        );
        assert!(
            !install
                .path()
                .join(format!("NiuMaDev.exe{INCOMING_SUFFIX}"))
                .exists()
        );
    }

    #[test]
    fn probes_temp_install_dir_as_writable() {
        let dir = TempDir::new().unwrap();

        assert!(is_install_dir_writable(dir.path()));
    }

    #[test]
    fn discard_previous_cleans_legacy_nmt_backups() {
        let install = TempDir::new().unwrap();

        fs::write(install.path().join("NiuMaDev.exe"), b"current-exe").unwrap();

        fs::write(
            install
                .path()
                .join(format!("NiuMaDev.exe{LEGACY_PREVIOUS_SUFFIX}")),
            b"legacy-exe",
        )
        .unwrap();

        discard_previous(install.path());

        assert!(
            !install
                .path()
                .join(format!("NiuMaDev.exe{LEGACY_PREVIOUS_SUFFIX}"))
                .exists()
        );
    }
}
