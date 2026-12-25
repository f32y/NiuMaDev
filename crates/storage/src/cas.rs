//! Shared content-addressed filesystem directory helper used by `BlobStore` and `HtmlRenderStore`.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use nmd_base::id::is_valid_sha256_hex;
use nmd_platform::fs::{AtomicWriteOptions, write_file_atomically};

use crate::error::StorageError;
use crate::utils::sha256_hex;

/// Content-addressed directory storing SHA-256 hex files with a fixed filename suffix.
pub(crate) struct ContentAddressedDir {
    dir: PathBuf,
    suffix: &'static str,
}

impl ContentAddressedDir {
    pub(crate) fn open(dir: impl AsRef<Path>, suffix: &'static str) -> Result<Self, StorageError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir, suffix })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn file_path_if_valid(&self, id: &str) -> Option<PathBuf> {
        is_valid_sha256_hex(id).then(|| self.join_id(id))
    }

    pub(crate) fn existing_file_path(&self, id: &str) -> Option<PathBuf> {
        let path = self.file_path_if_valid(id)?;
        fs::metadata(&path)
            .is_ok_and(|meta| meta.is_file())
            .then_some(path)
    }

    pub(crate) fn has(&self, id: &str) -> bool {
        self.existing_file_path(id).is_some()
    }

    /// Writes `bytes` atomically under its SHA-256 hex digest if absent.
    /// Returns `(id, existing_or_written_len, already_existed)`.
    pub(crate) fn put_bytes(&self, bytes: &[u8]) -> Result<(String, u64, bool), StorageError> {
        let id = sha256_hex(bytes);
        let path = self.join_id(&id);

        if let Ok(meta) = fs::metadata(&path)
            && meta.is_file()
        {
            return Ok((id, meta.len(), true));
        }

        fs::create_dir_all(&self.dir)?;
        write_file_atomically(&path, bytes, AtomicWriteOptions::default())?;

        Ok((id, bytes.len() as u64, false))
    }

    pub(crate) fn delete(&self, id: &str) -> bool {
        let Some(path) = self.file_path_if_valid(id) else {
            return false;
        };

        match fs::remove_file(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(_) => false,
        }
    }

    pub(crate) fn stats(&self) -> (usize, u64) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return (0, 0);
        };

        let mut count = 0usize;
        let mut total_bytes = 0u64;

        for entry in entries.flatten() {
            let file_name = entry.file_name();

            let Some(id) = file_name.to_str().and_then(|name| self.strip_id(name)) else {
                continue;
            };
            if !is_valid_sha256_hex(id) {
                continue;
            }

            if let Ok(meta) = entry.metadata()
                && meta.is_file()
            {
                total_bytes = total_bytes.saturating_add(meta.len());
                count += 1;
            }
        }

        (count, total_bytes)
    }

    pub(crate) fn prune_unreferenced_at(
        &self,
        is_referenced: impl Fn(&str) -> bool,
        min_age_ms: u64,
        current_ms: u64,
        created_at_ms: impl Fn(&str, &Path) -> u64,
        on_removed: impl Fn(&str),
    ) -> (usize, u64) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return (0, 0);
        };

        let cutoff = current_ms.saturating_sub(min_age_ms);
        let mut pruned_count = 0usize;
        let mut freed_bytes = 0u64;

        for entry in entries.flatten() {
            let file_name = entry.file_name();

            let Some(id) = file_name.to_str().and_then(|name| self.strip_id(name)) else {
                continue;
            };
            if !is_valid_sha256_hex(id) || is_referenced(id) {
                continue;
            }

            let file_path = entry.path();

            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if min_age_ms > 0 && created_at_ms(id, &file_path) > cutoff {
                continue;
            }

            if fs::remove_file(&file_path).is_ok() {
                on_removed(id);
                pruned_count += 1;
                freed_bytes = freed_bytes.saturating_add(meta.len());
            }
        }

        (pruned_count, freed_bytes)
    }

    fn join_id(&self, id: &str) -> PathBuf {
        if self.suffix.is_empty() {
            self.dir.join(id)
        } else {
            self.dir.join(format!("{id}{}", self.suffix))
        }
    }

    fn strip_id<'a>(&self, file_name: &'a str) -> Option<&'a str> {
        if self.suffix.is_empty() {
            Some(file_name)
        } else {
            file_name.strip_suffix(self.suffix)
        }
    }
}
