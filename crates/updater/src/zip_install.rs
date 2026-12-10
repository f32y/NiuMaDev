//! Safe zip archive extraction and in-place Windows package installation.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;
use zip::ZipArchive;

use crate::self_update::{
    ReplaceFilesError, is_install_dir_writable, is_permission_denied, replace_files,
};
#[cfg(windows)]
use crate::windows::file_version::version_string;

/// Main desktop executable required inside every Windows zip update archive.
pub const WINDOWS_EXECUTABLE_NAME: &str = "NiuMaDev.exe";

/// Optional Explorer context-menu shell extension DLL shipped beside the executable.
pub const WINDOWS_SHELL_EXTENSION_NAME: &str = "NmdShellExt.dll";

/// Upper bound on total unpacked bytes to block zip bombs.
pub const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum number of file entries permitted inside a release zip archive.
pub const MAX_ARCHIVE_FILES: usize = 128;

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("installation directory is not writable: {}", install_dir.display())]
    NotWritable { install_dir: PathBuf },
    #[error("invalid update archive: {0}")]
    InvalidArchive(String),
    #[error("failed to unpack update archive: {0}")]
    Unpack(String),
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

/// Safely unpacks a Windows release zip into `staging_dir` and returns the extracted file names.
///
/// Supports either flat archive files (`NiuMaDev.exe`) or files nested under a single top-level
/// directory (`NiuMaDev-3.0.1-windows-x86_64/NiuMaDev.exe`). Rejects path traversal, symlinks,
/// nested subdirectories, duplicate names, archives missing `NiuMaDev.exe`, and oversized output.
pub fn unpack_zip_safely(zip_path: &Path, staging_dir: &Path) -> Result<Vec<String>, InstallError> {
    let file = File::open(zip_path).map_err(|err| InstallError::Unpack(err.to_string()))?;

    let mut archive =
        ZipArchive::new(file).map_err(|err| InstallError::InvalidArchive(err.to_string()))?;

    let raw_file_paths = collect_and_validate_entries(&mut archive)?;
    let strip_prefix = detect_single_top_dir(&raw_file_paths);

    if staging_dir.exists() {
        let _ = fs::remove_dir_all(staging_dir);
    }

    fs::create_dir_all(staging_dir).map_err(|err| InstallError::Unpack(err.to_string()))?;

    let mut extracted_names = Vec::new();
    let mut seen_lower = HashSet::new();
    let mut total_written: u64 = 0;

    for (index, normalized_path) in raw_file_paths {
        let relative = match &strip_prefix {
            Some(prefix) => normalized_path
                .strip_prefix(prefix)
                .ok_or_else(|| InstallError::InvalidArchive("inconsistent archive root".into()))?,
            None => normalized_path.as_str(),
        };

        if relative.is_empty() || relative.contains('/') {
            return Err(InstallError::InvalidArchive(format!(
                "unsupported nested archive entry '{normalized_path}'"
            )));
        }

        validate_single_filename(relative)?;

        let lower = relative.to_ascii_lowercase();

        if !seen_lower.insert(lower) {
            return Err(InstallError::InvalidArchive(format!(
                "duplicate file '{relative}' in archive"
            )));
        }

        let mut entry = archive
            .by_index(index)
            .map_err(|err| InstallError::Unpack(err.to_string()))?;

        let dest = staging_dir.join(relative);

        let mut out = File::create(&dest).map_err(|err| InstallError::Unpack(err.to_string()))?;

        let copied = copy_bounded(&mut entry, &mut out, &mut total_written)?;

        if relative.eq_ignore_ascii_case(WINDOWS_EXECUTABLE_NAME) && copied == 0 {
            return Err(InstallError::InvalidArchive(format!(
                "{WINDOWS_EXECUTABLE_NAME} in archive is empty"
            )));
        }

        extracted_names.push(relative.to_string());
    }

    let has_exe = extracted_names
        .iter()
        .any(|name| name.eq_ignore_ascii_case(WINDOWS_EXECUTABLE_NAME));

    if !has_exe {
        let _ = fs::remove_dir_all(staging_dir);

        return Err(InstallError::InvalidArchive(format!(
            "archive does not contain {WINDOWS_EXECUTABLE_NAME}"
        )));
    }

    Ok(extracted_names)
}

/// Unpacks `zip_path` into `staging_dir` and atomically swaps extracted files into `install_dir`.
pub fn install_zip_package(
    zip_path: &Path,
    staging_dir: &Path,
    install_dir: &Path,
) -> Result<Vec<String>, InstallError> {
    if !is_install_dir_writable(install_dir) {
        return Err(InstallError::NotWritable {
            install_dir: install_dir.to_path_buf(),
        });
    }

    let names = unpack_zip_safely(zip_path, staging_dir)?;
    let selected = select_files_to_replace(staging_dir, install_dir, &names);
    let name_refs: Vec<&str> = selected.iter().map(String::as_str).collect();

    if let Err(err) = replace_files(staging_dir, install_dir, &name_refs) {
        if err.is_permission_denied() {
            return Err(InstallError::NotWritable {
                install_dir: install_dir.to_path_buf(),
            });
        }

        return Err(InstallError::Replace(err));
    }

    let _ = fs::remove_dir_all(staging_dir);

    Ok(selected)
}

/// Filters unpacked archive files before replacement.
///
/// Explorer keeps `NmdShellExt.dll` mapped while active, so an update skips replacing it when
/// both the staged and installed copies share the same `InternalVersion` resource string.
fn select_files_to_replace(
    staging_dir: &Path,
    install_dir: &Path,
    names: &[String],
) -> Vec<String> {
    #[cfg(not(windows))]
    {
        let _ = (staging_dir, install_dir);

        names.to_vec()
    }

    #[cfg(windows)]
    {
        names
            .iter()
            .filter(|name| {
                if !name.eq_ignore_ascii_case(WINDOWS_SHELL_EXTENSION_NAME) {
                    return true;
                }

                let installed_path = install_dir.join(name);

                if !installed_path.is_file() {
                    return true;
                }

                let staged_ver = version_string(&staging_dir.join(name), "InternalVersion");
                let installed_ver = version_string(&installed_path, "InternalVersion");

                should_replace_shell_extension(staged_ver.as_deref(), installed_ver.as_deref())
            })
            .cloned()
            .collect()
    }
}

#[cfg(any(windows, test))]
fn should_replace_shell_extension(
    staged_version: Option<&str>,
    installed_version: Option<&str>,
) -> bool {
    match (staged_version, installed_version) {
        (Some(staged), Some(installed)) => staged != installed,
        _ => true,
    }
}

/// Removes downloaded zip packages, `.part` files, and staging folders under `updates_dir`.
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

fn collect_and_validate_entries(
    archive: &mut ZipArchive<File>,
) -> Result<Vec<(usize, String)>, InstallError> {
    let mut files = Vec::new();

    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|err| InstallError::InvalidArchive(err.to_string()))?;

        let raw_name = entry
            .name()
            .map_err(|err| InstallError::InvalidArchive(err.to_string()))?;

        if let Some(mode) = entry.unix_mode() {
            // S_IFMT = 0o170000, S_IFLNK = 0o120000
            if (mode & 0o170000) == 0o120000 {
                return Err(InstallError::InvalidArchive(format!(
                    "symlink entry '{raw_name}' is not allowed"
                )));
            }
        }

        if raw_name.contains('\0') || raw_name.contains(':') {
            return Err(InstallError::InvalidArchive(format!(
                "unsafe archive path '{raw_name}'"
            )));
        }

        let normalized = raw_name.replace('\\', "/");

        if normalized.starts_with('/') {
            return Err(InstallError::InvalidArchive(format!(
                "absolute archive path '{raw_name}'"
            )));
        }

        for segment in normalized.split('/') {
            if segment == ".." || segment == "." {
                return Err(InstallError::InvalidArchive(format!(
                    "path traversal entry '{raw_name}'"
                )));
            }
        }

        if entry.is_dir() || normalized.ends_with('/') {
            continue;
        }

        if files.len() >= MAX_ARCHIVE_FILES {
            return Err(InstallError::InvalidArchive(
                "archive contains too many files".to_string(),
            ));
        }

        files.push((index, normalized));
    }

    Ok(files)
}

fn detect_single_top_dir(entries: &[(usize, String)]) -> Option<String> {
    let first = entries.first()?;
    let (prefix, _) = first.1.split_once('/')?;

    if prefix.is_empty() {
        return None;
    }

    let expected_prefix = format!("{prefix}/");

    if entries
        .iter()
        .all(|(_, path)| path.starts_with(&expected_prefix))
    {
        Some(expected_prefix)
    } else {
        None
    }
}

fn validate_single_filename(name: &str) -> Result<(), InstallError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
    {
        return Err(InstallError::InvalidArchive(format!(
            "invalid archive filename '{name}'"
        )));
    }

    Ok(())
}

fn copy_bounded(
    reader: &mut impl Read,
    writer: &mut impl Write,
    total_written: &mut u64,
) -> Result<u64, InstallError> {
    let mut buf = [0u8; 64 * 1024];
    let mut file_bytes: u64 = 0;

    loop {
        let count = reader
            .read(&mut buf)
            .map_err(|err| InstallError::Unpack(err.to_string()))?;

        if count == 0 {
            break;
        }

        let chunk_len = count as u64;

        *total_written = total_written.saturating_add(chunk_len);

        if *total_written > MAX_UNPACKED_BYTES {
            return Err(InstallError::InvalidArchive(
                "unpacked archive exceeds size limit".to_string(),
            ));
        }

        writer.write_all(&buf[..count]).map_err(|err| {
            if is_permission_denied(&err) {
                InstallError::Unpack(format!("permission denied while unpacking: {err}"))
            } else {
                InstallError::Unpack(err.to_string())
            }
        })?;

        file_bytes = file_bytes.saturating_add(chunk_len);
    }

    writer
        .flush()
        .map_err(|err| InstallError::Unpack(err.to_string()))?;

    Ok(file_bytes)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::Path;

    use tempfile::TempDir;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::{
        InstallError, WINDOWS_EXECUTABLE_NAME, install_zip_package, should_replace_shell_extension,
        unpack_zip_safely,
    };

    fn write_test_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();

        let mut writer = ZipWriter::new(file);

        let options = SimpleFileOptions::default();

        for (name, bytes) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }

        writer.finish().unwrap();
    }

    #[test]
    fn unpacks_flat_and_single_folder_zips_and_swaps_install_dir() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("release.zip");
        let staging = dir.path().join("staging");
        let install = dir.path().join("install");

        fs::create_dir_all(&install).unwrap();
        fs::write(install.join(WINDOWS_EXECUTABLE_NAME), b"v1").unwrap();

        write_test_zip(
            &zip_path,
            &[
                ("NiuMaDev-3.0.1/NiuMaDev.exe", b"v2-binary"),
                ("NiuMaDev-3.0.1/LICENSE.txt", b"MIT"),
            ],
        );

        let installed = install_zip_package(&zip_path, &staging, &install).unwrap();

        assert_eq!(installed, vec!["NiuMaDev.exe", "LICENSE.txt"]);
        assert_eq!(
            fs::read(install.join(WINDOWS_EXECUTABLE_NAME)).unwrap(),
            b"v2-binary"
        );
        assert_eq!(fs::read(install.join("LICENSE.txt")).unwrap(), b"MIT");
    }

    #[test]
    fn rejects_path_traversal_and_missing_executable() {
        let dir = TempDir::new().unwrap();
        let traversal_zip = dir.path().join("evil.zip");
        let missing_exe_zip = dir.path().join("missing.zip");
        let staging = dir.path().join("staging");

        write_test_zip(&traversal_zip, &[("../NiuMaDev.exe", b"evil")]);

        let err = unpack_zip_safely(&traversal_zip, &staging).unwrap_err();

        assert!(matches!(err, InstallError::InvalidArchive(_)));

        write_test_zip(&missing_exe_zip, &[("README.txt", b"hello")]);

        let err = unpack_zip_safely(&missing_exe_zip, &staging).unwrap_err();

        assert!(matches!(err, InstallError::InvalidArchive(_)));
    }

    #[test]
    fn reports_not_writable_when_install_dir_cannot_be_written() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("release.zip");
        let staging = dir.path().join("staging");
        let missing_install = dir.path().join("nonexistent-readonly");

        write_test_zip(&zip_path, &[(WINDOWS_EXECUTABLE_NAME, b"v2-binary")]);

        let err = install_zip_package(&zip_path, &staging, &missing_install).unwrap_err();

        assert!(err.is_not_writable());
        assert!(matches!(err, InstallError::NotWritable { .. }));
    }

    #[test]
    fn skips_shell_extension_replacement_only_when_internal_versions_match() {
        assert!(!should_replace_shell_extension(
            Some("a1b2c3d"),
            Some("a1b2c3d")
        ));
        assert!(should_replace_shell_extension(
            Some("a1b2c3d"),
            Some("d4e5f60")
        ));
        assert!(should_replace_shell_extension(Some("a1b2c3d"), None));
        assert!(should_replace_shell_extension(None, Some("a1b2c3d")));
        assert!(should_replace_shell_extension(None, None));
    }
}
