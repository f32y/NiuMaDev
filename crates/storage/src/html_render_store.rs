use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, process};

use nmd_protocol::id::{HtmlRenderId, is_valid_sha256_hex};
use sha2::{Digest, Sha256};

use crate::error::StorageError;

pub const HTML_RENDER_MAX_ASSEMBLED_BYTES: usize = 16 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredHtmlRender {
    pub render_id: HtmlRenderId,
    pub html: String,
    pub byte_length: u64,
    pub created_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HtmlRenderPruneResult {
    pub pruned_count: usize,
    pub freed_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlRenderPutResult {
    pub render_id: HtmlRenderId,
    pub byte_length: u64,
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn file_mtime_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn validate_html_bytes(html: &str) -> Result<&[u8], StorageError> {
    let bytes = html.as_bytes();

    if bytes.is_empty() {
        return Err(StorageError::InvalidInput(
            "HTML render payload cannot be empty".to_string(),
        ));
    }

    if bytes.len() > HTML_RENDER_MAX_ASSEMBLED_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "HTML render exceeds the {} MiB size limit",
            HTML_RENDER_MAX_ASSEMBLED_BYTES / (1024 * 1024)
        )));
    }

    Ok(bytes)
}

/// Content-addressed HTML document store rooted in `<dataDir>/html-renders/`.
pub struct HtmlRenderStore {
    renders_dir: PathBuf,
}

impl HtmlRenderStore {
    pub fn open(renders_dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let renders_dir = renders_dir.as_ref().to_path_buf();

        fs::create_dir_all(&renders_dir)?;

        Ok(Self { renders_dir })
    }

    pub fn renders_dir(&self) -> &Path {
        &self.renders_dir
    }

    pub fn put(&self, html: &str) -> Result<HtmlRenderPutResult, StorageError> {
        let bytes = validate_html_bytes(html)?;
        let render_id = sha256_hex(bytes);
        let file_path = self.renders_dir.join(format!("{render_id}.html"));

        if let Ok(meta) = fs::metadata(&file_path)
            && meta.is_file()
        {
            return Ok(HtmlRenderPutResult {
                render_id: HtmlRenderId::from(render_id),
                byte_length: meta.len(),
            });
        }

        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);

        let mut temp_name = file_path.as_os_str().to_os_string();

        temp_name.push(format!(".tmp-{}-{seq}", process::id()));

        let temp_path = PathBuf::from(temp_name);

        if let Err(error) = fs::write(&temp_path, bytes) {
            let _ = fs::remove_file(&temp_path);

            return Err(StorageError::Io(error));
        }

        if let Err(error) = fs::rename(&temp_path, &file_path) {
            let _ = fs::remove_file(&temp_path);

            return Err(StorageError::Io(error));
        }

        Ok(HtmlRenderPutResult {
            render_id: HtmlRenderId::from(render_id),
            byte_length: bytes.len() as u64,
        })
    }

    pub fn has(&self, render_id: &HtmlRenderId) -> bool {
        is_valid_sha256_hex(render_id.as_str())
            && fs::metadata(
                self.renders_dir
                    .join(format!("{}.html", render_id.as_str())),
            )
            .is_ok_and(|meta| meta.is_file())
    }

    pub fn get(&self, render_id: &HtmlRenderId) -> Option<StoredHtmlRender> {
        if !is_valid_sha256_hex(render_id.as_str()) {
            return None;
        }

        let file_path = self
            .renders_dir
            .join(format!("{}.html", render_id.as_str()));

        let meta = fs::metadata(&file_path).ok()?;

        if !meta.is_file() || meta.len() > HTML_RENDER_MAX_ASSEMBLED_BYTES as u64 {
            return None;
        }

        let html = fs::read_to_string(&file_path).ok()?;

        Some(StoredHtmlRender {
            render_id: render_id.clone(),
            html,
            byte_length: meta.len(),
            created_at_ms: file_mtime_ms(&file_path),
        })
    }

    pub fn delete(&self, render_id: &HtmlRenderId) -> bool {
        if !is_valid_sha256_hex(render_id.as_str()) {
            return false;
        }

        let file_path = self
            .renders_dir
            .join(format!("{}.html", render_id.as_str()));

        fs::remove_file(file_path).is_ok()
    }

    pub fn prune_unreferenced(
        &self,
        referenced_ids: &HashSet<HtmlRenderId>,
        min_age_ms: u64,
    ) -> HtmlRenderPruneResult {
        self.prune_unreferenced_at(referenced_ids, min_age_ms, now_ms())
    }

    pub fn prune_unreferenced_at(
        &self,
        referenced_ids: &HashSet<HtmlRenderId>,
        min_age_ms: u64,
        current_ms: u64,
    ) -> HtmlRenderPruneResult {
        let Ok(entries) = fs::read_dir(&self.renders_dir) else {
            return HtmlRenderPruneResult {
                pruned_count: 0,
                freed_bytes: 0,
            };
        };

        let cutoff = current_ms.saturating_sub(min_age_ms);

        let mut pruned_count = 0usize;
        let mut freed_bytes = 0u64;

        for entry in entries.flatten() {
            let file_name = entry.file_name();

            let Some(name) = file_name.to_str() else {
                continue;
            };

            let Some(render_id) = name.strip_suffix(".html") else {
                continue;
            };

            if !is_valid_sha256_hex(render_id) || referenced_ids.contains(render_id) {
                continue;
            }

            let file_path = entry.path();

            let Ok(meta) = entry.metadata() else {
                continue;
            };

            if !meta.is_file() {
                continue;
            }

            if min_age_ms > 0 && file_mtime_ms(&file_path) > cutoff {
                continue;
            }

            if fs::remove_file(&file_path).is_ok() {
                pruned_count += 1;
                freed_bytes = freed_bytes.saturating_add(meta.len());
            }
        }

        HtmlRenderPruneResult {
            pruned_count,
            freed_bytes,
        }
    }
}
