use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use nmd_base::id::BlobId;
use nmd_base::now_ms;
use nmd_base::utils::normalize_supported_image_media_type;
use nmd_platform::fs::{AtomicWriteOptions, write_file_atomically};
use nmd_protocol::chat::BlobRef;
use serde::{Deserialize, Serialize};

use crate::cas::ContentAddressedDir;
use crate::error::StorageError;
use crate::utils::file_mtime_ms;

pub const MAX_IMAGE_BLOB_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredBlob {
    pub reference: BlobRef,
    pub bytes: Vec<u8>,
    pub created_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobStoreStats {
    pub count: usize,
    pub total_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobPruneResult {
    pub pruned_count: usize,
    pub freed_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BlobMetaFile {
    media_type: String,
    byte_length: u64,
    created_at_ms: u64,
}

pub fn normalize_image_media_type(raw: &str) -> String {
    let base = raw.trim().to_ascii_lowercase();
    let media_type = base.split(';').next().unwrap_or("").trim();

    if media_type == "image/jpg" {
        "image/jpeg".to_string()
    } else {
        media_type.to_string()
    }
}

pub fn is_supported_image_media_type(media_type: &str) -> bool {
    normalize_supported_image_media_type(media_type).is_some()
}

pub fn sniff_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xff, 0xd8, 0xff] {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }

    None
}

pub fn validate_blob_payload(bytes: &[u8], media_type: &str) -> Result<String, StorageError> {
    let normalized = normalize_image_media_type(media_type);

    if !is_supported_image_media_type(&normalized) {
        return Err(StorageError::InvalidInput(format!(
            "unsupported image media type \"{media_type}\""
        )));
    }
    if bytes.is_empty() {
        return Err(StorageError::InvalidInput(
            "image attachment cannot be empty".to_string(),
        ));
    }
    if bytes.len() > MAX_IMAGE_BLOB_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "image exceeds the {} MB size limit",
            MAX_IMAGE_BLOB_BYTES / (1024 * 1024)
        )));
    }

    Ok(normalized)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    write_file_atomically(path, bytes, AtomicWriteOptions::default()).map_err(StorageError::Io)
}

/// Content-addressed blob repository rooted in `<dataDir>/blobs/`.
pub struct BlobStore {
    store: ContentAddressedDir,
}

impl BlobStore {
    pub fn open(blobs_dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        Ok(Self {
            store: ContentAddressedDir::open(blobs_dir, "")?,
        })
    }

    pub fn put(&self, bytes: &[u8], media_type: &str) -> Result<BlobRef, StorageError> {
        self.put_at(bytes, media_type, now_ms())
    }

    pub fn put_at(
        &self,
        bytes: &[u8],
        media_type: &str,
        created_at_ms: u64,
    ) -> Result<BlobRef, StorageError> {
        let normalized = validate_blob_payload(bytes, media_type)?;
        let (blob_id, _, already_existed) = self.store.put_bytes(bytes)?;
        let meta_path = self.meta_path(&blob_id);

        if already_existed && let Some(existing_meta) = read_meta(&meta_path) {
            return Ok(BlobRef {
                blob_id: BlobId::from(blob_id),
                media_type: existing_meta.media_type,
                byte_length: existing_meta.byte_length,
            });
        }

        let meta = BlobMetaFile {
            media_type: normalized.clone(),
            byte_length: bytes.len() as u64,
            created_at_ms,
        };
        write_atomic(&meta_path, serde_json::to_string(&meta)?.as_bytes())?;

        Ok(BlobRef {
            blob_id: BlobId::from(blob_id),
            media_type: normalized,
            byte_length: bytes.len() as u64,
        })
    }

    pub fn has(&self, blob_id: &BlobId) -> bool {
        self.store.has(blob_id.as_str())
    }

    pub fn blob_path(&self, blob_id: &BlobId) -> Option<PathBuf> {
        self.store.existing_file_path(blob_id.as_str())
    }

    pub fn get(&self, blob_id: &BlobId) -> Option<StoredBlob> {
        let data_path = self.store.file_path_if_valid(blob_id.as_str())?;
        let bytes = fs::read(&data_path).ok()?;
        let meta = read_meta(&self.meta_path(blob_id.as_str()));

        let media_type = meta
            .as_ref()
            .map(|item| item.media_type.clone())
            .or_else(|| sniff_image_media_type(&bytes).map(str::to_string))
            .unwrap_or_else(|| "application/octet-stream".to_string());

        let created_at_ms = meta
            .as_ref()
            .map(|item| item.created_at_ms)
            .or_else(|| file_mtime_ms(&data_path))
            .unwrap_or(0);

        Some(StoredBlob {
            reference: BlobRef {
                blob_id: blob_id.clone(),
                media_type,
                byte_length: bytes.len() as u64,
            },
            bytes,
            created_at_ms,
        })
    }

    pub fn delete(&self, blob_id: &BlobId) -> bool {
        let existed = self.store.delete(blob_id.as_str());
        if self.store.file_path_if_valid(blob_id.as_str()).is_some() {
            let _ = fs::remove_file(self.meta_path(blob_id.as_str()));
        }
        existed
    }

    pub fn get_stats(&self) -> BlobStoreStats {
        let (count, total_bytes) = self.store.stats();
        BlobStoreStats { count, total_bytes }
    }

    pub fn prune_unreferenced(
        &self,
        referenced_ids: &HashSet<BlobId>,
        min_age_ms: u64,
    ) -> BlobPruneResult {
        self.prune_unreferenced_at(referenced_ids, min_age_ms, now_ms())
    }

    pub fn prune_unreferenced_at(
        &self,
        referenced_ids: &HashSet<BlobId>,
        min_age_ms: u64,
        current_ms: u64,
    ) -> BlobPruneResult {
        let (pruned_count, freed_bytes) = self.store.prune_unreferenced_at(
            |id| referenced_ids.contains(id),
            min_age_ms,
            current_ms,
            |id, data_path| {
                read_meta(&self.meta_path(id))
                    .map(|meta| meta.created_at_ms)
                    .or_else(|| file_mtime_ms(data_path))
                    .unwrap_or(0)
            },
            |id| {
                let _ = fs::remove_file(self.meta_path(id));
            },
        );

        BlobPruneResult {
            pruned_count,
            freed_bytes,
        }
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.store.root().join(format!("{id}.meta.json"))
    }
}

fn read_meta(path: &Path) -> Option<BlobMetaFile> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<BlobMetaFile>(&raw).ok()
}
