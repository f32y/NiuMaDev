use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, process};

use nmd_protocol::chat::BlobRef;
use nmd_protocol::id::{BlobId, is_valid_sha256_hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::StorageError;

pub const MAX_IMAGE_BLOB_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 5;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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
    matches!(
        normalize_image_media_type(media_type).as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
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

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);

    hex::encode(digest)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn temp_file_path(target: &Path) -> PathBuf {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);

    let mut name = target.as_os_str().to_os_string();

    name.push(format!(".tmp-{}-{seq}", process::id()));

    PathBuf::from(name)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let temp = temp_file_path(path);

    if let Err(error) = fs::write(&temp, bytes) {
        let _ = fs::remove_file(&temp);

        return Err(StorageError::Io(error));
    }

    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);

        return Err(StorageError::Io(error));
    }

    Ok(())
}

/// Content-addressed blob repository rooted in `<dataDir>/blobs/`.
pub struct BlobStore {
    blobs_dir: PathBuf,
}

impl BlobStore {
    pub fn open(blobs_dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let blobs_dir = blobs_dir.as_ref().to_path_buf();

        fs::create_dir_all(&blobs_dir)?;

        Ok(Self { blobs_dir })
    }

    pub fn blobs_dir(&self) -> &Path {
        &self.blobs_dir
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
        let blob_id = sha256_hex(bytes);
        let data_path = self.blobs_dir.join(&blob_id);
        let meta_path = self.blobs_dir.join(format!("{blob_id}.meta.json"));

        if let Some(existing_meta) = read_meta(&meta_path)
            && fs::metadata(&data_path).is_ok_and(|meta| meta.is_file())
        {
            return Ok(BlobRef {
                blob_id: BlobId::from(blob_id),
                media_type: existing_meta.media_type,
                byte_length: existing_meta.byte_length,
            });
        }

        fs::create_dir_all(&self.blobs_dir)?;

        if !fs::metadata(&data_path).is_ok_and(|meta| meta.is_file()) {
            write_atomic(&data_path, bytes)?;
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
        is_valid_sha256_hex(blob_id.as_str())
            && fs::metadata(self.blobs_dir.join(blob_id.as_str())).is_ok_and(|meta| meta.is_file())
    }

    pub fn blob_path(&self, blob_id: &BlobId) -> Option<PathBuf> {
        if !is_valid_sha256_hex(blob_id.as_str()) {
            return None;
        }

        let data_path = self.blobs_dir.join(blob_id.as_str());

        fs::metadata(&data_path)
            .is_ok_and(|meta| meta.is_file())
            .then_some(data_path)
    }

    pub fn get(&self, blob_id: &BlobId) -> Option<StoredBlob> {
        if !is_valid_sha256_hex(blob_id.as_str()) {
            return None;
        }

        let data_path = self.blobs_dir.join(blob_id.as_str());
        let bytes = fs::read(&data_path).ok()?;

        let meta = read_meta(
            &self
                .blobs_dir
                .join(format!("{}.meta.json", blob_id.as_str())),
        );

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
        if !is_valid_sha256_hex(blob_id.as_str()) {
            return false;
        }

        let data_path = self.blobs_dir.join(blob_id.as_str());

        let meta_path = self
            .blobs_dir
            .join(format!("{}.meta.json", blob_id.as_str()));

        let existed = match fs::remove_file(&data_path) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(_) => false,
        };

        let _ = fs::remove_file(&meta_path);

        self.remove_cached_thumbnails(blob_id.as_str());

        existed
    }

    pub fn get_stats(&self) -> BlobStoreStats {
        let Ok(entries) = fs::read_dir(&self.blobs_dir) else {
            return BlobStoreStats {
                count: 0,
                total_bytes: 0,
            };
        };

        let mut count = 0usize;
        let mut total_bytes = 0u64;

        for entry in entries.flatten() {
            let file_name = entry.file_name();

            let Some(name) = file_name.to_str() else {
                continue;
            };

            if !is_valid_sha256_hex(name) {
                continue;
            }

            if let Ok(meta) = entry.metadata()
                && meta.is_file()
            {
                total_bytes = total_bytes.saturating_add(meta.len());
                count += 1;
            }
        }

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
        let Ok(entries) = fs::read_dir(&self.blobs_dir) else {
            return BlobPruneResult {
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

            if !is_valid_sha256_hex(name) || referenced_ids.contains(name) {
                continue;
            }

            let data_path = entry.path();

            let Ok(file_meta) = entry.metadata() else {
                continue;
            };

            if !file_meta.is_file() {
                continue;
            }

            let meta_path = self.blobs_dir.join(format!("{name}.meta.json"));

            let created_at_ms = read_meta(&meta_path)
                .map(|meta| meta.created_at_ms)
                .or_else(|| file_mtime_ms(&data_path))
                .unwrap_or(0);

            if min_age_ms > 0 && created_at_ms > cutoff {
                continue;
            }

            if fs::remove_file(&data_path).is_ok() {
                let _ = fs::remove_file(&meta_path);

                self.remove_cached_thumbnails(name);

                pruned_count += 1;
                freed_bytes = freed_bytes.saturating_add(file_meta.len());
            }
        }

        BlobPruneResult {
            pruned_count,
            freed_bytes,
        }
    }

    fn remove_cached_thumbnails(&self, blob_id: &str) {
        let thumbs_dir = self.blobs_dir.join("thumbs");
        let _ = fs::remove_file(thumbs_dir.join(format!("{blob_id}.png")));
        let _ = fs::remove_file(thumbs_dir.join(format!("{blob_id}.jpg")));
    }
}

fn read_meta(path: &Path) -> Option<BlobMetaFile> {
    let raw = fs::read_to_string(path).ok()?;

    serde_json::from_str::<BlobMetaFile>(&raw).ok()
}

fn file_mtime_ms(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let duration = modified.duration_since(UNIX_EPOCH).ok()?;

    Some(duration.as_millis() as u64)
}
