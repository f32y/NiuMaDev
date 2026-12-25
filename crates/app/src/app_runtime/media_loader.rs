//! Local file, blob store, HTML render, and bounded remote HTTP image loading for `AppRuntime`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::{fs, result};

use anyhow::Result;
use gpui::App;
use gpui_tokio::Tokio;
use nmd_chat_ui::{
    HtmlDocumentLoader, ImageByteLoader, ImageSourceRef, LoadedImageBytes,
    MAX_LOCAL_IMAGE_FILE_BYTES, MAX_REMOTE_IMAGE_FILE_BYTES, detect_media_type_from_bytes_and_path,
    is_blocked_network_or_device_path, local_file_stamp_from_metadata,
};
use nmd_platform::path::expand_leading_tilde;
use nmd_protocol::chat::BlobRef;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::redirect::Policy as RedirectPolicy;
use tokio::runtime::Handle as TokioHandle;
use tokio::task::block_in_place;

use super::AppRuntime;
use crate::app_identity::{APP_NAME, APP_VERSION};

const REMOTE_IMAGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_IMAGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const REMOTE_IMAGE_MAX_REDIRECTS: usize = 5;

impl AppRuntime {
    pub fn image_byte_loader(&self, cx: &App) -> ImageByteLoader {
        let inner = Arc::clone(&self.inner);
        let handle = Tokio::handle(cx);

        Arc::new(move |source| match source {
            ImageSourceRef::Blob { blob_id, .. } => {
                let stored = inner
                    .blobs
                    .get(blob_id)
                    .ok_or_else(|| format!("Image blob {} not found", blob_id.as_str()))?;

                Ok(LoadedImageBytes {
                    bytes: stored.bytes,
                    media_type: Some(stored.reference.media_type),
                    reveal_path: inner.blobs.blob_path(blob_id),
                    file_stamp: None,
                })
            }
            ImageSourceRef::LocalFile { path } => {
                if is_blocked_network_or_device_path(path.as_ref()) {
                    return Err("Network or device image paths are not allowed".to_string());
                }
                let expanded = expand_leading_tilde(path.as_ref());
                read_local_image_file(&expanded)
            }
            ImageSourceRef::RemoteUrl { url } => {
                let client = inner
                    .remote_image_client
                    .get_or_init(build_remote_image_http_client);
                fetch_remote_image_bytes(url.as_ref(), client, &handle)
            }
            ImageSourceRef::DataUri { .. } => {
                Err("Data URIs are decoded directly by the image cache".to_string())
            }
        })
    }

    pub fn html_document_loader(&self) -> HtmlDocumentLoader {
        let html_renders = Arc::clone(self.inner.chat_runtime.html_renders());

        Arc::new(move |render_id| {
            html_renders
                .get(render_id)
                .map(|stored| stored.html)
                .ok_or_else(|| format!("HTML render {} not found", render_id.as_str()))
        })
    }

    pub fn store_image_blob(&self, bytes: &[u8], media_type: &str) -> Result<BlobRef> {
        Ok(self.inner.blobs.put(bytes, media_type)?)
    }
}

pub(super) fn build_remote_image_http_client() -> reqwest::Client {
    let redirect_policy = RedirectPolicy::custom(|attempt| {
        if attempt.previous().len() >= REMOTE_IMAGE_MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }

        let scheme = attempt.url().scheme();

        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            attempt.follow()
        } else {
            attempt.error("unsupported redirect scheme")
        }
    });

    reqwest::Client::builder()
        .user_agent(format!("{APP_NAME}/{APP_VERSION}"))
        .connect_timeout(REMOTE_IMAGE_CONNECT_TIMEOUT)
        .timeout(REMOTE_IMAGE_REQUEST_TIMEOUT)
        .redirect(redirect_policy)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub(super) fn fetch_remote_image_bytes(
    raw_url: &str,
    client: &reqwest::Client,
    handle: &TokioHandle,
) -> result::Result<LoadedImageBytes, String> {
    let trimmed = raw_url.trim();
    let lower = trimmed.to_ascii_lowercase();

    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err("Only http:// and https:// image URLs are supported".to_string());
    }

    let client = client.clone();
    let url = trimmed.to_string();

    let fut = async move {
        let mut response = client
            .get(&url)
            .header(
                ACCEPT,
                "image/avif,image/webp,image/png,image/jpeg,image/gif,image/svg+xml,image/*;q=0.8",
            )
            .send()
            .await
            .map_err(|err| format!("Failed to fetch image: {err}"))?;
        let status = response.status();

        if !status.is_success() {
            return Err(format!("Image server returned HTTP {}", status.as_u16()));
        }
        if let Some(declared_len) = response.content_length()
            && declared_len > MAX_REMOTE_IMAGE_FILE_BYTES
        {
            return Err(format!(
                "Remote image exceeds {} MiB size limit",
                MAX_REMOTE_IMAGE_FILE_BYTES / (1024 * 1024)
            ));
        }

        let header_content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|val| val.to_str().ok())
            .map(|val| val.split(';').next().unwrap_or(val).trim().to_string())
            .filter(|val| !val.is_empty());

        let mut bytes = Vec::new();

        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| format!("Failed to read image response: {err}"))?
        {
            if (bytes.len() as u64).saturating_add(chunk.len() as u64) > MAX_REMOTE_IMAGE_FILE_BYTES
            {
                return Err(format!(
                    "Remote image exceeds {} MiB size limit",
                    MAX_REMOTE_IMAGE_FILE_BYTES / (1024 * 1024)
                ));
            }

            bytes.extend_from_slice(&chunk);
        }

        if bytes.is_empty() {
            return Err("Remote image response was empty".to_string());
        }

        let detected = detect_media_type_from_bytes_and_path(&bytes, None);
        let header_is_image = header_content_type
            .as_deref()
            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"));

        let media_type = match (detected, header_is_image) {
            (Some(mime), _) => Some(mime),
            (None, true) => header_content_type,
            (None, false) => {
                return Err("Remote URL did not return a supported image".to_string());
            }
        };

        Ok(LoadedImageBytes {
            bytes,
            media_type,
            reveal_path: None,
            file_stamp: None,
        })
    };

    if TokioHandle::try_current().is_ok() {
        block_in_place(|| handle.block_on(fut))
    } else {
        handle.block_on(fut)
    }
}

/// Reads a bounded local image file off the UI thread for `nmd_chat_ui::ImageByteLoader`.
pub(super) fn read_local_image_file(path: &Path) -> result::Result<LoadedImageBytes, String> {
    if let Some(raw) = path.to_str()
        && is_blocked_network_or_device_path(raw)
    {
        return Err("Network or device image paths are not allowed".to_string());
    }

    let link_meta =
        fs::symlink_metadata(path).map_err(|err| format!("Could not read file: {err}"))?;

    if !link_meta.file_type().is_file() && !link_meta.file_type().is_symlink() {
        return Err("Target path is not a regular file".to_string());
    }

    let meta = fs::metadata(path).map_err(|err| format!("Could not read file: {err}"))?;

    if !meta.is_file() {
        return Err("Target path is not a regular file".to_string());
    }
    if meta.len() > MAX_LOCAL_IMAGE_FILE_BYTES {
        return Err(format!(
            "Image exceeds {} MiB size limit",
            MAX_LOCAL_IMAGE_FILE_BYTES / (1024 * 1024)
        ));
    }

    let file_stamp = local_file_stamp_from_metadata(&meta);

    let bytes = fs::read(path).map_err(|err| format!("Could not read image: {err}"))?;

    let media_type = detect_media_type_from_bytes_and_path(&bytes, Some(path));

    Ok(LoadedImageBytes {
        bytes,
        media_type,
        reveal_path: Some(path.to_path_buf()),
        file_stamp,
    })
}
