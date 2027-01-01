//! Cross-platform atomic file replacement and executable permission checks.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{env, process};

static ATOMIC_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options controlling atomic temporary-file write and rename behavior.
#[derive(Clone, Copy, Debug, Default)]
pub struct AtomicWriteOptions {
    /// Creates missing parent directories before creating the temporary file.
    pub create_parents: bool,
    /// On Unix, creates the temporary file with mode `0o600` (no post-write chmod TOCTOU window).
    pub mode_0600: bool,
    /// Calls `File::sync_all()` before closing and renaming into place.
    pub sync_all: bool,
    /// If `fs::rename` fails (e.g. target already exists on Windows), removes the target and
    /// retries the rename once.
    pub retry_remove_on_rename_err: bool,
}

/// Atomically writes `bytes` to `path` via a unique sibling temporary file and rename, cleaning up
/// the temporary file on any error.
pub fn write_file_atomically(
    path: &Path,
    bytes: &[u8],
    options: AtomicWriteOptions,
) -> io::Result<()> {
    if options.create_parents
        && let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let counter = ATOMIC_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut temp_name = path.as_os_str().to_os_string();
    temp_name.push(format!(".tmp.{}.{}", process::id(), counter));
    let temp_path = PathBuf::from(temp_name);
    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);

    #[cfg(unix)]
    if options.mode_0600 {
        use std::os::unix::fs::OpenOptionsExt;

        open_opts.mode(0o600);
    }

    let write_res = open_opts.open(&temp_path).and_then(|mut file| {
        file.write_all(bytes)?;
        if options.sync_all {
            file.sync_all()?;
        }
        Ok(())
    });

    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    if let Err(error) = fs::rename(&temp_path, path) {
        if options.retry_remove_on_rename_err {
            let _ = fs::remove_file(path);

            if let Err(retry_error) = fs::rename(&temp_path, path) {
                let _ = fs::remove_file(&temp_path);
                return Err(if retry_error.kind() == io::ErrorKind::NotFound {
                    error
                } else {
                    retry_error
                });
            }

            return Ok(());
        }

        let _ = fs::remove_file(&temp_path);

        return Err(error);
    }

    Ok(())
}

/// Returns whether `path` is a regular file (requiring any execute bit `0o111` on Unix).
#[cfg(not(target_arch = "wasm32"))]
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Opens a regular, non-empty file at `canonical_path` without following symlinks, verifying
/// single-link (`nlink == 1`) and post-open inode identity on Unix to defeat symlink swaps.
pub fn open_regular_file_no_follow(canonical_path: &Path) -> io::Result<(fs::File, fs::Metadata)> {
    open_regular_file_no_follow_inner(canonical_path, false)
}

/// Opens a regular file (including 0-byte files) at `canonical_path` without following symlinks,
/// verifying single-link (`nlink == 1`) and post-open inode identity on Unix.
pub fn open_regular_file_no_follow_allow_empty(
    canonical_path: &Path,
) -> io::Result<(fs::File, fs::Metadata)> {
    open_regular_file_no_follow_inner(canonical_path, true)
}

fn open_regular_file_no_follow_inner(
    canonical_path: &Path,
    allow_empty: bool,
) -> io::Result<(fs::File, fs::Metadata)> {
    let mut open_opts = OpenOptions::new();
    open_opts.read(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        open_opts.custom_flags(libc::O_NOFOLLOW);
    }

    let file = open_opts.open(canonical_path)?;
    let opened_meta = file.metadata()?;

    if !opened_meta.is_file() || (!allow_empty && opened_meta.len() == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            if allow_empty {
                "path is not a regular file"
            } else {
                "path is not a non-empty regular file"
            },
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        // Reject hard links (`nlink != 1`) and verify post-open identity to defeat symlink swaps.
        if opened_meta.nlink() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "hard-linked file rejected",
            ));
        }

        let current_meta = fs::symlink_metadata(canonical_path)?;

        if current_meta.file_type().is_symlink()
            || current_meta.dev() != opened_meta.dev()
            || current_meta.ino() != opened_meta.ino()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "file identity changed during open",
            ));
        }
    }

    Ok((file, opened_meta))
}

/// Moves a file or directory into the user's platform Trash directory using a collision-safe name.
pub fn move_to_trash(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let _ = meta;

    let trash_dir = resolve_trash_dir()?;
    fs::create_dir_all(&trash_dir)?;

    let base_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("deleted-item");

    let mut candidate = trash_dir.join(base_name);

    if candidate.exists() {
        let counter = ATOMIC_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let stamp = format!("{}.{}.{}", process::id(), counter, base_name);
        candidate = trash_dir.join(stamp);
    }

    fs::rename(path, &candidate)
}

fn resolve_trash_dir() -> io::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = env::var_os("HOME").ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "HOME environment variable missing")
        })?;

        Ok(PathBuf::from(home).join(".Trash"))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|val| !val.is_empty()) {
            return Ok(PathBuf::from(xdg).join("Trash").join("files"));
        }

        let home = env::var_os("HOME").ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "HOME environment variable missing")
        })?;

        Ok(PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("Trash")
            .join("files"))
    }

    #[cfg(windows)]
    {
        let base = env::var_os("LOCALAPPDATA")
            .filter(|val| !val.is_empty())
            .or_else(|| env::var_os("USERPROFILE").filter(|val| !val.is_empty()))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "LOCALAPPDATA environment variable missing",
                )
            })?;

        Ok(PathBuf::from(base).join("NiuMaDev").join("Trash"))
    }
}

/// Marks `path` executable (`0o755`) on Unix; no-op on non-Unix targets.
pub fn set_executable_permissions(_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let mut perms = fs::metadata(_path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(_path, perms)?;
    }

    Ok(())
}

/// Creates a file symbolic link at `link` pointing to `original`.
pub fn create_symlink_file(original: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        symlink(original, link)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::symlink_file;

        symlink_file(original, link)
    }
}
