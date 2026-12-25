//! Image & file attachment pipeline, clipboard media handling, lightbox opening, and strip rendering.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Image, ImageFormat, PathPromptOptions,
    SharedString,
};
use nmd_base::id::ChatId;
use nmd_chat_ui::{
    AttachmentStripHandlers, AttachmentThumbnailRef, ImageGalleryItem, ImageLightboxRequest,
    ImageSourceRef, render_attachment_strip,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{BlobRef, FileReference};
use nmd_storage::blob_store::{
    MAX_ATTACHMENTS_PER_MESSAGE, MAX_IMAGE_BLOB_BYTES, normalize_image_media_type,
};

use super::super::clipboard_media::{
    ClipboardMediaAction, ExternalPathOutcome, PrepareImageError, classify_clipboard_item,
    fallback_file_reference, inspect_external_path, prepare_image_bytes_for_attachment,
};
use super::{AttachmentPreview, ComposerEvent, ComposerView};

impl ComposerView {
    pub(super) fn push_file_reference(&mut self, file_ref: FileReference, cx: &mut Context<Self>) {
        if !self.draft.state.add_reference(file_ref) {
            return;
        }

        self.report_height_if_changed(cx);
        self.persist_active_draft_now(cx);
        cx.notify();
    }

    pub(super) fn remove_file_reference(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.draft.state.remove_reference(index).is_some() {
            self.sync_cache_expiry_timer(cx);
            self.report_height_if_changed(cx);
            self.persist_active_draft_now(cx);
            cx.notify();
        }
    }

    pub(super) fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(removed) = self.draft.state.remove_attachment(index) {
            self.attachment_previews.remove(&removed.blob_id);
            self.sync_cache_expiry_timer(cx);
            self.report_height_if_changed(cx);
            self.persist_active_draft_now(cx);
            cx.notify();
        }
    }

    pub(super) fn open_attachment_lightbox(&self, index: usize, cx: &mut Context<Self>) {
        if index >= self.draft.state.attachments.len() {
            return;
        }

        let images = self
            .draft
            .state
            .attachments
            .iter()
            .map(|blob| {
                let alt = self
                    .attachment_previews
                    .get(&blob.blob_id)
                    .map(|meta| meta.label.clone())
                    .filter(|label| !label.trim().is_empty());
                ImageGalleryItem::from_source(ImageSourceRef::from_blob_ref(blob), alt)
            })
            .collect();

        cx.emit(ComposerEvent::OpenImageLightbox(ImageLightboxRequest {
            images,
            initial_index: index,
        }));
    }

    pub(super) fn images_supported(&self) -> bool {
        self.session.supports_images != Some(false)
    }

    pub(super) fn emit_images_unsupported(&self, cx: &mut Context<Self>) {
        cx.emit(ComposerEvent::AttachmentError {
            title: tr!(cx, "composer.images_unsupported_title"),
            detail: Some(tr!(cx, "composer.images_unsupported_detail")),
        });
    }

    pub(super) fn open_attachment_picker(&mut self, cx: &mut Context<Self>) {
        let prompt = if self.images_supported() {
            tr!(cx, "composer.attach")
        } else {
            tr!(cx, "composer.attach_files_only")
        };

        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(prompt),
            file_types: Vec::new(),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.attach_paths(paths, cx);
            });
        })
        .detach();
    }

    pub(super) fn bump_draft_generation(&mut self) {
        self.draft_generation = self.draft_generation.wrapping_add(1);
        self.pending_image_slots = 0;
    }

    pub(super) fn matches_draft_target(
        &self,
        target_chat_id: Option<&ChatId>,
        target_gen: u64,
    ) -> bool {
        self.draft_generation == target_gen && self.session.chat_id.as_ref() == target_chat_id
    }

    pub(super) fn try_reserve_image_slot(&mut self) -> bool {
        if self.draft.state.attachments.len() + self.pending_image_slots
            >= MAX_ATTACHMENTS_PER_MESSAGE
        {
            return false;
        }

        self.pending_image_slots += 1;

        true
    }

    pub(super) fn release_image_slot(&mut self, target_chat_id: Option<&ChatId>, target_gen: u64) {
        if self.matches_draft_target(target_chat_id, target_gen) {
            self.pending_image_slots = self.pending_image_slots.saturating_sub(1);
        }
    }

    pub(super) fn emit_attachment_limit(&self, cx: &mut Context<Self>) {
        cx.emit(ComposerEvent::AttachmentError {
            title: tr!(
                cx,
                "composer.attachment_limit",
                max = MAX_ATTACHMENTS_PER_MESSAGE
            ),
            detail: None,
        });
    }

    pub(super) fn emit_attachment_error(
        &self,
        detail: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        cx.emit(ComposerEvent::AttachmentError {
            title: tr!(cx, "composer.attachment_error"),
            detail: Some(detail.into()),
        });
    }

    pub(super) fn push_stored_image_attachment(
        &mut self,
        blob: BlobRef,
        bytes: Vec<u8>,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let blob_id = blob.blob_id.clone();
        let format = image_format_from_media_type(&blob.media_type).unwrap_or(ImageFormat::Png);

        if !self
            .draft
            .state
            .add_attachment(blob, MAX_ATTACHMENTS_PER_MESSAGE)
        {
            return;
        }

        let preview = Arc::new(Image::from_bytes(format, bytes));

        self.attachment_previews.insert(
            blob_id,
            AttachmentPreview {
                preview: Some(preview),
                label: SharedString::from(label),
            },
        );

        self.report_height_if_changed(cx);
        self.persist_active_draft_now(cx);
        cx.notify();
    }

    pub(super) fn handle_clipboard_media(&mut self, item: ClipboardItem, cx: &mut Context<Self>) {
        match classify_clipboard_item(item) {
            ClipboardMediaAction::Paths(paths) => self.attach_paths(paths, cx),
            ClipboardMediaAction::Image(clipboard_img) => {
                self.attach_clipboard_image(clipboard_img, cx);
            }
            ClipboardMediaAction::None => {}
        }
    }

    pub(super) fn attach_clipboard_image(&mut self, clipboard_img: Image, cx: &mut Context<Self>) {
        if !self.images_supported() {
            self.emit_images_unsupported(cx);
            return;
        }
        if !self.try_reserve_image_slot() {
            self.emit_attachment_limit(cx);
            return;
        }

        let target_chat_id = self.session.chat_id.clone();
        let target_gen = self.draft_generation;
        let bridge = self.bridge.clone();
        let declared_media_type = clipboard_img.format.mime_type();
        let raw_bytes = clipboard_img.bytes;

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let prepared = prepare_image_bytes_for_attachment(
                        raw_bytes,
                        Some(declared_media_type),
                        "clipboard-image".to_string(),
                    )?;

                    let blob = bridge
                        .store_image_blob(&prepared.bytes, prepared.media_type)
                        .map_err(|err| PrepareImageError::Invalid(err.to_string()))?;

                    Ok::<_, PrepareImageError>((blob, prepared.bytes, prepared.label))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                    return;
                }

                this.release_image_slot(target_chat_id.as_ref(), target_gen);

                match outcome {
                    Ok((blob, bytes, label)) => {
                        this.push_stored_image_attachment(blob, bytes, label, cx);
                    }
                    Err(PrepareImageError::TooLarge { label }) => {
                        this.emit_attachment_error(format_image_too_large_detail(&label), cx);
                    }
                    Err(
                        PrepareImageError::Unsupported(detail) | PrepareImageError::Invalid(detail),
                    ) => {
                        this.emit_attachment_error(detail, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }

        let target_chat_id = self.session.chat_id.clone();
        let target_gen = self.draft_generation;
        let workspace = self.session.workspace.clone();
        let bridge = self.bridge.clone();

        cx.spawn(async move |this, cx| {
            let mut reported_images_unsupported = false;
            let mut reported_limit_reached = false;

            for path in paths {
                let still_active = this
                    .read_with(cx, |this, _| {
                        this.matches_draft_target(target_chat_id.as_ref(), target_gen)
                    })
                    .unwrap_or(false);

                if !still_active {
                    break;
                }

                let probe_path = path.clone();
                let probe = cx
                    .background_spawn(async move { inspect_external_path(&probe_path) })
                    .await;

                match probe {
                    ExternalPathOutcome::Image(prepared) => {
                        let reserved = this
                            .update(cx, |this, cx| {
                                if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                    return SlotReservation::Stale;
                                }
                                if !this.images_supported() {
                                    if !reported_images_unsupported {
                                        reported_images_unsupported = true;
                                        this.emit_images_unsupported(cx);
                                    }
                                    return SlotReservation::Skip;
                                }
                                if !this.try_reserve_image_slot() {
                                    if !reported_limit_reached {
                                        reported_limit_reached = true;
                                        this.emit_attachment_limit(cx);
                                    }
                                    return SlotReservation::Skip;
                                }

                                SlotReservation::Reserved
                            })
                            .unwrap_or(SlotReservation::Stale);

                        match reserved {
                            SlotReservation::Stale => break,
                            SlotReservation::Skip => continue,
                            SlotReservation::Reserved => {}
                        }

                        let store_bridge = bridge.clone();

                        let store_result = cx
                            .background_spawn(async move {
                                let blob = store_bridge
                                    .store_image_blob(&prepared.bytes, prepared.media_type)
                                    .map_err(|err| err.to_string())?;
                                Ok::<_, String>((blob, prepared.bytes, prepared.label))
                            })
                            .await;

                        let _ = this.update(cx, |this, cx| {
                            if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                return;
                            }

                            this.release_image_slot(target_chat_id.as_ref(), target_gen);

                            match store_result {
                                Ok((blob, bytes, label)) => {
                                    this.push_stored_image_attachment(blob, bytes, label, cx);
                                }
                                Err(detail) => {
                                    this.emit_attachment_error(detail, cx);
                                }
                            }
                        });
                    }
                    ExternalPathOutcome::TooLarge { label } => {
                        let _ = this.update(cx, |this, cx| {
                            if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                return;
                            }
                            if !this.images_supported() {
                                if !reported_images_unsupported {
                                    reported_images_unsupported = true;
                                    this.emit_images_unsupported(cx);
                                }
                                return;
                            }

                            this.emit_attachment_error(format_image_too_large_detail(&label), cx);
                        });
                    }
                    ExternalPathOutcome::UnsupportedImage(detail) => {
                        let _ = this.update(cx, |this, cx| {
                            if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                return;
                            }
                            if !this.images_supported() {
                                if !reported_images_unsupported {
                                    reported_images_unsupported = true;
                                    this.emit_images_unsupported(cx);
                                }
                                return;
                            }

                            this.emit_attachment_error(detail, cx);
                        });
                    }
                    ExternalPathOutcome::FileOrDir { is_dir } => {
                        if let Some(ws) = workspace.clone() {
                            let raw_path = path.to_string_lossy().to_string();
                            let weak_target = this.clone();
                            let cb_chat_id = target_chat_id.clone();

                            cx.update(|cx| {
                                bridge.resolve_workspace_file_ref(
                                    ws,
                                    raw_path,
                                    cx,
                                    move |resolved, async_cx| {
                                        if let Some(file_ref) = resolved {
                                            let _ = weak_target.update(async_cx, |this, cx| {
                                                if this.matches_draft_target(
                                                    cb_chat_id.as_ref(),
                                                    target_gen,
                                                ) {
                                                    this.push_file_reference(file_ref, cx);
                                                }
                                            });
                                        }
                                    },
                                );
                            });
                        } else {
                            let fallback_ref = fallback_file_reference(&path, is_dir);
                            let _ = this.update(cx, |this, cx| {
                                if this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                    this.push_file_reference(fallback_ref, cx);
                                }
                            });
                        }
                    }
                    ExternalPathOutcome::Error(err) => {
                        let _ = this.update(cx, |this, cx| {
                            if this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                this.emit_attachment_error(err, cx);
                            }
                        });
                    }
                }
            }
        })
        .detach();
    }

    pub(super) fn render_attachment_strip(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.draft.state.is_empty() {
            return None;
        }

        let fallback_label = SharedString::from("image");

        let thumbs: Vec<AttachmentThumbnailRef<'_>> = self
            .draft
            .state
            .attachments
            .iter()
            .map(|blob| match self.attachment_previews.get(&blob.blob_id) {
                Some(meta) => AttachmentThumbnailRef {
                    label: &meta.label,
                    preview: meta.preview.as_ref(),
                },
                None => AttachmentThumbnailRef {
                    label: &fallback_label,
                    preview: None,
                },
            })
            .collect();

        let weak_open = cx.weak_entity();
        let weak_rm_att = cx.weak_entity();
        let weak_rm_ref = cx.weak_entity();

        render_attachment_strip(
            &thumbs,
            &self.draft.state.references,
            AttachmentStripHandlers {
                on_open_lightbox: Rc::new(move |idx, _window, cx| {
                    let _ = weak_open.update(cx, |this, cx| {
                        this.open_attachment_lightbox(idx, cx);
                    });
                }),
                on_remove_attachment: Rc::new(move |idx, _window, cx| {
                    let _ = weak_rm_att.update(cx, |this, cx| {
                        this.remove_attachment(idx, cx);
                    });
                }),
                on_remove_reference: Rc::new(move |idx, _window, cx| {
                    let _ = weak_rm_ref.update(cx, |this, cx| {
                        this.remove_file_reference(idx, cx);
                    });
                }),
            },
            cx,
        )
    }
}

fn format_image_too_large_detail(label: &str) -> String {
    format!(
        "{label} exceeds the {} MB limit",
        MAX_IMAGE_BLOB_BYTES / (1024 * 1024)
    )
}

pub(super) fn image_format_from_media_type(media_type: &str) -> Option<ImageFormat> {
    match normalize_image_media_type(media_type).as_str() {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::Webp),
        "image/gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotReservation {
    Reserved,
    Skip,
    Stale,
}
