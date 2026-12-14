//! Cross-platform atomic file replacement and executable permission checks.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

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

/// Returns whether `path` is a regular file with any Unix execute bit set (`0o111`).
#[cfg(not(any(windows, target_arch = "wasm32")))]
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
