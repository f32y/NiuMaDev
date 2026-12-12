//! Inline image persistence into `BlobStore` and prompt image loading helpers.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::{fs, mem};

use base64::Engine;
use base64::engine::general_purpose::{
    STANDARD as BASE64_STANDARD, STANDARD_NO_PAD as BASE64_STANDARD_NO_PAD,
};
use nmd_protocol::chat::BlobRef;
use nmd_storage::blob_store::{BlobStore, MAX_IMAGE_BLOB_BYTES, sniff_image_media_type};

use crate::agent_client::{InlineImageSource, PromptImagePayload, TranscriptEvent};
use crate::transcript_reducer::MAX_INLINE_IMAGES_PER_ITEM;

pub(super) fn persist_inline_images(
    blobs: &BlobStore,
    sources: &[InlineImageSource],
    chat_cwd: Option<&str>,
) -> Vec<BlobRef> {
    let mut stored = Vec::new();
    let mut seen = HashSet::new();

    for source in sources.iter().take(MAX_INLINE_IMAGES_PER_ITEM) {
        if let Some(blob) = persist_inline_image(blobs, source, chat_cwd)
            && seen.insert(blob.blob_id.clone())
        {
            stored.push(blob);
        }
    }

    stored
}

pub(super) fn persist_inline_image(
    blobs: &BlobStore,
    source: &InlineImageSource,
    chat_cwd: Option<&str>,
) -> Option<BlobRef> {
    let bytes = match source {
        InlineImageSource::Base64 { base64_data, .. } => {
            let trimmed = base64_data.trim();

            if trimmed.is_empty() {
                return None;
            }

            let cleaned: Cow<'_, str> = if trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
                Cow::Owned(
                    trimmed
                        .chars()
                        .filter(|ch| !ch.is_ascii_whitespace())
                        .collect(),
                )
            } else {
                Cow::Borrowed(trimmed)
            };

            if (cleaned.len() / 4).saturating_mul(3) > MAX_IMAGE_BLOB_BYTES + 64 {
                return None;
            }

            BASE64_STANDARD
                .decode(cleaned.as_bytes())
                .or_else(|_| BASE64_STANDARD_NO_PAD.decode(cleaned.as_bytes()))
                .ok()?
        }
        InlineImageSource::LocalFile { path } => {
            let raw_path = Path::new(path);

            let resolved: PathBuf = if raw_path.is_absolute() {
                raw_path.to_path_buf()
            } else {
                let cwd = chat_cwd.filter(|val| !val.trim().is_empty())?;

                Path::new(cwd).join(raw_path)
            };

            let meta = fs::symlink_metadata(&resolved).ok()?;

            if meta.file_type().is_symlink()
                || !meta.is_file()
                || meta.len() == 0
                || meta.len() > MAX_IMAGE_BLOB_BYTES as u64
            {
                return None;
            }

            fs::read(&resolved).ok()?
        }
    };

    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BLOB_BYTES {
        return None;
    }

    let media_type = sniff_image_media_type(&bytes)?;

    blobs.put(&bytes, media_type).ok()
}

pub(super) fn persist_transcript_event_images(
    blobs: &BlobStore,
    event: &mut TranscriptEvent,
    chat_cwd: Option<&str>,
) -> Vec<BlobRef> {
    match event {
        TranscriptEvent::UserMessage { images, .. } if !images.is_empty() => {
            let raw = mem::take(images);

            persist_inline_images(blobs, &raw, chat_cwd)
        }
        TranscriptEvent::AssistantImage(source) => persist_inline_image(blobs, source, chat_cwd)
            .into_iter()
            .collect(),
        TranscriptEvent::ToolCallUpdated(update) if !update.images.is_empty() => {
            let raw = mem::take(&mut update.images);

            persist_inline_images(blobs, &raw, chat_cwd)
        }
        _ => Vec::new(),
    }
}

pub(super) fn load_prompt_images(
    blobs: &BlobStore,
    attachments: &[BlobRef],
) -> Vec<PromptImagePayload> {
    let mut images = Vec::with_capacity(attachments.len());

    for blob_ref in attachments {
        if let Some(stored) = blobs.get(&blob_ref.blob_id) {
            images.push(PromptImagePayload {
                media_type: blob_ref.media_type.clone(),
                base64_data: BASE64_STANDARD.encode(&stored.bytes),
            });
        }
    }

    images
}

pub(super) fn is_duplicate_error_text(assistant_text: &str, error_message: &str) -> bool {
    let assistant = assistant_text.trim();
    let error = error_message.trim();

    !assistant.is_empty() && !error.is_empty() && assistant == error
}
