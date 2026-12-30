//! Image & file attachment pipeline, clipboard media handling, lightbox opening, and strip rendering.

use std::collections::HashSet;
use std::mem;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, Image, PathPromptOptions, RenderImage,
    SharedString, SvgRenderer,
};
use nmd_base::id::ChatId;
use nmd_chat_ui::{
    ATTACHMENT_PREVIEW_MAX_EDGE_PX, AttachmentStripHandlers, AttachmentThumbnailRef,
    ImageGalleryItem, ImageLightboxRequest, ImageSourceRef, decode_image_preview_bytes,
    render_attachment_strip,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{BlobRef, FileReference};
use nmd_storage::blob_store::{MAX_ATTACHMENTS_PER_MESSAGE, MAX_IMAGE_BLOB_BYTES};

use crate::app_runtime::AppRuntime;
use crate::views::clipboard_media::{
    ClipboardMediaAction, ExternalPathOutcome, PrepareImageError, PreparedImagePayload,
    classify_clipboard_item, fallback_file_reference, inspect_external_path,
    prepare_image_bytes_for_attachment,
};
use crate::views::composer_view::{AttachmentPreview, ComposerEvent, ComposerView};

fn store_prepared_image(
    bridge: &AppRuntime,
    prepared: PreparedImagePayload,
    svg_renderer: &SvgRenderer,
) -> Result<(BlobRef, Option<Arc<RenderImage>>, String), String> {
    let blob = bridge
        .store_image_blob(&prepared.bytes, prepared.media_type)
        .map_err(|e| e.to_string())?;

    let preview = decode_image_preview_bytes(
        &prepared.bytes,
        Some(prepared.media_type),
        ATTACHMENT_PREVIEW_MAX_EDGE_PX,
        svg_renderer,
    )
    .ok();

    Ok((blob, preview, prepared.label))
}

impl ComposerView {
    pub(super) fn finish_media_mutation(&mut self, sync_cache: bool, cx: &mut Context<Self>) {
        if sync_cache {
            self.sync_cache_expiry_timer(cx);
        }
        self.report_height_if_changed(cx);
        self.persist_active_draft_now(cx);
        cx.notify();
    }

    pub(super) fn push_file_reference(&mut self, file_ref: FileReference, cx: &mut Context<Self>) {
        if self.draft.state.add_reference(file_ref) {
            self.finish_media_mutation(false, cx);
        }
    }

    pub(super) fn remove_file_reference(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.draft.state.remove_reference(index).is_some() {
            self.finish_media_mutation(true, cx);
        }
    }

    fn live_preview_image_ptrs(&self) -> HashSet<usize> {
        let mut live_ptrs = HashSet::new();

        for meta in self.attachment_previews.values() {
            if let Some(image) = &meta.preview {
                live_ptrs.insert(Arc::as_ptr(image) as usize);
            }
        }

        if let Some(stashed) = &self.stashed_draft {
            for meta in stashed.previews.values() {
                if let Some(image) = &meta.preview {
                    live_ptrs.insert(Arc::as_ptr(image) as usize);
                }
            }
        }

        for saved in self.drafts_by_chat.values() {
            for meta in saved.previews.values() {
                if let Some(image) = &meta.preview {
                    live_ptrs.insert(Arc::as_ptr(image) as usize);
                }
            }
        }

        live_ptrs
    }

    pub(super) fn drop_unreferenced_preview_images(
        &self,
        candidates: impl IntoIterator<Item = AttachmentPreview>,
        cx: &mut App,
    ) {
        let mut live_ptrs: Option<HashSet<usize>> = None;
        let mut dropped_ptrs: HashSet<usize> = HashSet::new();

        for meta in candidates {
            let Some(image) = meta.preview else {
                continue;
            };

            let live = live_ptrs.get_or_insert_with(|| self.live_preview_image_ptrs());
            let ptr = Arc::as_ptr(&image) as usize;

            if !live.contains(&ptr) && dropped_ptrs.insert(ptr) {
                cx.drop_image(image, None);
            }
        }
    }

    pub(super) fn release_all_attachment_previews(&mut self, cx: &mut App) {
        let mut retired: Vec<AttachmentPreview> = mem::take(&mut self.attachment_previews)
            .into_values()
            .collect();

        if let Some(stashed) = self.stashed_draft.take() {
            retired.extend(stashed.previews.into_values());
        }

        for (_, saved) in mem::take(&mut self.drafts_by_chat) {
            retired.extend(saved.previews.into_values());
        }

        let mut dropped_ptrs: HashSet<usize> = HashSet::new();

        for meta in retired {
            if let Some(image) = meta.preview {
                let ptr = Arc::as_ptr(&image) as usize;

                if dropped_ptrs.insert(ptr) {
                    cx.drop_image(image, None);
                }
            }
        }
    }

    pub(super) fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(removed) = self.draft.state.remove_attachment(index) {
            if let Some(preview) = self.attachment_previews.remove(&removed.blob_id) {
                self.drop_unreferenced_preview_images([preview], cx);
            }
            self.finish_media_mutation(true, cx);
        }
    }

    pub(super) fn load_missing_attachment_previews(&mut self, cx: &mut Context<Self>) {
        let pending_blobs: Vec<BlobRef> = self
            .draft
            .state
            .attachments
            .iter()
            .filter(|b| {
                self.attachment_previews
                    .get(&b.blob_id)
                    .is_none_or(|m| m.preview.is_none())
            })
            .cloned()
            .collect();

        if pending_blobs.is_empty() {
            return;
        }

        let generation = self.draft_generation;
        let blobs = Arc::clone(self.bridge.blob_store());
        let svg_renderer = cx.svg_renderer();

        cx.spawn(async move |this, cx| {
            let (loaded, missing) = cx
                .background_spawn(async move {
                    let (mut loaded, mut missing) = (Vec::new(), HashSet::new());

                    for blob_ref in pending_blobs {
                        if let Some(stored) = blobs.get(&blob_ref.blob_id) {
                            if let Ok(render_image) = decode_image_preview_bytes(
                                &stored.bytes,
                                Some(&blob_ref.media_type),
                                ATTACHMENT_PREVIEW_MAX_EDGE_PX,
                                &svg_renderer,
                            ) {
                                loaded.push((blob_ref.blob_id, render_image));
                            }
                        } else {
                            missing.insert(blob_ref.blob_id);
                        }
                    }

                    (loaded, missing)
                })
                .await;

            if loaded.is_empty() && missing.is_empty() {
                return;
            }

            let _ = this.update(cx, |this, cx| {
                if this.draft_generation != generation {
                    return;
                }

                let mut updated = false;

                for (blob_id, image) in loaded {
                    if !this
                        .draft
                        .state
                        .attachments
                        .iter()
                        .any(|b| b.blob_id == blob_id)
                    {
                        continue;
                    }

                    let entry = this
                        .attachment_previews
                        .entry(blob_id)
                        .or_insert_with(AttachmentPreview::placeholder);

                    if entry.preview.is_none() {
                        entry.preview = Some(image);
                        updated = true;
                    }
                }

                let before = this.draft.state.attachments.len();

                if !missing.is_empty() {
                    this.draft
                        .state
                        .attachments
                        .retain(|b| !missing.contains(&b.blob_id));

                    let mut retired = Vec::new();

                    this.attachment_previews.retain(|id, preview| {
                        if missing.contains(id) {
                            retired.push(preview.clone());
                            false
                        } else {
                            true
                        }
                    });

                    this.drop_unreferenced_preview_images(retired, cx);
                }

                if this.draft.state.attachments.len() != before {
                    this.finish_media_mutation(false, cx);
                } else if updated {
                    cx.notify();
                }
            });
        })
        .detach();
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
                    .map(|m| m.label.clone())
                    .filter(|l| !l.trim().is_empty());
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

    fn reject_if_images_unsupported(&self, reported: &mut bool, cx: &mut Context<Self>) -> bool {
        if self.images_supported() {
            return false;
        }
        if !*reported {
            *reported = true;
            self.emit_images_unsupported(cx);
        }

        true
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
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |this, cx| this.attach_paths(paths, cx));
            }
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
        preview: Option<Arc<RenderImage>>,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let blob_id = blob.blob_id.clone();

        if !self
            .draft
            .state
            .add_attachment(blob, MAX_ATTACHMENTS_PER_MESSAGE)
        {
            return;
        }

        if let Some(replaced) = self.attachment_previews.insert(
            blob_id,
            AttachmentPreview {
                preview,
                label: SharedString::from(label),
            },
        ) {
            self.drop_unreferenced_preview_images([replaced], cx);
        }

        self.finish_media_mutation(false, cx);
    }

    fn finish_stored_image_slot(
        &mut self,
        target_chat_id: Option<&ChatId>,
        target_gen: u64,
        result: Result<(BlobRef, Option<Arc<RenderImage>>, String), String>,
        cx: &mut Context<Self>,
    ) {
        if !self.matches_draft_target(target_chat_id, target_gen) {
            return;
        }

        self.pending_image_slots = self.pending_image_slots.saturating_sub(1);

        match result {
            Ok((blob, preview, label)) => {
                self.push_stored_image_attachment(blob, preview, label, cx)
            }
            Err(detail) => self.emit_attachment_error(detail, cx),
        }
    }

    pub(super) fn handle_clipboard_media(&mut self, item: ClipboardItem, cx: &mut Context<Self>) {
        match classify_clipboard_item(item) {
            ClipboardMediaAction::Paths(paths) => self.attach_paths(paths, cx),
            ClipboardMediaAction::Image(img) => self.attach_clipboard_image(img, cx),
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

        let (target_chat_id, target_gen, bridge, svg_renderer) = (
            self.session.chat_id.clone(),
            self.draft_generation,
            self.bridge.clone(),
            cx.svg_renderer(),
        );

        let (declared_media_type, raw_bytes) =
            (clipboard_img.format.mime_type(), clipboard_img.bytes);

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let prepared = prepare_image_bytes_for_attachment(
                        raw_bytes,
                        Some(declared_media_type),
                        "clipboard-image".to_string(),
                    )
                    .map_err(|err| match err {
                        PrepareImageError::TooLarge { label } => format_image_too_large(&label),
                        PrepareImageError::Unsupported(d) | PrepareImageError::Invalid(d) => d,
                    })?;

                    store_prepared_image(&bridge, prepared, &svg_renderer)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.finish_stored_image_slot(target_chat_id.as_ref(), target_gen, outcome, cx);
            });
        })
        .detach();
    }

    pub(super) fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }

        let (target_chat_id, target_gen, workspace, bridge, svg_renderer) = (
            self.session.chat_id.clone(),
            self.draft_generation,
            self.session.workspace.clone(),
            self.bridge.clone(),
            cx.svg_renderer(),
        );

        cx.spawn(async move |this, cx| {
            let (mut reported_unsupported, mut reported_limit) = (false, false);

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
                let is_too_large = matches!(probe, ExternalPathOutcome::TooLarge { .. });

                match probe {
                    ExternalPathOutcome::Image(prepared) => {
                        let reserved = this
                            .update(cx, |this, cx| {
                                if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                    return SlotReservation::Stale;
                                }
                                if this.reject_if_images_unsupported(&mut reported_unsupported, cx)
                                {
                                    return SlotReservation::Skip;
                                }
                                if !this.try_reserve_image_slot() {
                                    if !reported_limit {
                                        reported_limit = true;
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
                        let store_svg = svg_renderer.clone();

                        let res = cx
                            .background_spawn(async move {
                                store_prepared_image(&store_bridge, prepared, &store_svg)
                            })
                            .await;

                        let _ = this.update(cx, |this, cx| {
                            this.finish_stored_image_slot(
                                target_chat_id.as_ref(),
                                target_gen,
                                res,
                                cx,
                            );
                        });
                    }
                    ExternalPathOutcome::TooLarge { label }
                    | ExternalPathOutcome::UnsupportedImage(label) => {
                        let detail = if is_too_large {
                            format_image_too_large(&label)
                        } else {
                            label
                        };

                        let _ = this.update(cx, |this, cx| {
                            if this.matches_draft_target(target_chat_id.as_ref(), target_gen)
                                && !this.reject_if_images_unsupported(&mut reported_unsupported, cx)
                            {
                                this.emit_attachment_error(detail, cx);
                            }
                        });
                    }
                    ExternalPathOutcome::FileOrDir { is_dir } => {
                        if let Some(ws) = workspace.clone() {
                            let (weak, cb_chat) = (this.clone(), target_chat_id.clone());

                            cx.update(|cx| {
                                bridge.resolve_workspace_file_ref(
                                    ws,
                                    path.to_string_lossy().to_string(),
                                    cx,
                                    move |resolved, async_cx| {
                                        if let Some(file_ref) = resolved {
                                            let _ = weak.update(async_cx, |this, cx| {
                                                if this.matches_draft_target(
                                                    cb_chat.as_ref(),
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

        let weak = cx.weak_entity();

        render_attachment_strip(
            &thumbs,
            &self.draft.state.references,
            AttachmentStripHandlers {
                on_open_lightbox: {
                    let weak = weak.clone();
                    Rc::new(move |idx, _, cx| {
                        let _ = weak.update(cx, |this, cx| this.open_attachment_lightbox(idx, cx));
                    })
                },
                on_remove_attachment: {
                    let weak = weak.clone();
                    Rc::new(move |idx, _, cx| {
                        let _ = weak.update(cx, |this, cx| this.remove_attachment(idx, cx));
                    })
                },
                on_remove_reference: Rc::new(move |idx, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.remove_file_reference(idx, cx));
                }),
            },
            cx,
        )
    }
}

fn format_image_too_large(label: &str) -> String {
    format!(
        "{label} exceeds the {} MB limit",
        MAX_IMAGE_BLOB_BYTES / (1024 * 1024)
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotReservation {
    Reserved,
    Skip,
    Stale,
}
