use std::collections::HashSet;
use std::fs;
use std::path::Path;

use nmd_base::id::HtmlRenderId;

use crate::cas::ContentAddressedDir;
use crate::error::StorageError;
use crate::utils::file_mtime_ms;

pub const HTML_RENDER_MAX_ASSEMBLED_BYTES: usize = 16 * 1024 * 1024;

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
    store: ContentAddressedDir,
}

impl HtmlRenderStore {
    pub fn open(renders_dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        Ok(Self {
            store: ContentAddressedDir::open(renders_dir, ".html")?,
        })
    }

    pub fn put(&self, html: &str) -> Result<HtmlRenderPutResult, StorageError> {
        let bytes = validate_html_bytes(html)?;
        let (render_id, byte_length, _) = self.store.put_bytes(bytes)?;

        Ok(HtmlRenderPutResult {
            render_id: HtmlRenderId::from(render_id),
            byte_length,
        })
    }

    pub fn has(&self, render_id: &HtmlRenderId) -> bool {
        self.store.has(render_id.as_str())
    }

    pub fn get(&self, render_id: &HtmlRenderId) -> Option<StoredHtmlRender> {
        let file_path = self.store.file_path_if_valid(render_id.as_str())?;
        let meta = fs::metadata(&file_path).ok()?;

        if !meta.is_file() || meta.len() > HTML_RENDER_MAX_ASSEMBLED_BYTES as u64 {
            return None;
        }

        let html = fs::read_to_string(&file_path).ok()?;

        Some(StoredHtmlRender {
            render_id: render_id.clone(),
            html,
            byte_length: meta.len(),
            created_at_ms: file_mtime_ms(&file_path).unwrap_or(0),
        })
    }

    pub fn delete(&self, render_id: &HtmlRenderId) -> bool {
        self.store.delete(render_id.as_str())
    }

    pub fn prune_unreferenced_at(
        &self,
        referenced_ids: &HashSet<HtmlRenderId>,
        min_age_ms: u64,
        current_ms: u64,
    ) -> HtmlRenderPruneResult {
        let (pruned_count, freed_bytes) = self.store.prune_unreferenced_at(
            |id| referenced_ids.contains(id),
            min_age_ms,
            current_ms,
            |_, file_path| file_mtime_ms(file_path).unwrap_or(0),
            |_| {},
        );

        HtmlRenderPruneResult {
            pruned_count,
            freed_bytes,
        }
    }
}
