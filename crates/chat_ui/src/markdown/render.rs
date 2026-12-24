//! GPUI Markdown block renderer for headings, paragraphs, code/Mermaid blocks, tables, and footnotes.

use std::cell::Cell;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Bounds, ClickEvent, EntityId, FontStyle, FontWeight, HighlightStyle, Hsla,
    InteractiveElement, IntoElement, MouseButton, ObjectFit, ParentElement, Pixels, SharedString,
    StatefulInteractiveElement, StrikethroughStyle, Styled, StyledImage, StyledText,
    UnderlineStyle, Window, canvas, div, img, px, transparent_black,
};
use nmd_i18n::tr;
use nmd_protocol::chat::BlobRef;
use nmd_ui::{
    ActiveTheme, FileIcon, HorizontalScrollArea, Icon, IconName, Spinner, Theme, tooltip_text,
};
use rustc_hash::FxHashMap;

use super::inline_math::InlineMathTextElement;
use super::parser::{build_collapsed_code_preview, build_streaming_code_tail_preview};
use super::table::{ResizableMarkdownTable, TableColResizeHandler, TableColWidths};
use super::{
    FootnoteItem, INITIAL_VISIBLE_CODE_LINES, INITIAL_VISIBLE_TABLE_ROWS, InlineSpanType,
    MarkdownBlock, StyledSpans, TableAlignment, blockquote_child_block_idx,
    footnote_child_block_idx, list_item_child_block_idx,
};
use crate::cache_util::ContentDigest;
use crate::chat_find::FindSegmentKey;
use crate::diff_stats::short_display_path;
use crate::highlight::{HighlightRequest, peek_or_queue_code_highlight_with_digest};
use crate::html_frame::{
    HtmlFramePhase, HtmlFrameSource, HtmlPreviewAction, HtmlPreviewActionHandler,
    MARKDOWN_HTML_INITIAL_HEIGHT, is_html_language, peek_html_frame, render_html_preview_body,
};
use crate::image_cache::{
    ImageContextMenuHandler, ImageDecodeRequest, ImageGalleryItem, ImageOpenHandler,
    ImageSourceRef, InlineImageRenderOpts, MarkdownImageTarget, classify_markdown_image_shared,
    compute_inline_display_size, is_previewable_image_path, render_inline_image_gallery,
};
use crate::math::{MathCacheEntry, MathRenderRequest, pack_math_fg_rgba, peek_or_queue_math};
use crate::mermaid::{
    MermaidCacheEntry, MermaidLightboxRequest, MermaidOpenHandler, MermaidRenderRequest,
    is_mermaid_language, peek_or_queue_mermaid,
};
use crate::selection::{FindSegmentLookup, NonTextSegmentState, SelectionRenderContext};
use crate::stream_fade::{StreamFadeBinding, StreamFadeSpec};

pub type CodeBlockActionHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub struct MarkdownRenderContext<'a> {
    pub row_key: &'a str,
    pub workspace_root: Option<&'a str>,
    pub local_media_epoch: u64,
    pub allow_local_file_images: bool,
    pub auto_load_external_images: bool,
    pub message_image_gallery: Option<Rc<[ImageGalleryItem]>>,
    pub(crate) resolved_markdown_images: Option<&'a FxHashMap<usize, ResolvedMarkdownImage>>,
    pub expanded_code_blocks: &'a HashSet<SharedString>,
    pub markdown_view_toggles: Option<&'a HashSet<SharedString>>,
    pub table_col_widths: Option<&'a FxHashMap<SharedString, TableColWidths>>,
    pub selection: Option<&'a SelectionRenderContext<'a>>,
    pub stream_fade: Option<StreamFadeBinding<'a>>,
    pub stable_block_count: usize,
    pub on_copy_code: Option<CodeBlockActionHandler>,
    pub on_toggle_code_expand: Option<CodeBlockActionHandler>,
    pub on_toggle_markdown_view: Option<CodeBlockActionHandler>,
    pub on_resize_table_columns: Option<TableColResizeHandler>,
    pub on_open_image: Option<ImageOpenHandler>,
    pub on_image_context_menu: Option<ImageContextMenuHandler>,
    pub on_open_mermaid: Option<MermaidOpenHandler>,
    pub on_open_url: Option<CodeBlockActionHandler>,
    pub on_open_file: Option<CodeBlockActionHandler>,
    /// Owning `ChatView` entity ID used to look up active inline HTML WebView snapshots.
    /// Left `None` in constrained secondary hosts (`SubagentCard`, `QuestionCard`, table cells)
    /// where embedding native OS WebViews inside nested scroll areas is unsupported.
    pub html_preview_owner: Option<EntityId>,
    /// Dedicated lifecycle handler (`Open` / `Close` / `Reload` with `HtmlFrameSource`).
    /// Kept separate from `on_toggle_markdown_view` because HTML previews require payload metadata
    /// and reload actions beyond a boolean toggle, while still reusing `markdown_view_toggles` and
    /// `remeasure_row_by_prefix` for state storage and targeted row invalidation.
    pub on_html_preview_action: Option<HtmlPreviewActionHandler>,
}

impl MarkdownRenderContext<'_> {
    fn has_view_toggle(&self, key: &SharedString) -> bool {
        self.markdown_view_toggles
            .is_some_and(|set| set.contains(key))
    }

    fn is_code_block_wrapped(&self, block_key: &SharedString) -> bool {
        !self.has_view_toggle(block_key)
    }
}

fn code_block_key(row_key: &str, block_idx: usize) -> SharedString {
    SharedString::from(format!("{row_key}-code-{block_idx}"))
}

fn external_image_toggle_key(row_key: &str, block_idx: usize) -> SharedString {
    SharedString::from(format!("{row_key}-ext-img-{block_idx}"))
}

/// Asynchronous asset queues populated during a single Markdown render pass.
pub struct MarkdownPendingRequests<'a> {
    pub highlights: &'a mut Vec<HighlightRequest>,
    pub images: &'a mut Vec<ImageDecodeRequest>,
    pub mermaid: &'a mut Vec<MermaidRenderRequest>,
    pub math: &'a mut Vec<MathRenderRequest>,
}

/// Renders precomputed Markdown blocks into flat GPUI elements without re-parsing text.
pub fn render_markdown_blocks(
    blocks: &[MarkdownBlock],
    ctx: &MarkdownRenderContext<'_>,
    pending: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    render_markdown_block_iter(blocks.iter(), ctx, pending, cx)
}

pub(crate) fn render_markdown_block_iter<'a>(
    blocks: impl Iterator<Item = &'a MarkdownBlock>,
    ctx: &MarkdownRenderContext<'_>,
    pending: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let mut column = div().flex().flex_col().gap(px(8.0)).w_full();

    for (idx, block) in blocks.enumerate() {
        let block_fade = ctx.stream_fade.and_then(|params| {
            if idx + 1 < ctx.stable_block_count {
                // Already-settled prefix blocks before the latest stable boundary no longer need
                // per-frame StreamFade element state or ID allocation.
                None
            } else if idx < ctx.stable_block_count {
                Some(params.with_animate_initial(false))
            } else {
                Some(params)
            }
        });

        column = column.child(render_markdown_block(
            block,
            idx,
            FindSegmentKey::markdown_root(idx),
            block_fade,
            ctx,
            theme,
            pending,
            cx,
        ));
    }

    column.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_markdown_block(
    block: &MarkdownBlock,
    block_idx: usize,
    segment_key: FindSegmentKey,
    fade: Option<StreamFadeBinding<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let chat_size = theme.typography.body_font_size;
    let chat_line_height = px(chat_size * theme.typography.body_line_height);

    match block {
        MarkdownBlock::Heading { level, spans } => {
            let (font_size, top_pad) = match level {
                1 => (chat_size + 5.0, 8.0),
                2 => (chat_size + 3.0, 6.0),
                3 => (chat_size + 1.5, 4.0),
                _ => (chat_size + 0.5, 2.0),
            };

            div()
                .w_full()
                .pt(px(top_pad))
                .text_size(px(font_size))
                .line_height(px(font_size * 1.4))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(render_selectable_spans(
                    spans,
                    font_size,
                    theme.fg_primary,
                    segment_key,
                    fade,
                    ctx,
                    theme,
                    pending.math,
                ))
                .into_any_element()
        }
        MarkdownBlock::Paragraph(spans) => div()
            .w_full()
            .text_size(px(chat_size))
            .line_height(chat_line_height)
            .text_color(theme.fg_primary)
            .child(render_selectable_spans(
                spans,
                chat_size,
                theme.fg_primary,
                segment_key,
                fade,
                ctx,
                theme,
                pending.math,
            ))
            .into_any_element(),
        MarkdownBlock::CodeBlock {
            language,
            code,
            collapsed_preview,
            line_count,
            is_closed,
            content_digest,
            collapsed_digest,
        } => {
            let input = CodeBlockInput {
                language: language.as_ref(),
                code,
                collapsed_preview: collapsed_preview.as_ref(),
                content_digest: *content_digest,
                collapsed_digest: *collapsed_digest,
                line_count: *line_count,
                is_closed: *is_closed,
                block_idx,
                segment_key,
                fade,
            };

            if *is_closed && is_mermaid_language(language.as_ref()) {
                render_mermaid_block(input, ctx, theme, pending, cx)
            } else if *is_closed
                && is_html_language(language.as_ref())
                && ctx.on_html_preview_action.is_some()
            {
                render_html_code_block(input, ctx, theme, pending.highlights, cx)
            } else {
                render_code_block(input, ctx, theme, pending.highlights, cx)
            }
        }
        MarkdownBlock::MathBlock {
            latex,
            line_count,
            is_closed,
            content_digest,
        } => render_math_block(
            latex,
            *line_count,
            *is_closed,
            *content_digest,
            block_idx,
            segment_key,
            fade,
            ctx,
            theme,
            pending,
            cx,
        ),
        MarkdownBlock::List {
            ordered_start,
            items,
        } => {
            let mut list_col = div().flex().flex_col().gap(px(4.0)).w_full().pl(px(4.0));

            for (item_idx, item) in items.iter().enumerate() {
                let marker: AnyElement = if let Some(checked) = item.checked {
                    let icon = if checked {
                        IconName::CircleCheck
                    } else {
                        IconName::Minus
                    };

                    let color = if checked { theme.ok } else { theme.fg_muted };

                    div()
                        .pt(px(3.0))
                        .flex_shrink_0()
                        .child(Icon::new(icon).size(px(14.0)).color(color))
                        .into_any_element()
                } else if let Some(start) = ordered_start {
                    div()
                        .min_w(px(20.0))
                        .flex_shrink_0()
                        .text_size(px(chat_size))
                        .line_height(chat_line_height)
                        .text_color(theme.fg_muted)
                        .child(format!("{}.", start + item_idx as u64))
                        .into_any_element()
                } else {
                    div()
                        .w(px(14.0))
                        .flex_shrink_0()
                        .text_size(px(chat_size))
                        .line_height(chat_line_height)
                        .text_color(theme.fg_muted)
                        .child("•")
                        .into_any_element()
                };

                let mut body = div().flex().flex_col().gap(px(4.0)).flex_1().min_w_0();

                if !item.spans.is_empty() {
                    body = body.child(
                        div()
                            .w_full()
                            .text_size(px(chat_size))
                            .line_height(chat_line_height)
                            .text_color(theme.fg_primary)
                            .child(render_selectable_spans(
                                &item.spans,
                                chat_size,
                                theme.fg_primary,
                                segment_key.list_item_spans(item_idx),
                                fade,
                                ctx,
                                theme,
                                pending.math,
                            )),
                    );
                }

                for (child_idx, child) in item.children.iter().enumerate() {
                    body = body.child(render_markdown_block(
                        child,
                        list_item_child_block_idx(block_idx, item_idx, child_idx),
                        segment_key.list_item_child(item_idx, child_idx),
                        fade,
                        ctx,
                        theme,
                        pending,
                        cx,
                    ));
                }

                list_col = list_col.child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(6.0))
                        .w_full()
                        .child(marker)
                        .child(body),
                );
            }

            list_col.into_any_element()
        }
        MarkdownBlock::BlockQuote(children) => {
            let mut inner = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .pl(px(12.0))
                .border_l_2()
                .border_color(theme.border_strong)
                .text_color(theme.fg_secondary);

            for (idx, child) in children.iter().enumerate() {
                inner = inner.child(render_markdown_block(
                    child,
                    blockquote_child_block_idx(block_idx, idx),
                    segment_key.blockquote_child(idx),
                    fade,
                    ctx,
                    theme,
                    pending,
                    cx,
                ));
            }

            inner.into_any_element()
        }
        MarkdownBlock::Table {
            alignments,
            headers,
            rows,
            col_min_widths_bits,
        } => render_table(
            alignments,
            headers,
            rows,
            col_min_widths_bits,
            block_idx,
            segment_key,
            fade,
            ctx,
            theme,
            pending.math,
            cx,
        ),
        MarkdownBlock::Image {
            alt,
            src,
            src_digest,
            dark_src,
            dark_src_digest,
            light_src,
            light_src_digest,
            href,
            authored_width_px,
            authored_height_px,
        } => render_markdown_image(
            MarkdownImageInput {
                alt,
                src,
                src_digest: *src_digest,
                dark_src: dark_src.as_ref(),
                dark_src_digest: *dark_src_digest,
                light_src: light_src.as_ref(),
                light_src_digest: *light_src_digest,
                authored_width_px: *authored_width_px,
                authored_height_px: *authored_height_px,
            },
            href.as_ref(),
            block_idx,
            ctx,
            theme,
            pending.images,
            cx,
        ),
        MarkdownBlock::Footnotes(items) => {
            render_footnotes(items, block_idx, segment_key, fade, ctx, theme, pending, cx)
        }
        MarkdownBlock::ThematicBreak => div()
            .w_full()
            .h(px(1.0))
            .my(px(4.0))
            .bg(theme.border_subtle)
            .into_any_element(),
    }
}

#[derive(Clone, Copy)]
struct ImageResolveEnv<'a> {
    row_key: &'a str,
    workspace_root: Option<&'a str>,
    is_dark: bool,
    allow_local_file_images: bool,
    auto_load_external_images: bool,
    markdown_view_toggles: Option<&'a HashSet<SharedString>>,
}

#[derive(Clone, Copy)]
struct MarkdownImageInput<'a> {
    alt: &'a SharedString,
    src: &'a SharedString,
    src_digest: Option<ContentDigest>,
    dark_src: Option<&'a SharedString>,
    dark_src_digest: Option<ContentDigest>,
    light_src: Option<&'a SharedString>,
    light_src_digest: Option<ContentDigest>,
    authored_width_px: Option<u32>,
    authored_height_px: Option<u32>,
}

fn select_themed_image_src<'a>(
    input: &MarkdownImageInput<'a>,
    is_dark: bool,
) -> (&'a SharedString, Option<ContentDigest>) {
    let (themed, themed_digest) = if is_dark {
        (input.dark_src, input.dark_src_digest)
    } else {
        (input.light_src, input.light_src_digest)
    };

    if let Some(candidate) = themed
        && !candidate.trim().is_empty()
    {
        return (candidate, themed_digest);
    }

    (input.src, input.src_digest)
}

#[derive(Clone)]
pub(crate) enum ResolvedMarkdownImage {
    Inline(ImageGalleryItem),
    LocalFileLink { path: SharedString },
    ExternalCard { img_url: SharedString },
    Invalid,
}

/// Pre-resolved message-wide lightbox gallery and per-block Markdown image classifications so
/// `render_markdown_image` never resolves or hashes the same image twice in one frame.
pub(crate) struct MessageImageBundle {
    pub gallery: Option<Rc<[ImageGalleryItem]>>,
    pub resolved_blocks: FxHashMap<usize, ResolvedMarkdownImage>,
}

fn resolve_markdown_image(
    env: ImageResolveEnv<'_>,
    block_idx: usize,
    input: MarkdownImageInput<'_>,
) -> ResolvedMarkdownImage {
    let (effective_src, effective_digest) = select_themed_image_src(&input, env.is_dark);

    match classify_markdown_image_shared(effective_src, effective_digest, env.workspace_root) {
        Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile { .. }))
            if !env.allow_local_file_images =>
        {
            ResolvedMarkdownImage::Invalid
        }
        Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile { path }))
            if !is_previewable_image_path(path.as_ref()) =>
        {
            ResolvedMarkdownImage::LocalFileLink { path }
        }
        Some(MarkdownImageTarget::Local(source)) => {
            let alt_opt = (!input.alt.trim().is_empty()).then(|| input.alt.clone());

            ResolvedMarkdownImage::Inline(
                ImageGalleryItem::from_source(source, alt_opt)
                    .with_authored_size(input.authored_width_px, input.authored_height_px),
            )
        }
        Some(MarkdownImageTarget::ExternalUrl(img_url)) => {
            let approved = env.auto_load_external_images
                || env.markdown_view_toggles.is_some_and(|set| {
                    set.contains(&external_image_toggle_key(env.row_key, block_idx))
                });

            if approved {
                let alt_opt = (!input.alt.trim().is_empty()).then(|| input.alt.clone());
                let source = ImageSourceRef::RemoteUrl { url: img_url };

                ResolvedMarkdownImage::Inline(
                    ImageGalleryItem::from_source(source, alt_opt)
                        .with_authored_size(input.authored_width_px, input.authored_height_px),
                )
            } else {
                ResolvedMarkdownImage::ExternalCard { img_url }
            }
        }
        None => ResolvedMarkdownImage::Invalid,
    }
}

/// Collects all renderable inline images across a message's Markdown blocks and trailing response
/// image blobs into a single deduplicated gallery for Lightbox navigation, also caching per-block
/// image resolutions for reuse during the same frame.
///
/// Returns `None` without heap allocation when the message contains no images.
pub(crate) fn collect_message_image_gallery<'a>(
    row_key: &str,
    blocks: impl Iterator<Item = &'a MarkdownBlock>,
    extra_blobs: &[BlobRef],
    workspace_root: Option<&str>,
    is_dark: bool,
    auto_load_external_images: bool,
    markdown_view_toggles: Option<&HashSet<SharedString>>,
) -> Option<MessageImageBundle> {
    let env = ImageResolveEnv {
        row_key,
        workspace_root,
        is_dark,
        allow_local_file_images: true,
        auto_load_external_images,
        markdown_view_toggles,
    };

    let mut items: Vec<ImageGalleryItem> = Vec::new();
    let mut resolved_blocks: FxHashMap<usize, ResolvedMarkdownImage> = FxHashMap::default();

    for (block_idx, block) in blocks.enumerate() {
        collect_block_gallery_images(env, block_idx, block, &mut items, &mut resolved_blocks);
    }

    for blob in extra_blobs {
        let candidate = ImageGalleryItem::from_blob_ref(blob);

        if !items
            .iter()
            .any(|existing| existing.source == candidate.source)
        {
            items.push(candidate);
        }
    }

    if items.is_empty() && resolved_blocks.is_empty() {
        return None;
    }

    Some(MessageImageBundle {
        gallery: (!items.is_empty()).then(|| Rc::from(items)),
        resolved_blocks,
    })
}

fn collect_block_gallery_images(
    env: ImageResolveEnv<'_>,
    block_idx: usize,
    block: &MarkdownBlock,
    out: &mut Vec<ImageGalleryItem>,
    resolved_blocks: &mut FxHashMap<usize, ResolvedMarkdownImage>,
) {
    match block {
        MarkdownBlock::Image {
            alt,
            src,
            src_digest,
            dark_src,
            dark_src_digest,
            light_src,
            light_src_digest,
            authored_width_px,
            authored_height_px,
            ..
        } => {
            let resolved = resolve_markdown_image(
                env,
                block_idx,
                MarkdownImageInput {
                    alt,
                    src,
                    src_digest: *src_digest,
                    dark_src: dark_src.as_ref(),
                    dark_src_digest: *dark_src_digest,
                    light_src: light_src.as_ref(),
                    light_src_digest: *light_src_digest,
                    authored_width_px: *authored_width_px,
                    authored_height_px: *authored_height_px,
                },
            );

            if let ResolvedMarkdownImage::Inline(ref item) = resolved
                && !out.iter().any(|existing| existing.source == item.source)
            {
                out.push(item.clone());
            }

            resolved_blocks.insert(block_idx, resolved);
        }
        MarkdownBlock::BlockQuote(children) => {
            for (idx, child) in children.iter().enumerate() {
                collect_block_gallery_images(
                    env,
                    blockquote_child_block_idx(block_idx, idx),
                    child,
                    out,
                    resolved_blocks,
                );
            }
        }
        MarkdownBlock::List { items, .. } => {
            for (item_idx, item) in items.iter().enumerate() {
                for (child_idx, child) in item.children.iter().enumerate() {
                    collect_block_gallery_images(
                        env,
                        list_item_child_block_idx(block_idx, item_idx, child_idx),
                        child,
                        out,
                        resolved_blocks,
                    );
                }
            }
        }
        MarkdownBlock::Footnotes(notes) => {
            for (item_idx, note) in notes.iter().enumerate() {
                for (child_idx, child) in note.blocks.iter().enumerate() {
                    collect_block_gallery_images(
                        env,
                        footnote_child_block_idx(block_idx, item_idx, child_idx),
                        child,
                        out,
                        resolved_blocks,
                    );
                }
            }
        }
        _ => {}
    }
}

fn render_markdown_image(
    input: MarkdownImageInput<'_>,
    href: Option<&SharedString>,
    block_idx: usize,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_images: &mut Vec<ImageDecodeRequest>,
    cx: &App,
) -> AnyElement {
    let alt = input.alt;

    let resolved = ctx
        .resolved_markdown_images
        .and_then(|map| map.get(&block_idx).cloned())
        .unwrap_or_else(|| {
            resolve_markdown_image(
                ImageResolveEnv {
                    row_key: ctx.row_key,
                    workspace_root: ctx.workspace_root,
                    is_dark: theme.is_dark(),
                    allow_local_file_images: ctx.allow_local_file_images,
                    auto_load_external_images: ctx.auto_load_external_images,
                    markdown_view_toggles: ctx.markdown_view_toggles,
                },
                block_idx,
                input,
            )
        });

    match resolved {
        ResolvedMarkdownImage::Inline(item) => {
            let shared_gallery = ctx.message_image_gallery.as_ref().and_then(|gallery| {
                gallery
                    .iter()
                    .position(|candidate| candidate.source == item.source)
                    .map(|idx| (gallery, idx))
            });

            let items = [item];
            let prefix = format!("{}-md-img-{block_idx}", ctx.row_key);

            let gallery = render_inline_image_gallery(
                &prefix,
                &items,
                520.0,
                360.0,
                InlineImageRenderOpts {
                    media_epoch: ctx.local_media_epoch,
                    shared_gallery,
                    on_context_menu: ctx.on_image_context_menu.as_ref(),
                    on_open_url: ctx.on_open_url.as_ref(),
                },
                pending_images,
                ctx.on_open_image.as_ref(),
                cx,
            );

            let Some(link_href) = href.filter(|url| !url.trim().is_empty()) else {
                return gallery;
            };

            let link_id = SharedString::from(format!("{}-img-link-{block_idx}", ctx.row_key));
            let debug_id = link_id.clone();
            let target_url = link_href.clone();
            let hover_bg = theme.accent_soft;

            let mut link_chip = div()
                .id(link_id)
                .debug_selector(move || debug_id.to_string())
                .flex()
                .items_center()
                .gap(px(5.0))
                .max_w(px(520.0))
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(11.5))
                .text_color(theme.accent)
                .hover(move |s| s.bg(hover_bg))
                .child(
                    Icon::new(IconName::ExternalLink)
                        .size(px(11.5))
                        .color(theme.accent),
                )
                .child(div().min_w_0().truncate().child(target_url.clone()));

            if let Some(on_open_url) = ctx.on_open_url.as_ref().map(Rc::clone) {
                link_chip = attach_stop_prop_click(link_chip, move |window, cx| {
                    on_open_url(target_url.clone(), window, cx);
                });
            }

            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(4.0))
                .w_full()
                .child(gallery)
                .child(link_chip)
                .into_any_element()
        }
        ResolvedMarkdownImage::LocalFileLink { path } => {
            let chip_id = SharedString::from(format!("{}-img-file-{block_idx}", ctx.row_key));
            let debug_id = chip_id.clone();
            let hover_bg = theme.bg_control_hover;

            let label = if alt.trim().is_empty() {
                short_display_path(path.as_ref())
            } else {
                alt.clone()
            };

            let mut chip = div()
                .id(chip_id)
                .debug_selector(move || debug_id.to_string())
                .flex()
                .items_center()
                .gap(px(6.0))
                .max_w(px(480.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .cursor_pointer()
                .text_size(px(12.0))
                .text_color(theme.fg_primary)
                .hover(move |s| s.bg(hover_bg))
                .tooltip(tooltip_text(path.clone()))
                .child(FileIcon::from_path(path.as_ref(), false, false).size(px(13.5)))
                .child(div().min_w_0().truncate().child(label));

            if let Some(link_href) = href.filter(|url| !url.trim().is_empty())
                && let Some(on_open_url) = ctx.on_open_url.as_ref().map(Rc::clone)
            {
                let target_url = link_href.clone();

                chip = attach_stop_prop_click(chip, move |window, cx| {
                    on_open_url(target_url.clone(), window, cx);
                });
            } else if let Some(on_open_file) = ctx.on_open_file.as_ref().map(Rc::clone) {
                let target_path = path.clone();

                chip = attach_stop_prop_click(chip, move |window, cx| {
                    on_open_file(target_path.clone(), window, cx);
                });
            }

            div()
                .flex()
                .items_start()
                .w_full()
                .child(chip)
                .into_any_element()
        }
        ResolvedMarkdownImage::ExternalCard { img_url } => {
            let target_url = href
                .filter(|url| !url.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| img_url.clone());

            let hover_bg = theme.bg_control_hover;
            let card_id = SharedString::from(format!("{}-ext-img-{block_idx}", ctx.row_key));
            let debug_id = card_id.clone();

            let title = if alt.trim().is_empty() {
                tr!(cx, "lightbox.external_image")
            } else {
                alt.clone()
            };

            let action_label = if href.is_some() {
                tr!(cx, "chat.open_link")
            } else {
                tr!(cx, "lightbox.open_external")
            };

            let mut actions = div().flex().items_center().gap(px(8.0)).flex_shrink_0();

            if let Some(on_toggle_view) = ctx.on_toggle_markdown_view.as_ref().map(Rc::clone) {
                let load_btn_id =
                    SharedString::from(format!("{}-ext-img-load-{block_idx}", ctx.row_key));

                let load_debug_id = load_btn_id.clone();
                let toggle_key = external_image_toggle_key(ctx.row_key, block_idx);
                let accent_soft = theme.accent_soft;

                let load_btn = attach_stop_prop_click(
                    div()
                        .id(load_btn_id)
                        .debug_selector(move || load_debug_id.to_string())
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_control)
                        .cursor_pointer()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.accent)
                        .hover(move |s| s.bg(accent_soft))
                        .child(tr!(cx, "lightbox.load_image")),
                    move |window, cx| {
                        on_toggle_view(toggle_key.clone(), window, cx);
                    },
                );

                actions = actions.child(load_btn);
            }

            actions = actions.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .text_color(theme.fg_secondary)
                    .child(action_label)
                    .child(
                        Icon::new(IconName::ExternalLink)
                            .size(px(12.0))
                            .color(theme.fg_muted),
                    ),
            );

            let mut card = div()
                .id(card_id)
                .debug_selector(move || debug_id.to_string())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .max_w(px(520.0))
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .flex_1()
                        .child(
                            Icon::new(IconName::Image)
                                .size(px(15.0))
                                .color(theme.fg_muted),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_primary)
                                        .truncate()
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.fg_muted)
                                        .truncate()
                                        .child(target_url.clone()),
                                ),
                        ),
                )
                .child(actions);

            if let Some(on_open_url) = ctx.on_open_url.as_ref().map(Rc::clone) {
                card = attach_stop_prop_click(card, move |window, cx| {
                    on_open_url(target_url.clone(), window, cx);
                });
            }

            card.into_any_element()
        }
        ResolvedMarkdownImage::Invalid => div().into_any_element(),
    }
}

fn collect_span_links(spans: &StyledSpans) -> Vec<(Range<usize>, SharedString)> {
    spans
        .runs
        .iter()
        .filter_map(|run| match &run.ty {
            InlineSpanType::Link(href) => Some((run.range.clone(), href.clone())),
            _ => None,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_selectable_spans(
    spans: &StyledSpans,
    font_size_px: f32,
    fg_color: Hsla,
    segment_key: FindSegmentKey,
    fade: Option<StreamFadeBinding<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_math: &mut Vec<MathRenderRequest>,
) -> AnyElement {
    let base_highlights = build_span_highlights(spans, theme);

    if !spans.inline_maths.is_empty() {
        let fg_rgba = pack_math_fg_rgba(fg_color, theme);

        let mut resolved_maths = Vec::new();

        for math in &spans.inline_maths {
            if let Some(MathCacheEntry::Ready(rendered)) = peek_or_queue_math(
                &math.latex,
                math.content_digest,
                false,
                font_size_px,
                fg_rgba,
                pending_math,
            ) {
                resolved_maths.push((math.range.clone(), rendered));
            }
        }

        if !resolved_maths.is_empty() {
            let links = collect_span_links(spans);

            let selection = ctx.selection.map(|sel| {
                sel.allocate_text_binding(
                    spans.text.as_ref(),
                    Some(FindSegmentLookup::Full(segment_key)),
                )
            });

            return InlineMathTextElement::new(
                spans.text.clone(),
                base_highlights,
                links,
                resolved_maths,
                selection,
            )
            .into_any_element();
        }
    }

    let Some(sel_ctx) = ctx.selection else {
        return if base_highlights.is_empty() {
            StyledText::new(spans.text.clone()).into_any_element()
        } else {
            StyledText::new(spans.text.clone())
                .with_highlights(base_highlights)
                .into_any_element()
        };
    };

    let links = collect_span_links(spans);

    sel_ctx
        .wrap_streaming_text(
            spans.text.clone(),
            base_highlights,
            links,
            None,
            fade.map(StreamFadeSpec::Auto),
            Some(FindSegmentLookup::Full(segment_key)),
        )
        .into_any_element()
}

pub(super) fn build_span_highlights(
    spans: &StyledSpans,
    theme: &Theme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let text_len = spans.text.len();

    if spans.runs.is_empty() || text_len == 0 {
        return Vec::new();
    }

    let mut styled_runs: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(spans.runs.len());
    let mut non_overlapping_sorted = true;
    let mut prev_end = 0usize;

    for run in &spans.runs {
        let start = run.range.start.min(text_len);
        let end = run.range.end.min(text_len);

        if start >= end || !spans.text.is_char_boundary(start) || !spans.text.is_char_boundary(end)
        {
            continue;
        }

        if start < prev_end {
            non_overlapping_sorted = false;
        }

        prev_end = prev_end.max(end);

        let style = style_for_inline_span(&run.ty, theme);

        styled_runs.push((start..end, style));
    }

    if styled_runs.is_empty() {
        return Vec::new();
    }

    // O(N) fast path for non-overlapping runs (vast majority of markdown paragraphs).
    if non_overlapping_sorted {
        let mut merged: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(styled_runs.len());

        for (range, style) in styled_runs {
            if let Some((last_range, last_style)) = merged.last_mut()
                && last_range.end == range.start
                && *last_style == style
            {
                last_range.end = range.end;
            } else {
                merged.push((range, style));
            }
        }

        return merged;
    }

    // O(N log N) sweep-line merge for overlapping inline runs (e.g. linked inline code + emphasis).
    let mut events: Vec<(usize, bool, usize)> = Vec::with_capacity(styled_runs.len() * 2);

    for (idx, (range, _)) in styled_runs.iter().enumerate() {
        events.push((range.start, true, idx));
        events.push((range.end, false, idx));
    }

    events.sort_unstable_by_key(|&(pos, _, _)| pos);

    let mut active: smallvec::SmallVec<[usize; 8]> = smallvec::SmallVec::new();
    let mut merged: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(styled_runs.len());
    let mut cursor = 0usize;

    while cursor < events.len() {
        let pos = events[cursor].0;

        while cursor < events.len() && events[cursor].0 == pos {
            let (_, is_start, idx) = events[cursor];

            if is_start {
                active.push(idx);
            } else if let Some(slot) = active.iter().position(|&id| id == idx) {
                active.remove(slot);
            }

            cursor += 1;
        }

        if cursor >= events.len() || active.is_empty() {
            continue;
        }

        let next_pos = events[cursor].0;

        if pos >= next_pos {
            continue;
        }

        // Preserve original run precedence order when merging overlapping styles.
        active.sort_unstable();

        let mut combined: Option<HighlightStyle> = None;

        for &idx in &active {
            let style = styled_runs[idx].1;

            combined = Some(match combined {
                None => style,
                Some(prev) => merge_highlight_style(prev, style),
            });
        }

        if let Some(style) = combined {
            if let Some((last_range, last_style)) = merged.last_mut()
                && last_range.end == pos
                && *last_style == style
            {
                last_range.end = next_pos;
            } else {
                merged.push((pos..next_pos, style));
            }
        }
    }

    merged
}

fn style_for_inline_span(ty: &InlineSpanType, theme: &Theme) -> HighlightStyle {
    match ty {
        InlineSpanType::Bold => HighlightStyle {
            font_weight: Some(FontWeight::SEMIBOLD),
            ..HighlightStyle::default()
        },
        InlineSpanType::Italic => HighlightStyle {
            font_style: Some(FontStyle::Italic),
            ..HighlightStyle::default()
        },
        InlineSpanType::BoldItalic => HighlightStyle {
            font_weight: Some(FontWeight::SEMIBOLD),
            font_style: Some(FontStyle::Italic),
            ..HighlightStyle::default()
        },
        InlineSpanType::Code => HighlightStyle {
            color: Some(theme.fg_primary),
            background_color: Some(theme.bg_inline_code),
            ..HighlightStyle::default()
        },
        InlineSpanType::Math => HighlightStyle {
            color: Some(theme.fg_primary),
            font_style: Some(FontStyle::Italic),
            background_color: Some(theme.bg_inline_code),
            ..HighlightStyle::default()
        },
        InlineSpanType::Strikethrough => HighlightStyle {
            color: Some(theme.fg_muted),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(theme.fg_muted),
            }),
            ..HighlightStyle::default()
        },
        InlineSpanType::Link(_) => HighlightStyle {
            color: Some(theme.accent),
            underline: Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(theme.accent.opacity(0.6)),
                wavy: false,
                dashed: false,
            }),
            ..HighlightStyle::default()
        },
        InlineSpanType::FootnoteRef => HighlightStyle {
            color: Some(theme.accent),
            font_weight: Some(FontWeight::MEDIUM),
            ..HighlightStyle::default()
        },
    }
}

fn merge_highlight_style(mut base: HighlightStyle, overlay: HighlightStyle) -> HighlightStyle {
    base.color = overlay.color.or(base.color);
    base.font_weight = overlay.font_weight.or(base.font_weight);
    base.font_style = overlay.font_style.or(base.font_style);
    base.background_color = overlay.background_color.or(base.background_color);
    base.underline = overlay.underline.or(base.underline);
    base.strikethrough = overlay.strikethrough.or(base.strikethrough);
    base.fade_out = overlay.fade_out.or(base.fade_out);

    base
}

#[derive(Clone, Copy)]
struct CodeBlockInput<'a> {
    language: Option<&'a SharedString>,
    code: &'a SharedString,
    collapsed_preview: Option<&'a SharedString>,
    content_digest: ContentDigest,
    collapsed_digest: Option<ContentDigest>,
    line_count: usize,
    is_closed: bool,
    block_idx: usize,
    segment_key: FindSegmentKey,
    fade: Option<StreamFadeBinding<'a>>,
}

fn render_code_block(
    input: CodeBlockInput<'_>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let block_key = code_block_key(ctx.row_key, input.block_idx);

    let lang_label = input
        .language
        .cloned()
        .unwrap_or_else(|| SharedString::from("text"));

    let wrap_btn = render_code_wrap_button(
        SharedString::from(format!("{block_key}-wrap")),
        block_key.clone(),
        false,
        ctx,
        theme,
        cx,
    );

    let copy_btn = render_code_copy_button(
        SharedString::from(format!("{block_key}-copy")),
        input.code.clone(),
        false,
        ctx,
        theme,
        cx,
    );

    let header_actions = render_code_header_actions(wrap_btn, copy_btn);
    let code_body = render_code_body_section(input, "scroll", ctx, theme, pending_highlights, cx);
    let header = render_code_card_header(px(32.0), None, None, lang_label, header_actions, theme);

    render_card_shell(
        theme.bg_code,
        None,
        Some(header),
        code_body.body,
        code_body.footer,
        theme,
    )
}

/// Renders a closed Markdown ```` ```html ```` code block that defaults to syntax-highlighted
/// source code (zero WebView loaded) with a manual `Code | Preview` toggle pill.
fn render_html_code_block(
    input: CodeBlockInput<'_>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let block_idx = input.block_idx;
    let preview_key = SharedString::from(format!("{}-md-html-{block_idx}", ctx.row_key));
    let code_key = code_block_key(ctx.row_key, block_idx);
    let show_preview = ctx.has_view_toggle(&preview_key);

    let lang_label = input
        .language
        .cloned()
        .unwrap_or_else(|| SharedString::new_static("html"));

    let code_tab = render_mode_tab_pill(
        SharedString::from(format!("{preview_key}-tab-code")),
        format!("{}-md-html-code-tab-{block_idx}", ctx.row_key),
        tr!(cx, "html_preview.code_tab"),
        !show_preview,
        show_preview
            .then_some(ctx.on_html_preview_action.as_ref())
            .flatten()
            .map(|cb| {
                let cb = Rc::clone(cb);
                let key = preview_key.clone();

                Rc::new(move |window: &mut Window, cx: &mut App| {
                    cb(HtmlPreviewAction::Close { key: key.clone() }, window, cx);
                }) as ModeTabActivateHandler
            }),
        theme,
    );

    let preview_tab = render_mode_tab_pill(
        SharedString::from(format!("{preview_key}-tab-preview")),
        format!("{}-md-html-preview-tab-{block_idx}", ctx.row_key),
        tr!(cx, "html_preview.preview_tab"),
        show_preview,
        (!show_preview)
            .then_some(ctx.on_html_preview_action.as_ref())
            .flatten()
            .map(|cb| {
                let cb = Rc::clone(cb);
                let key = preview_key.clone();

                let source = HtmlFrameSource::MarkdownCode {
                    title: lang_label.clone(),
                    code: input.code.clone(),
                    initial_height: MARKDOWN_HTML_INITIAL_HEIGHT,
                };

                Rc::new(move |window: &mut Window, cx: &mut App| {
                    cb(
                        HtmlPreviewAction::Open {
                            key: key.clone(),
                            source: source.clone(),
                        },
                        window,
                        cx,
                    );
                }) as ModeTabActivateHandler
            }),
        theme,
    );

    let mode_tabs = render_mode_tab_group(code_tab, preview_tab, theme);

    let copy_btn = render_code_copy_button(
        SharedString::from(format!("{code_key}-copy")),
        input.code.clone(),
        show_preview,
        ctx,
        theme,
        cx,
    );

    let mut right_controls = div().flex().items_center().gap(px(6.0)).child(mode_tabs);

    if show_preview {
        let snapshot = ctx
            .html_preview_owner
            .and_then(|owner_id| peek_html_frame(owner_id, &preview_key, cx));

        let is_ready = snapshot
            .as_ref()
            .is_some_and(|s| matches!(s.phase, HtmlFramePhase::Ready(_)));

        if is_ready && let Some(handler) = ctx.on_html_preview_action.as_ref().map(Rc::clone) {
            let reload_key = preview_key.clone();

            right_controls = right_controls.child(render_header_icon_button(
                SharedString::from(format!("{preview_key}-reload")),
                IconName::RotateCcw,
                tr!(cx, "html_preview.reload"),
                Some(Rc::new(move |window, cx| {
                    handler(
                        HtmlPreviewAction::Reload {
                            key: reload_key.clone(),
                        },
                        window,
                        cx,
                    );
                })),
                theme,
            ));
        }

        right_controls = right_controls.child(copy_btn);

        let retry_source = HtmlFrameSource::MarkdownCode {
            title: lang_label.clone(),
            code: input.code.clone(),
            initial_height: MARKDOWN_HTML_INITIAL_HEIGHT,
        };

        let body = render_html_preview_body(
            &preview_key,
            snapshot,
            MARKDOWN_HTML_INITIAL_HEIGHT as f32,
            retry_source,
            ctx.on_html_preview_action.as_ref(),
            theme,
            cx,
        );

        let header = render_code_card_header(
            px(34.0),
            Some(theme.bg_panel),
            Some((IconName::Globe, theme.accent)),
            lang_label,
            right_controls.into_any_element(),
            theme,
        );

        let non_text = ctx
            .selection
            .map(|sel| sel.reserve_non_text_segment(input.segment_key, input.code.as_ref()));

        return render_non_text_card_shell(
            theme.bg_canvas,
            None,
            Some(header),
            body,
            None,
            non_text,
            theme,
        );
    }

    let wrap_btn = render_code_wrap_button(
        SharedString::from(format!("{code_key}-wrap")),
        code_key.clone(),
        false,
        ctx,
        theme,
        cx,
    );

    right_controls = right_controls.child(render_code_header_actions(wrap_btn, copy_btn));

    let code_body = render_code_body_section(
        CodeBlockInput {
            is_closed: true,
            ..input
        },
        "scroll",
        ctx,
        theme,
        pending_highlights,
        cx,
    );

    let header = render_code_card_header(
        px(34.0),
        None,
        None,
        lang_label,
        right_controls.into_any_element(),
        theme,
    );

    render_card_shell(
        theme.bg_code,
        None,
        Some(header),
        code_body.body,
        code_body.footer,
        theme,
    )
}

fn render_mermaid_block(
    input: CodeBlockInput<'_>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let block_idx = input.block_idx;
    let mermaid_lang = SharedString::new_static("mermaid");

    let mermaid_input = CodeBlockInput {
        language: Some(&mermaid_lang),
        is_closed: true,
        fade: None,
        ..input
    };

    let block_key = SharedString::from(format!("{}-mermaid-{block_idx}", ctx.row_key));
    let show_code = ctx.has_view_toggle(&block_key);

    let cache_entry = if show_code {
        None
    } else {
        peek_or_queue_mermaid(
            input.code,
            Some(input.content_digest),
            theme,
            pending.mermaid,
        )
    };

    if let Some(MermaidCacheEntry::Failed(reason)) = cache_entry {
        return render_fallback_code_card(
            &block_key,
            format!("{}-mermaid-fallback-{block_idx}", ctx.row_key),
            mermaid_input,
            "mermaid-code-scroll",
            tr!(cx, "mermaid.fallback_notice"),
            reason,
            ctx,
            theme,
            pending.highlights,
            cx,
        );
    }

    let title = tr!(cx, "mermaid.title");

    let toggle_to_diagram = render_mode_tab_button(
        SharedString::from(format!("{block_key}-tab-diagram")),
        format!("{}-mermaid-diagram-tab-{block_idx}", ctx.row_key),
        tr!(cx, "mermaid.diagram_tab"),
        !show_code,
        block_key.clone(),
        ctx.on_toggle_markdown_view.as_ref(),
        theme,
    );

    let toggle_to_code = render_mode_tab_button(
        SharedString::from(format!("{block_key}-tab-code")),
        format!("{}-mermaid-code-tab-{block_idx}", ctx.row_key),
        tr!(cx, "mermaid.code_tab"),
        show_code,
        block_key.clone(),
        ctx.on_toggle_markdown_view.as_ref(),
        theme,
    );

    let mode_tabs = render_mode_tab_group(toggle_to_diagram, toggle_to_code, theme);

    let copy_btn = render_code_copy_button(
        SharedString::from(format!("{block_key}-copy")),
        input.code.clone(),
        true,
        ctx,
        theme,
        cx,
    );

    let mut right_controls = div().flex().items_center().gap(px(6.0)).child(mode_tabs);

    if let Some(MermaidCacheEntry::Ready(ref diagram)) = cache_entry {
        let req = MermaidLightboxRequest {
            source: input.code.clone(),
            title: title.clone(),
            diagram: diagram.clone(),
        };

        let on_expand = ctx.on_open_mermaid.as_ref().map(|on_open| {
            let on_open = Rc::clone(on_open);

            Rc::new(move |window: &mut Window, cx: &mut App| {
                on_open(req.clone(), window, cx);
            }) as ModeTabActivateHandler
        });

        right_controls = right_controls.child(render_header_icon_button(
            SharedString::from(format!("{block_key}-expand-lightbox")),
            IconName::ExternalLink,
            tr!(cx, "mermaid.expand"),
            on_expand,
            theme,
        ));
    }

    if show_code
        && let Some(wrap_btn) = render_code_wrap_button(
            SharedString::from(format!("{block_key}-wrap")),
            code_block_key(ctx.row_key, block_idx),
            true,
            ctx,
            theme,
            cx,
        )
    {
        right_controls = right_controls.child(wrap_btn);
    }

    right_controls = right_controls.child(copy_btn);

    let header = render_code_card_header(
        px(34.0),
        Some(theme.bg_panel),
        Some((IconName::Layers, theme.fg_muted)),
        title.clone(),
        right_controls.into_any_element(),
        theme,
    );

    let card_debug_id = format!("{}-mermaid-card-{block_idx}", ctx.row_key);

    if show_code {
        let code_body = render_code_body_section(
            mermaid_input,
            "mermaid-code-scroll",
            ctx,
            theme,
            pending.highlights,
            cx,
        );

        return render_card_shell(
            theme.bg_code,
            Some(card_debug_id),
            Some(header),
            code_body.body,
            code_body.footer,
            theme,
        );
    }

    let non_text = ctx
        .selection
        .map(|sel| sel.reserve_non_text_segment(input.segment_key, input.code.as_ref()));

    let stage_bg = non_text_surface_bg(non_text.as_ref(), theme);

    let stage: AnyElement = match cache_entry {
        Some(MermaidCacheEntry::Ready(diagram)) => {
            let (draw_w, draw_h) = compute_inline_display_size(
                diagram.natural_width,
                diagram.natural_height,
                680.0,
                420.0,
            );

            let req = MermaidLightboxRequest {
                source: input.code.clone(),
                title,
                diagram: diagram.clone(),
            };

            let stage_debug = format!("{}-mermaid-img-{block_idx}", ctx.row_key);

            let mut canvas_box = div()
                .id(SharedString::from(format!("{block_key}-stage")))
                .debug_selector(move || stage_debug.clone())
                .w_full()
                .px(px(16.0))
                .py(px(16.0))
                .flex()
                .items_center()
                .justify_center()
                .bg(stage_bg)
                .cursor_pointer()
                .child(
                    img(Arc::clone(&diagram.render_image))
                        .w(px(draw_w))
                        .h(px(draw_h))
                        .object_fit(ObjectFit::Contain),
                );

            if let Some(on_open) = ctx.on_open_mermaid.as_ref().map(Rc::clone) {
                canvas_box = attach_stop_prop_click(canvas_box, move |window, cx| {
                    on_open(req.clone(), window, cx);
                });
            }

            canvas_box.into_any_element()
        }
        None => div()
            .w_full()
            .h(px(180.0))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .bg(stage_bg)
            .child(Spinner::new().size(px(15.0)).color(theme.fg_muted))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "mermaid.rendering")),
            )
            .into_any_element(),
        Some(MermaidCacheEntry::Failed(_)) => unreachable!("handled above"),
    };

    render_non_text_card_shell(
        theme.bg_panel,
        Some(card_debug_id),
        Some(header),
        stage,
        None,
        non_text,
        theme,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_math_block(
    latex: &SharedString,
    line_count: usize,
    is_closed: bool,
    content_digest: ContentDigest,
    block_idx: usize,
    segment_key: FindSegmentKey,
    fade: Option<StreamFadeBinding<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    if latex.is_empty() {
        return div().into_any_element();
    }

    let block_key = SharedString::from(format!("{}-math-{block_idx}", ctx.row_key));
    let show_source = is_closed && ctx.has_view_toggle(&block_key);

    if !is_closed {
        return render_muted_math_source(
            latex,
            segment_key,
            theme.bg_code,
            px(10.0),
            fade.map(StreamFadeSpec::Auto),
            ctx,
            theme,
        );
    }

    let latex_lang = SharedString::new_static("latex");

    let make_latex_input = || CodeBlockInput {
        language: Some(&latex_lang),
        code: latex,
        collapsed_preview: None,
        content_digest,
        collapsed_digest: None,
        line_count: line_count.max(1),
        is_closed: true,
        block_idx,
        segment_key,
        fade: None,
    };

    if show_source {
        let latex_input = make_latex_input();

        let toggle_to_formula = render_mode_tab_button(
            SharedString::from(format!("{block_key}-tab-formula")),
            format!("{}-math-formula-tab-{block_idx}", ctx.row_key),
            tr!(cx, "math.formula_tab"),
            false,
            block_key.clone(),
            ctx.on_toggle_markdown_view.as_ref(),
            theme,
        );

        let toggle_to_source = render_mode_tab_button(
            SharedString::from(format!("{block_key}-tab-source")),
            format!("{}-math-source-tab-{block_idx}", ctx.row_key),
            tr!(cx, "math.source_tab"),
            true,
            block_key.clone(),
            ctx.on_toggle_markdown_view.as_ref(),
            theme,
        );

        let mode_tabs = render_mode_tab_group(toggle_to_formula, toggle_to_source, theme);

        let wrap_btn = render_code_wrap_button(
            SharedString::from(format!("{block_key}-wrap")),
            code_block_key(ctx.row_key, block_idx),
            true,
            ctx,
            theme,
            cx,
        );

        let copy_btn = render_code_copy_button(
            SharedString::from(format!("{block_key}-copy")),
            latex.clone(),
            true,
            ctx,
            theme,
            cx,
        );

        let mut source_actions = div().flex().items_center().gap(px(6.0)).child(mode_tabs);

        if let Some(wrap_btn) = wrap_btn {
            source_actions = source_actions.child(wrap_btn);
        }

        source_actions = source_actions.child(copy_btn);

        let code_body = render_code_body_section(
            latex_input,
            "math-source-scroll",
            ctx,
            theme,
            pending.highlights,
            cx,
        );

        let header = render_code_card_header(
            px(34.0),
            Some(theme.bg_panel),
            None,
            tr!(cx, "math.title"),
            source_actions.into_any_element(),
            theme,
        );

        return render_card_shell(
            theme.bg_code,
            None,
            Some(header),
            code_body.body,
            code_body.footer,
            theme,
        );
    }

    let math_font_size = (theme.typography.body_font_size * 1.12).clamp(12.0, 28.0);
    let fg_rgba = pack_math_fg_rgba(theme.fg_primary, theme);

    let cache_entry = peek_or_queue_math(
        latex,
        content_digest,
        true,
        math_font_size,
        fg_rgba,
        pending.math,
    );

    match cache_entry {
        Some(MathCacheEntry::Ready(rendered)) => {
            let non_text = ctx
                .selection
                .map(|sel| sel.reserve_non_text_segment(segment_key, latex.as_ref()));

            let border_color = non_text_find_border_color(non_text.as_ref(), theme);
            let card_bg = non_text_surface_bg(non_text.as_ref(), theme);
            let active_rect_out = non_text.and_then(|state| state.active_rect_out);

            let hover_group = SharedString::from(format!("{block_key}-hover"));
            let card_debug_id = format!("{}-math-card-{block_idx}", ctx.row_key);
            let hover_bg = theme.bg_control_hover;
            let hover_fg = theme.fg_primary;

            let mut source_btn = div()
                .id(SharedString::from(format!("{block_key}-to-source")))
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(7.0))
                .rounded(px(6.0))
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                .child(tr!(cx, "math.source_tab"));

            if let Some(on_toggle) = ctx.on_toggle_markdown_view.as_ref().map(Rc::clone) {
                let toggle_key = block_key.clone();

                source_btn = attach_stop_prop_click(source_btn, move |window, cx| {
                    on_toggle(toggle_key.clone(), window, cx);
                });
            }

            let copy_btn = render_code_copy_button(
                SharedString::from(format!("{block_key}-copy")),
                latex.clone(),
                true,
                ctx,
                theme,
                cx,
            );

            let toolbar = div()
                .absolute()
                .top(px(6.0))
                .right(px(8.0))
                .flex()
                .items_center()
                .gap(px(2.0))
                .p(px(2.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .opacity(0.0)
                .group_hover(hover_group.clone(), |s| s.opacity(1.0))
                .child(source_btn)
                .child(copy_btn);

            let mut card = div()
                .group(hover_group)
                .debug_selector(move || card_debug_id.clone())
                .relative()
                .w_full()
                .rounded(px(10.0))
                .border_1()
                .border_color(border_color)
                .bg(card_bg)
                .overflow_hidden()
                .child(
                    HorizontalScrollArea::new(SharedString::from(format!("{block_key}-scroll")))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .min_w_full()
                                .px(px(16.0))
                                .py(px(12.0))
                                .child(
                                    img(Arc::clone(&rendered.render_image))
                                        .w(px(rendered.metrics.width_px))
                                        .h(px(rendered.metrics.height_px))
                                        .flex_shrink_0(),
                                ),
                        ),
                )
                .child(toolbar);

            if let Some(rect_out) = active_rect_out {
                card = card.child(active_find_rect_probe(rect_out));
            }

            card.into_any_element()
        }
        Some(MathCacheEntry::Failed(reason)) => render_fallback_code_card(
            &block_key,
            format!("{}-math-fallback-{block_idx}", ctx.row_key),
            make_latex_input(),
            "math-fallback-scroll",
            tr!(cx, "math.fallback_notice"),
            reason,
            ctx,
            theme,
            pending.highlights,
            cx,
        ),
        None => {
            // Rendering in background: show muted source text without any spinner animation
            // so zero animation frames are scheduled while waiting for the batch to complete.
            render_muted_math_source(
                latex,
                segment_key,
                theme.bg_panel,
                px(12.0),
                None,
                ctx,
                theme,
            )
        }
    }
}

fn non_text_find_border_color(non_text: Option<&NonTextSegmentState>, theme: &Theme) -> Hsla {
    match non_text {
        Some(state) if state.is_active_find => theme.accent,
        Some(state) if state.has_find_match => theme.warn,
        _ => theme.border_subtle,
    }
}

fn non_text_surface_bg(non_text: Option<&NonTextSegmentState>, theme: &Theme) -> Hsla {
    match non_text {
        Some(state) if state.is_selected => theme.accent.opacity(0.14),
        Some(state) if state.is_active_find => theme.accent_soft,
        Some(state) if state.has_find_match => theme.warn_soft,
        _ => theme.bg_panel,
    }
}

fn active_find_rect_probe(rect_out: Rc<Cell<Option<Bounds<Pixels>>>>) -> AnyElement {
    canvas(
        move |bounds, _window, _cx| {
            rect_out.set(Some(bounds));
        },
        |_bounds, _state, _window, _cx| {},
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

fn render_non_text_card_shell(
    bg: Hsla,
    debug_id: Option<String>,
    header: Option<AnyElement>,
    body: AnyElement,
    footer: Option<AnyElement>,
    non_text: Option<NonTextSegmentState>,
    theme: &Theme,
) -> AnyElement {
    let border_color = non_text_find_border_color(non_text.as_ref(), theme);
    let active_rect_out = non_text.and_then(|state| state.active_rect_out);

    let mut card = div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(border_color)
        .bg(bg)
        .overflow_hidden();

    if let Some(debug_id) = debug_id {
        card = card.debug_selector(move || debug_id.clone());
    }

    if let Some(header) = header {
        card = card.child(header);
    }

    card = card.child(body);

    if let Some(footer) = footer {
        card = card.child(footer);
    }

    if let Some(rect_out) = active_rect_out {
        card = card.relative().child(active_find_rect_probe(rect_out));
    }

    card.into_any_element()
}

fn attach_stop_prop_click<E: StatefulInteractiveElement>(
    el: E,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> E {
    el.on_mouse_down(MouseButton::Left, |_, window, cx| {
        window.prevent_default();
        cx.stop_propagation();
    })
    .on_click(move |_event: &ClickEvent, window, cx| {
        cx.stop_propagation();

        on_click(window, cx);
    })
}

fn render_card_shell(
    bg: Hsla,
    debug_id: Option<String>,
    header: Option<AnyElement>,
    body: AnyElement,
    footer: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    render_non_text_card_shell(bg, debug_id, header, body, footer, None, theme)
}

fn render_code_card_header(
    height: Pixels,
    bg: Option<Hsla>,
    leading_icon: Option<(IconName, Hsla)>,
    label: SharedString,
    right_controls: AnyElement,
    theme: &Theme,
) -> AnyElement {
    let label_el = div()
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.fg_muted)
        .child(label);

    let left: AnyElement = if let Some((icon, color)) = leading_icon {
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(Icon::new(icon).size(px(12.5)).color(color))
            .child(label_el)
            .into_any_element()
    } else {
        label_el.into_any_element()
    };

    let mut header = div()
        .flex()
        .items_center()
        .justify_between()
        .h(height)
        .px(px(12.0))
        .border_b_1()
        .border_color(theme.border_subtle);

    if let Some(bg) = bg {
        header = header.bg(bg);
    }

    header.child(left).child(right_controls).into_any_element()
}

fn render_mode_tab_group(first: AnyElement, second: AnyElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(7.0))
        .bg(theme.bg_canvas)
        .border_1()
        .border_color(theme.border_subtle)
        .child(first)
        .child(second)
        .into_any_element()
}

fn render_header_icon_button(
    id: SharedString,
    icon: IconName,
    tooltip: SharedString,
    on_click: Option<ModeTabActivateHandler>,
    theme: &Theme,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;

    let mut btn = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(22.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(tooltip_text(tooltip))
        .child(Icon::new(icon).size(px(12.5)).color(theme.fg_muted));

    if let Some(on_click) = on_click {
        btn = attach_stop_prop_click(btn, move |window, cx| on_click(window, cx));
    }

    btn.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_fallback_code_card(
    block_key: &SharedString,
    fallback_debug: String,
    input: CodeBlockInput<'_>,
    scroll_id_suffix: &str,
    notice: SharedString,
    reason: SharedString,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let wrap_btn = render_code_wrap_button(
        SharedString::from(format!("{block_key}-fallback-wrap")),
        code_block_key(ctx.row_key, input.block_idx),
        true,
        ctx,
        theme,
        cx,
    );

    let copy_btn = render_code_copy_button(
        SharedString::from(format!("{block_key}-fallback-copy")),
        input.code.clone(),
        true,
        ctx,
        theme,
        cx,
    );

    let fallback_actions = render_code_header_actions(wrap_btn, copy_btn);

    let code_body =
        render_code_body_section(input, scroll_id_suffix, ctx, theme, pending_highlights, cx);

    let banner = div()
        .id(SharedString::from(format!("{block_key}-fallback-banner")))
        .debug_selector(move || fallback_debug.clone())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .min_h(px(32.0))
        .px(px(12.0))
        .py(px(4.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .bg(theme.warn_soft)
        .tooltip(tooltip_text(reason))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(12.5))
                        .color(theme.warn),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_secondary)
                        .truncate()
                        .child(notice),
                ),
        )
        .child(fallback_actions)
        .into_any_element();

    render_card_shell(
        theme.bg_code,
        None,
        Some(banner),
        code_body.body,
        code_body.footer,
        theme,
    )
}

fn render_muted_math_source(
    latex: &SharedString,
    segment_key: FindSegmentKey,
    bg: Hsla,
    pad_y: Pixels,
    fade: Option<StreamFadeSpec<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
) -> AnyElement {
    let code_font_size = theme.typography.code_font_size;

    let text_el: AnyElement = if let Some(sel_ctx) = ctx.selection {
        sel_ctx
            .wrap_streaming_text(
                latex.clone(),
                Vec::new(),
                Vec::new(),
                None,
                fade,
                Some(FindSegmentLookup::Full(segment_key)),
            )
            .into_any_element()
    } else {
        StyledText::new(latex.clone()).into_any_element()
    };

    div()
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(bg)
        .px(px(14.0))
        .py(pad_y)
        .font_family(theme.mono_font_family.clone())
        .text_size(px(code_font_size))
        .line_height(px(code_font_size * 1.5))
        .text_color(theme.fg_muted)
        .child(text_el)
        .into_any_element()
}

struct CodeBodySection {
    body: AnyElement,
    footer: Option<AnyElement>,
}

fn render_code_copy_button(
    id: SharedString,
    code_text: SharedString,
    stop_propagation: bool,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;
    let hover_fg = theme.fg_primary;

    let debug_id = id.clone();

    let mut copy_btn = div()
        .id(id)
        .debug_selector(move || debug_id.to_string())
        .flex()
        .items_center()
        .gap(px(4.0))
        .h(px(22.0))
        .px(px(7.0))
        .rounded(px(6.0))
        .text_size(px(11.5))
        .text_color(theme.fg_muted)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .child(
            Icon::new(IconName::Copy)
                .size(px(12.0))
                .color(theme.fg_muted),
        )
        .child(tr!(cx, "chat.copy"));

    if let Some(on_copy) = ctx.on_copy_code.as_ref().map(Rc::clone) {
        copy_btn = copy_btn.on_click(move |_event: &ClickEvent, window, cx| {
            if stop_propagation {
                cx.stop_propagation();
            }

            on_copy(code_text.clone(), window, cx);
        });
    }

    copy_btn.into_any_element()
}

fn render_code_header_actions(wrap_btn: Option<AnyElement>, copy_btn: AnyElement) -> AnyElement {
    let mut actions = div().flex().items_center().gap(px(4.0));

    if let Some(wrap_btn) = wrap_btn {
        actions = actions.child(wrap_btn);
    }

    actions.child(copy_btn).into_any_element()
}

fn render_code_wrap_button(
    id: SharedString,
    block_key: SharedString,
    stop_propagation: bool,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    cx: &App,
) -> Option<AnyElement> {
    let on_toggle = ctx.on_toggle_markdown_view.as_ref().map(Rc::clone)?;
    let is_wrapped = ctx.is_code_block_wrapped(&block_key);
    let debug_id = id.clone();
    let hover_bg = theme.bg_control_hover;

    let icon_color = if is_wrapped {
        theme.fg_primary
    } else {
        theme.fg_muted
    };

    let tooltip = if is_wrapped {
        tr!(cx, "chat.wrap_lines_on")
    } else {
        tr!(cx, "chat.wrap_lines_off")
    };

    let btn = div()
        .id(id)
        .debug_selector(move || debug_id.to_string())
        .flex()
        .items_center()
        .justify_center()
        .w(px(22.0))
        .h(px(22.0))
        .rounded(px(6.0))
        .bg(if is_wrapped {
            theme.bg_control
        } else {
            transparent_black()
        })
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(tooltip_text(tooltip))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
        .on_click(move |_event: &ClickEvent, window, cx| {
            if stop_propagation {
                cx.stop_propagation();
            }

            on_toggle(block_key.clone(), window, cx);
        })
        .child(
            Icon::new(IconName::WrapText)
                .size(px(12.5))
                .color(icon_color),
        );

    Some(btn.into_any_element())
}

type ModeTabActivateHandler = Rc<dyn Fn(&mut Window, &mut App)>;

fn render_mode_tab_pill(
    id: SharedString,
    debug_id: String,
    label: SharedString,
    active: bool,
    on_activate: Option<ModeTabActivateHandler>,
    theme: &Theme,
) -> AnyElement {
    let hover_fg = theme.fg_primary;

    let mut btn = div()
        .id(id)
        .debug_selector(move || debug_id.clone())
        .flex()
        .items_center()
        .gap(px(4.0))
        .h(px(22.0))
        .px(px(8.0))
        .rounded(px(5.0))
        .text_size(px(11.5))
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            theme.fg_primary
        } else {
            theme.fg_muted
        })
        .bg(if active {
            theme.bg_control
        } else {
            transparent_black()
        })
        .cursor_pointer()
        .hover(move |s| s.text_color(hover_fg))
        .child(label);

    if !active && let Some(on_activate) = on_activate {
        btn = attach_stop_prop_click(btn, move |window, cx| on_activate(window, cx));
    }

    btn.into_any_element()
}

fn render_mode_tab_button(
    id: SharedString,
    debug_id: String,
    label: SharedString,
    active: bool,
    block_key: SharedString,
    on_toggle: Option<&CodeBlockActionHandler>,
    theme: &Theme,
) -> AnyElement {
    let on_activate = (!active).then_some(on_toggle).flatten().map(|cb| {
        let cb = Rc::clone(cb);

        Rc::new(move |window: &mut Window, cx: &mut App| {
            cb(block_key.clone(), window, cx);
        }) as ModeTabActivateHandler
    });

    render_mode_tab_pill(id, debug_id, label, active, on_activate, theme)
}

fn render_code_body_section(
    input: CodeBlockInput<'_>,
    scroll_id_suffix: &str,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> CodeBodySection {
    let block_key = code_block_key(ctx.row_key, input.block_idx);
    let is_expanded = ctx.expanded_code_blocks.contains(&block_key);
    let is_wrapped = ctx.is_code_block_wrapped(&block_key);
    let code_font_size = theme.typography.code_font_size;

    let hidden_lines =
        if input.is_closed && !is_expanded && input.line_count > INITIAL_VISIBLE_CODE_LINES {
            input.line_count - INITIAL_VISIBLE_CODE_LINES
        } else {
            0
        };

    let streaming_hidden_lines =
        if !input.is_closed && input.line_count > INITIAL_VISIBLE_CODE_LINES {
            input.line_count - INITIAL_VISIBLE_CODE_LINES
        } else {
            0
        };

    let (visible_code, visible_digest, using_preview): (SharedString, Option<ContentDigest>, bool) =
        if hidden_lines > 0 {
            if let Some(preview) = input.collapsed_preview {
                (preview.clone(), input.collapsed_digest, true)
            } else if let Some(preview) = build_collapsed_code_preview(input.code, input.line_count)
            {
                (preview, None, true)
            } else {
                (input.code.clone(), None, false)
            }
        } else if streaming_hidden_lines > 0 {
            if let Some(tail) = input
                .collapsed_preview
                .cloned()
                .or_else(|| build_streaming_code_tail_preview(input.code, input.line_count))
            {
                (tail, None, true)
            } else {
                (input.code.clone(), None, false)
            }
        } else {
            (
                input.code.clone(),
                input.is_closed.then_some(input.content_digest),
                false,
            )
        };

    let highlighted_runs = peek_or_queue_code_highlight_with_digest(
        input.language,
        &visible_code,
        visible_digest,
        input.is_closed,
        theme,
        pending_highlights,
    );

    let code_fade = (hidden_lines == 0 && streaming_hidden_lines == 0)
        .then_some(input.fade)
        .flatten();

    let find_lookup = if using_preview {
        FindSegmentLookup::Preview(input.segment_key)
    } else {
        FindSegmentLookup::Full(input.segment_key)
    };

    let code_body_el: AnyElement = if let Some(sel_ctx) = ctx.selection {
        sel_ctx
            .wrap_streaming_text_shared(
                visible_code,
                highlighted_runs.as_deref(),
                Vec::new(),
                input.language.cloned(),
                code_fade.map(StreamFadeSpec::Auto),
                Some(find_lookup),
            )
            .into_any_element()
    } else if let Some(runs) = highlighted_runs
        && !runs.is_empty()
    {
        StyledText::new(visible_code)
            .with_highlights(runs.iter().cloned())
            .into_any_element()
    } else {
        StyledText::new(visible_code).into_any_element()
    };

    let scroll_id = SharedString::from(format!("{block_key}-{scroll_id_suffix}"));

    let code_inner = div()
        .px(px(12.0))
        .py(px(10.0))
        .font_family(theme.mono_font_family.clone())
        .text_size(px(code_font_size))
        .line_height(px(code_font_size * 1.55))
        .text_color(theme.fg_primary)
        .child(code_body_el);

    let scroll_body: AnyElement = if is_wrapped {
        code_inner
            .debug_selector(move || scroll_id.to_string())
            .w_full()
            .min_w_0()
            .into_any_element()
    } else {
        HorizontalScrollArea::new(scroll_id.clone())
            .debug_selector(move || scroll_id.to_string())
            .child(code_inner.min_w_full().whitespace_nowrap())
            .into_any_element()
    };

    let body = if streaming_hidden_lines > 0 {
        div()
            .flex()
            .flex_col()
            .w_full()
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(5.0))
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_code)
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(
                        cx,
                        "background_task.earlier_lines_omitted",
                        count = streaming_hidden_lines
                    )),
            )
            .child(scroll_body)
            .into_any_element()
    } else {
        scroll_body
    };

    let footer = if hidden_lines > 0
        || (input.is_closed && is_expanded && input.line_count > INITIAL_VISIBLE_CODE_LINES)
    {
        Some(render_expand_toggle_footer(
            block_key,
            hidden_lines,
            ctx,
            theme,
            cx,
        ))
    } else {
        None
    };

    CodeBodySection { body, footer }
}

fn render_expand_toggle_footer(
    toggle_key: SharedString,
    hidden_count: usize,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let toggle_label = if hidden_count > 0 {
        tr!(cx, "chat.show_more_lines", count = hidden_count)
    } else {
        tr!(cx, "chat.collapse_output")
    };

    let footer_hover_bg = theme.bg_control;

    let mut footer_el = div()
        .id(SharedString::from(format!("{toggle_key}-expand")))
        .flex()
        .items_center()
        .justify_center()
        .h(px(30.0))
        .rounded_b(px(9.0))
        .border_t_1()
        .border_color(theme.border_subtle)
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.fg_secondary)
        .cursor_pointer()
        .hover(move |s| s.bg(footer_hover_bg))
        .child(toggle_label);

    if let Some(on_toggle) = ctx.on_toggle_code_expand.as_ref().map(Rc::clone) {
        footer_el = footer_el.on_click(move |_event: &ClickEvent, window, cx| {
            on_toggle(toggle_key.clone(), window, cx);
        });
    }

    footer_el.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_table(
    alignments: &[TableAlignment],
    headers: &[StyledSpans],
    rows: &[Vec<StyledSpans>],
    col_min_widths_bits: &[u32],
    block_idx: usize,
    segment_key: FindSegmentKey,
    fade: Option<StreamFadeBinding<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_math: &mut Vec<MathRenderRequest>,
    cx: &App,
) -> AnyElement {
    let table_id = SharedString::from(format!("{}-table-scroll-{block_idx}", ctx.row_key));
    let table_key = SharedString::from(format!("{}-table-{block_idx}", ctx.row_key));
    let debug_id = table_key.clone();
    let is_expanded = ctx.expanded_code_blocks.contains(&table_key);

    let hidden_rows = if !is_expanded && rows.len() > INITIAL_VISIBLE_TABLE_ROWS {
        rows.len() - INITIAL_VISIBLE_TABLE_ROWS
    } else {
        0
    };

    let visible_rows = if hidden_rows > 0 {
        &rows[..INITIAL_VISIBLE_TABLE_ROWS]
    } else {
        rows
    };

    let mut header_cells = Vec::with_capacity(headers.len());

    for (col_idx, cell) in headers.iter().enumerate() {
        header_cells.push(render_selectable_spans(
            cell,
            12.5,
            theme.fg_primary,
            segment_key.table_header(col_idx),
            fade,
            ctx,
            theme,
            pending_math,
        ));
    }

    let mut body_rows = Vec::with_capacity(visible_rows.len());

    for (row_idx, row) in visible_rows.iter().enumerate() {
        let mut cells = Vec::with_capacity(row.len());

        for (col_idx, cell) in row.iter().enumerate() {
            cells.push(render_selectable_spans(
                cell,
                13.0,
                theme.fg_primary,
                segment_key.table_cell(row_idx, col_idx),
                fade,
                ctx,
                theme,
                pending_math,
            ));
        }

        body_rows.push(cells);
    }

    let host_widths = ctx
        .table_col_widths
        .and_then(|map| map.get(&table_key))
        .cloned();

    let table_el = ResizableMarkdownTable::new(
        table_id,
        table_key.clone(),
        alignments,
        col_min_widths_bits,
        header_cells,
        body_rows,
        host_widths,
        ctx.on_resize_table_columns.as_ref().map(Rc::clone),
    );

    let footer = if hidden_rows > 0 || (is_expanded && rows.len() > INITIAL_VISIBLE_TABLE_ROWS) {
        Some(render_expand_toggle_footer(
            table_key,
            hidden_rows,
            ctx,
            theme,
            cx,
        ))
    } else {
        None
    };

    render_card_shell(
        theme.bg_panel,
        Some(debug_id.to_string()),
        None,
        table_el.into_any_element(),
        footer,
        theme,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_footnotes(
    items: &[FootnoteItem],
    block_idx: usize,
    segment_key: FindSegmentKey,
    fade: Option<StreamFadeBinding<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let footnote_size = (theme.typography.body_font_size - 1.5).max(11.5);
    let footnote_line_height = px(footnote_size * theme.typography.body_line_height);
    let debug_id = SharedString::from(format!("{}-footnotes-{block_idx}", ctx.row_key));

    let mut container = div()
        .debug_selector(move || debug_id.to_string())
        .flex()
        .flex_col()
        .gap(px(6.0))
        .w_full()
        .mt(px(4.0))
        .pt(px(8.0))
        .border_t_1()
        .border_color(theme.border_subtle);

    for (item_idx, item) in items.iter().enumerate() {
        let mut body = div().flex().flex_col().gap(px(4.0)).flex_1().min_w_0();

        for (child_idx, child) in item.blocks.iter().enumerate() {
            let child_seg_key = segment_key.footnote_child(item_idx, child_idx);

            let child_el = match child {
                MarkdownBlock::Paragraph(spans) => div()
                    .w_full()
                    .text_size(px(footnote_size))
                    .line_height(footnote_line_height)
                    .text_color(theme.fg_secondary)
                    .child(render_selectable_spans(
                        spans,
                        footnote_size,
                        theme.fg_secondary,
                        child_seg_key,
                        fade,
                        ctx,
                        theme,
                        pending.math,
                    ))
                    .into_any_element(),
                other => render_markdown_block(
                    other,
                    footnote_child_block_idx(block_idx, item_idx, child_idx),
                    child_seg_key,
                    fade,
                    ctx,
                    theme,
                    pending,
                    cx,
                ),
            };

            body = body.child(child_el);
        }

        container = container.child(
            div()
                .flex()
                .items_start()
                .gap(px(6.0))
                .w_full()
                .child(
                    div()
                        .min_w(px(20.0))
                        .flex_shrink_0()
                        .text_size(px(footnote_size))
                        .line_height(footnote_line_height)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(format!("{}.", item.label)),
                )
                .child(body),
        );
    }

    container.into_any_element()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use gpui::{Context, Modifiers, Render, TestAppContext, WindowAppearance};
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use parking_lot::Mutex;

    use super::*;
    use crate::html_frame::active_html_webview_count;
    use crate::markdown::parse_markdown_blocks;
    use crate::math::{clear_math_cache, dispatch_math_requests};

    struct MarkdownTestHost {
        blocks: Vec<MarkdownBlock>,
        allow_html_preview: bool,
        copied: Arc<Mutex<Vec<SharedString>>>,
        renders: Rc<Cell<usize>>,
        queued_mermaid: Arc<Mutex<usize>>,
        queued_math: Arc<Mutex<usize>>,
        expanded: HashSet<SharedString>,
        toggles: HashSet<SharedString>,
    }

    impl Render for MarkdownTestHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.renders.set(self.renders.get() + 1);

            let copied = Arc::clone(&self.copied);

            let mut highlights = Vec::new();
            let mut images = Vec::new();
            let mut mermaid = Vec::new();
            let mut math = Vec::new();

            let on_html: Option<HtmlPreviewActionHandler> = self.allow_html_preview.then(|| {
                Rc::new(|_: HtmlPreviewAction, _: &mut Window, _: &mut App| {})
                    as HtmlPreviewActionHandler
            });

            let ctx = MarkdownRenderContext {
                row_key: "r",
                workspace_root: None,
                local_media_epoch: 0,
                allow_local_file_images: true,
                auto_load_external_images: false,
                message_image_gallery: None,
                resolved_markdown_images: None,
                expanded_code_blocks: &self.expanded,
                markdown_view_toggles: Some(&self.toggles),
                table_col_widths: None,
                selection: None,
                stream_fade: None,
                stable_block_count: self.blocks.len(),
                on_copy_code: Some(Rc::new(move |text, _, _| {
                    copied.lock().push(text);
                })),
                on_toggle_code_expand: None,
                on_toggle_markdown_view: None,
                on_resize_table_columns: None,
                on_open_image: None,
                on_image_context_menu: None,
                on_open_mermaid: None,
                on_open_url: None,
                on_open_file: None,
                html_preview_owner: self.allow_html_preview.then(|| cx.entity().entity_id()),
                on_html_preview_action: on_html,
            };

            let mut pending = MarkdownPendingRequests {
                highlights: &mut highlights,
                images: &mut images,
                mermaid: &mut mermaid,
                math: &mut math,
            };

            let el = render_markdown_blocks(&self.blocks, &ctx, &mut pending, cx);

            *self.queued_mermaid.lock() = mermaid.len();
            *self.queued_math.lock() = math.len();

            if !math.is_empty() {
                let weak = cx.entity().downgrade();

                cx.defer(move |cx| dispatch_math_requests(math, weak, cx));
            }

            div().w(px(640.0)).child(el)
        }
    }

    #[gpui::test]
    fn code_card_heights_copy_streaming_redraws_and_secondary_host_preview(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Dark);
            UiLocale::init(cx, ResolvedLocale::En);
            clear_math_cache(cx);
        });

        let md = concat!(
            "```rust\nlet x = 1;\n```\n\n",
            "```html\n<div>hi</div>\n```\n\n",
            "$$\n\\badmacro{1}\n$$\n\n",
            "```html\n<div>streaming"
        );

        let mut blocks = parse_markdown_blocks(md, true);

        blocks.extend(parse_markdown_blocks(
            "```mermaid\nflowchart LR\nA-->B",
            true,
        ));

        blocks.extend(parse_markdown_blocks("$$\n\\frac{1}{2}", true));

        let copied = Arc::new(Mutex::new(Vec::new()));
        let renders = Rc::new(Cell::new(0));
        let queued_mermaid = Arc::new(Mutex::new(0));
        let queued_math = Arc::new(Mutex::new(0));

        let (view, visual_cx) = cx.add_window_view({
            let copied = Arc::clone(&copied);
            let renders = Rc::clone(&renders);
            let queued_mermaid = Arc::clone(&queued_mermaid);
            let queued_math = Arc::clone(&queued_math);

            move |_window, _cx| MarkdownTestHost {
                blocks,
                allow_html_preview: true,
                copied,
                renders,
                queued_mermaid,
                queued_math,
                expanded: HashSet::new(),
                toggles: HashSet::new(),
            }
        });

        visual_cx.run_until_parked();

        // 1. 32px (plain code) vs 34px (closed HTML with tabs) border-box header difference:
        //    with 1px bottom border, centered 22px copy button has top-to-body distance
        //    (31 - 22) / 2 + 22 + 1 = 27.5px vs (33 - 22) / 2 + 22 + 1 = 28.5px.
        let rust_copy = visual_cx.debug_bounds("r-code-0-copy").expect("rust copy");

        let rust_body = visual_cx
            .debug_bounds("r-code-0-scroll")
            .expect("rust body");

        let html_copy = visual_cx.debug_bounds("r-code-1-copy").expect("html copy");

        let html_body = visual_cx
            .debug_bounds("r-code-1-scroll")
            .expect("html body");

        assert_eq!(rust_body.origin.y - rust_copy.origin.y, px(27.5));
        assert_eq!(html_body.origin.y - html_copy.origin.y, px(28.5));
        assert!(visual_cx.debug_bounds("r-md-html-preview-tab-1").is_some());

        // 2. Streaming unclosed HTML/Mermaid/Math blocks stay plain code without native preview or queues.
        assert!(visual_cx.debug_bounds("r-md-html-preview-tab-3").is_none());
        assert!(visual_cx.debug_bounds("r-mermaid-card-4").is_none());
        assert_eq!(*queued_mermaid.lock(), 0);
        assert_eq!(*queued_math.lock(), 0);

        // 3. Copy emits exact original source for plain code, HTML code, and Math fallback.
        let math_copy = visual_cx
            .debug_bounds("r-math-2-fallback-copy")
            .expect("math fallback copy");

        assert!(visual_cx.debug_bounds("r-math-fallback-2").is_some());

        visual_cx.simulate_click(rust_copy.center(), Modifiers::none());
        visual_cx.simulate_click(html_copy.center(), Modifiers::none());
        visual_cx.simulate_click(math_copy.center(), Modifiers::none());
        visual_cx.run_until_parked();

        assert_eq!(
            *copied.lock(),
            vec![
                SharedString::from("let x = 1;"),
                SharedString::from("<div>hi</div>"),
                SharedString::from("\\badmacro{1}"),
            ]
        );

        // 4. Zero extra redraws when idle.
        let settled = renders.get();

        visual_cx.run_until_parked();

        assert_eq!(renders.get(), settled);

        // 5. Secondary host disables native HTML preview: closed HTML falls back to 32px code card.
        view.update(visual_cx, |host, cx| {
            host.allow_html_preview = false;

            cx.notify();
        });

        visual_cx.run_until_parked();

        assert!(visual_cx.debug_bounds("r-md-html-preview-tab-1").is_none());

        let html_copy_sec = visual_cx.debug_bounds("r-code-1-copy").expect("sec copy");
        let html_body_sec = visual_cx.debug_bounds("r-code-1-scroll").expect("sec body");

        assert_eq!(html_body_sec.origin.y - html_copy_sec.origin.y, px(27.5));

        visual_cx.update(|_, cx| {
            assert_eq!(active_html_webview_count(cx), 0);

            clear_math_cache(cx);
        });
    }
}
