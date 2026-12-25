use std::fs;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nmd_agent_core::agent_client::InlineImageSource;
use nmd_protocol::chat::BlobRef;
use nmd_storage::blob_store::{
    BlobStore, MAX_IMAGE_BLOB_BYTES, is_supported_image_media_type, normalize_image_media_type,
    sniff_image_media_type,
};

use super::paths::file_uri_to_local_path;

/// Maximum number of images imported per external session to bound disk usage.
pub const MAX_IMPORTED_IMAGES_PER_SESSION: usize = 64;

/// Bounded image importer backed by `BlobStore`.
pub struct ExternalImageImporter<'a> {
    blobs: &'a BlobStore,
    imported_count: usize,
}

impl<'a> ExternalImageImporter<'a> {
    pub fn new(blobs: &'a BlobStore) -> Self {
        Self {
            blobs,
            imported_count: 0,
        }
    }

    pub fn import_source(&mut self, source: &InlineImageSource) -> Option<BlobRef> {
        match source {
            InlineImageSource::Base64 {
                media_type,
                base64_data,
            } => self.import_base64(base64_data, media_type.as_deref()),
            InlineImageSource::LocalFile { path } => self.import_local_path_or_uri(path),
        }
    }

    pub fn import_base64(
        &mut self,
        encoded: &str,
        declared_media_type: Option<&str>,
    ) -> Option<BlobRef> {
        if self.imported_count >= MAX_IMPORTED_IMAGES_PER_SESSION {
            return None;
        }

        let compact: String = encoded.chars().filter(|ch| !ch.is_whitespace()).collect();

        if compact.is_empty() || compact.len() > MAX_IMAGE_BLOB_BYTES * 2 {
            return None;
        }

        let bytes = STANDARD.decode(compact.as_bytes()).ok()?;
        self.store_bytes(&bytes, declared_media_type)
    }

    pub fn import_data_url(&mut self, raw: &str) -> Option<BlobRef> {
        let rest = raw.trim().strip_prefix("data:")?;
        let (meta, payload) = rest.split_once(',')?;

        if !meta.to_ascii_lowercase().contains(";base64") {
            return None;
        }

        let declared = meta.split(';').next().map(str::trim);
        self.import_base64(payload, declared)
    }

    pub fn import_local_path_or_uri(&mut self, raw: &str) -> Option<BlobRef> {
        if self.imported_count >= MAX_IMPORTED_IMAGES_PER_SESSION {
            return None;
        }

        let trimmed = raw.trim();

        if trimmed.starts_with("data:") {
            return self.import_data_url(trimmed);
        }

        let local_path = if trimmed.starts_with("file://") {
            file_uri_to_local_path(trimmed)?
        } else {
            trimmed.to_string()
        };

        let path = Path::new(&local_path);

        if !path.is_absolute() {
            return None;
        }

        let meta = fs::metadata(path).ok()?;

        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMAGE_BLOB_BYTES as u64 {
            return None;
        }

        let bytes = fs::read(path).ok()?;
        self.store_bytes(&bytes, None)
    }

    fn store_bytes(&mut self, bytes: &[u8], declared_media_type: Option<&str>) -> Option<BlobRef> {
        if bytes.is_empty() || bytes.len() > MAX_IMAGE_BLOB_BYTES {
            return None;
        }

        let media_type = sniff_image_media_type(bytes)
            .map(str::to_string)
            .or_else(|| {
                declared_media_type
                    .map(normalize_image_media_type)
                    .filter(|mt| is_supported_image_media_type(mt))
            })?;
        let blob_ref = self.blobs.put(bytes, &media_type).ok()?;
        self.imported_count += 1;

        Some(blob_ref)
    }
}
