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
use nmd_base::id::TranscriptItemId;
use nmd_i18n::tr;
use nmd_protocol::chat::BlobRef;
use nmd_ui::{
    ActiveTheme, FileIcon, HorizontalScrollArea, Icon, IconName, Spinner, StreamFadeBinding,
    StreamFadeSpec, StyledExt, Theme, center_box, h_between, h_flex, h_stack, shrink0_text,
    text_el, tooltip_text, v_flex, v_stack,
};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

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
use crate::markdown::inline_math::InlineMathTextElement;
use crate::markdown::table::{ResizableMarkdownTable, TableColResizeHandler, TableColWidths};
use crate::markdown::{
    FootnoteItem, INITIAL_VISIBLE_CODE_LINES, INITIAL_VISIBLE_TABLE_ROWS, InlineSpanType,
    MarkdownBlock, MarkdownTreeNode, StyledSpans, TableAlignment, blockquote_child_block_idx,
    code_block_key, footnote_child_block_idx, list_item_child_block_idx,
    resolve_visible_code_slice, table_block_key, walk_markdown_block_tree,
};
use crate::math::{MathCacheEntry, MathRenderRequest, pack_math_fg_rgba, peek_or_queue_math};
use crate::mermaid::{
    MermaidCacheEntry, MermaidLightboxRequest, MermaidOpenHandler, MermaidRenderRequest,
    is_mermaid_language, peek_or_queue_mermaid,
};
use crate::selection::{FindSegmentLookup, NonTextSegmentState, SelectionRenderContext};

pub type CodeBlockActionHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

type ModeTabActivateHandler = Rc<dyn Fn(&mut Window, &mut App)>;

pub struct MarkdownRenderContext<'a> {
    pub row_key: &'a str,
    pub workspace_root: Option<&'a str>,
    pub local_media_epoch: u64,
    pub allow_local_file_images: bool,
    pub auto_load_external_images: bool,
    pub message_image_gallery: Option<Rc<[ImageGalleryItem]>>,
    pub(crate) resolved_markdown_images: Option<&'a FxHashMap<usize, ResolvedMarkdownImage>>,
    pub markdown_view_toggles: Option<&'a HashSet<SharedString>>,
    pub table_col_widths: Option<&'a FxHashMap<SharedString, TableColWidths>>,
    pub selection: Option<&'a SelectionRenderContext<'a>>,
    pub stream_fade: Option<StreamFadeBinding<'a, TranscriptItemId>>,
    pub stable_block_count: usize,
    pub on_copy_code: Option<CodeBlockActionHandler>,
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

impl<'a> MarkdownRenderContext<'a> {
    /// Creates a minimal Markdown render context for `row_key`, ready to attach optional toggles,
    /// links, selection, image galleries, and preview handlers via builder methods.
    pub fn new(row_key: &'a str, stable_block_count: usize) -> Self {
        Self {
            row_key,
            workspace_root: None,
            local_media_epoch: 0,
            allow_local_file_images: true,
            auto_load_external_images: false,
            message_image_gallery: None,
            resolved_markdown_images: None,
            markdown_view_toggles: None,
            table_col_widths: None,
            selection: None,
            stream_fade: None,
            stable_block_count,
            on_copy_code: None,
            on_toggle_markdown_view: None,
            on_resize_table_columns: None,
            on_open_image: None,
            on_image_context_menu: None,
            on_open_mermaid: None,
            on_open_url: None,
            on_open_file: None,
            html_preview_owner: None,
            on_html_preview_action: None,
        }
    }

    pub fn workspace_root(mut self, workspace_root: Option<&'a str>) -> Self {
        self.workspace_root = workspace_root;
        self
    }

    pub fn local_media_epoch(mut self, epoch: u64) -> Self {
        self.local_media_epoch = epoch;
        self
    }

    pub fn allow_local_file_images(mut self, allow: bool) -> Self {
        self.allow_local_file_images = allow;
        self
    }

    pub fn auto_load_external_images(mut self, auto_load: bool) -> Self {
        self.auto_load_external_images = auto_load;
        self
    }

    pub(crate) fn message_images(
        mut self,
        gallery: Option<Rc<[ImageGalleryItem]>>,
        resolved: Option<&'a FxHashMap<usize, ResolvedMarkdownImage>>,
    ) -> Self {
        self.message_image_gallery = gallery;
        self.resolved_markdown_images = resolved;
        self
    }

    pub fn view_toggles(
        mut self,
        toggles: Option<&'a HashSet<SharedString>>,
        on_toggle: Option<CodeBlockActionHandler>,
    ) -> Self {
        self.markdown_view_toggles = toggles;
        self.on_toggle_markdown_view = on_toggle;
        self
    }

    pub fn table_columns(
        mut self,
        widths: Option<&'a FxHashMap<SharedString, TableColWidths>>,
        on_resize: Option<TableColResizeHandler>,
    ) -> Self {
        self.table_col_widths = widths;
        self.on_resize_table_columns = on_resize;
        self
    }

    pub fn selection(mut self, selection: Option<&'a SelectionRenderContext<'a>>) -> Self {
        self.selection = selection;
        self
    }

    pub fn stream_fade(mut self, fade: Option<StreamFadeBinding<'a, TranscriptItemId>>) -> Self {
        self.stream_fade = fade;
        self
    }

    pub fn on_copy_code(mut self, handler: Option<CodeBlockActionHandler>) -> Self {
        self.on_copy_code = handler;
        self
    }

    pub fn on_open_url(mut self, handler: Option<CodeBlockActionHandler>) -> Self {
        self.on_open_url = handler;
        self
    }

    pub fn on_open_file(mut self, handler: Option<CodeBlockActionHandler>) -> Self {
        self.on_open_file = handler;
        self
    }

    pub fn image_handlers(
        mut self,
        on_open: Option<ImageOpenHandler>,
        on_context_menu: Option<ImageContextMenuHandler>,
    ) -> Self {
        self.on_open_image = on_open;
        self.on_image_context_menu = on_context_menu;
        self
    }

    pub fn on_open_mermaid(mut self, handler: Option<MermaidOpenHandler>) -> Self {
        self.on_open_mermaid = handler;
        self
    }

    pub fn html_preview(
        mut self,
        owner: Option<EntityId>,
        on_action: Option<HtmlPreviewActionHandler>,
    ) -> Self {
        self.html_preview_owner = owner;
        self.on_html_preview_action = on_action;
        self
    }

    fn has_view_toggle(&self, key: &SharedString) -> bool {
        self.markdown_view_toggles
            .is_some_and(|set| set.contains(key))
    }

    fn is_code_block_wrapped(&self, wrap_key: &SharedString) -> bool {
        !self.has_view_toggle(wrap_key)
    }

    #[cfg(test)]
    pub(super) fn test_empty(
        row_key: &'a str,
        markdown_view_toggles: &'a HashSet<SharedString>,
        stable_block_count: usize,
    ) -> Self {
        Self::new(row_key, stable_block_count).view_toggles(Some(markdown_view_toggles), None)
    }
}

fn code_block_wrap_key(row_key: &str, block_idx: usize) -> SharedString {
    SharedString::from(format!("{row_key}-code-wrap-{block_idx}"))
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
    let mut renderer = MarkdownRenderer {
        ctx,
        theme: cx.theme(),
        pending,
        cx,
    };

    let mut column = v_stack(8.0).w_full();

    for (idx, block) in blocks.enumerate() {
        let block_fade = ctx.stream_fade.and_then(|params| {
            if idx + 1 < ctx.stable_block_count {
                None
            } else if idx < ctx.stable_block_count {
                Some(params.with_animate_initial(false))
            } else {
                Some(params)
            }
        });

        column = column.child(renderer.render_block(
            block,
            idx,
            FindSegmentKey::markdown_root(idx),
            block_fade,
        ));
    }

    column.into_any_element()
}

struct MarkdownRenderer<'a, 'ctx, 'b, 'p> {
    ctx: &'a MarkdownRenderContext<'ctx>,
    theme: &'a Theme,
    pending: &'b mut MarkdownPendingRequests<'p>,
    cx: &'a App,
}

#[derive(Clone, Copy)]
struct CodeBlockInput<'s, 'f> {
    language: Option<&'s SharedString>,
    code: &'s SharedString,
    collapsed_preview: Option<&'s SharedString>,
    content_digest: ContentDigest,
    collapsed_digest: Option<ContentDigest>,
    line_count: usize,
    is_closed: bool,
    block_idx: usize,
    segment_key: FindSegmentKey,
    fade: Option<StreamFadeBinding<'f, TranscriptItemId>>,
}

struct CodeBodySection {
    body: AnyElement,
    footer: Option<AnyElement>,
}

impl<'ctx> MarkdownRenderer<'_, 'ctx, '_, '_> {
    fn render_block(
        &mut self,
        block: &MarkdownBlock,
        block_idx: usize,
        segment_key: FindSegmentKey,
        fade: Option<StreamFadeBinding<'ctx, TranscriptItemId>>,
    ) -> AnyElement {
        let chat_size = self.theme.typography.body_font_size;
        let chat_lh = px(chat_size * self.theme.typography.body_line_height);

        match block {
            MarkdownBlock::Heading { level, spans } => {
                let (font_size, top_pad) = match level {
                    1 => (chat_size + 5.0, 8.0),
                    2 => (chat_size + 3.0, 6.0),
                    3 => (chat_size + 1.5, 4.0),
                    _ => (chat_size + 0.5, 2.0),
                };

                text_el(
                    font_size,
                    self.theme.fg_primary,
                    self.render_spans(spans, font_size, self.theme.fg_primary, segment_key, fade),
                )
                .w_full()
                .pt(px(top_pad))
                .line_height(px(font_size * 1.4))
                .font_weight(FontWeight::SEMIBOLD)
                .into_any_element()
            }
            MarkdownBlock::Paragraph(spans) => self.render_paragraph(
                spans,
                chat_size,
                chat_lh,
                self.theme.fg_primary,
                segment_key,
                fade,
            ),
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
                    self.render_mermaid_block(input)
                } else if *is_closed
                    && is_html_language(language.as_ref())
                    && self.ctx.on_html_preview_action.is_some()
                {
                    self.render_html_code_block(input)
                } else {
                    self.render_code_block(input)
                }
            }
            MarkdownBlock::MathBlock {
                latex,
                line_count,
                is_closed,
                content_digest,
            } => self.render_math_block(
                latex,
                *line_count,
                *is_closed,
                *content_digest,
                block_idx,
                segment_key,
                fade,
            ),
            MarkdownBlock::List {
                ordered_start,
                items,
            } => {
                let mut list_col = v_stack(4.0).w_full().pl(px(4.0));

                for (item_idx, item) in items.iter().enumerate() {
                    let marker: AnyElement = if let Some(checked) = item.checked {
                        let (icon, color) = if checked {
                            (IconName::CircleCheck, self.theme.ok)
                        } else {
                            (IconName::Minus, self.theme.fg_muted)
                        };

                        div()
                            .pt(px(3.0))
                            .flex_shrink_0()
                            .child(Icon::new(icon).size(px(14.0)).color(color))
                            .into_any_element()
                    } else {
                        let base = div()
                            .flex_shrink_0()
                            .text_size(px(chat_size))
                            .line_height(chat_lh)
                            .text_color(self.theme.fg_muted);

                        if let Some(start) = ordered_start {
                            base.min_w(px(20.0))
                                .child(format!("{}.", start + item_idx as u64))
                                .into_any_element()
                        } else {
                            base.w(px(14.0)).child("•").into_any_element()
                        }
                    };

                    let mut body = v_stack(4.0).flex_min_w_0();

                    if !item.spans.is_empty() {
                        body = body.child(self.render_paragraph(
                            &item.spans,
                            chat_size,
                            chat_lh,
                            self.theme.fg_primary,
                            segment_key.list_item_spans(item_idx),
                            fade,
                        ));
                    }

                    for (child_idx, child) in item.children.iter().enumerate() {
                        body = body.child(self.render_block(
                            child,
                            list_item_child_block_idx(block_idx, item_idx, child_idx),
                            segment_key.list_item_child(item_idx, child_idx),
                            fade,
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
                let mut inner = v_stack(6.0)
                    .w_full()
                    .pl(px(12.0))
                    .border_l_2()
                    .border_color(self.theme.border_strong)
                    .text_color(self.theme.fg_secondary);

                for (idx, child) in children.iter().enumerate() {
                    inner = inner.child(self.render_block(
                        child,
                        blockquote_child_block_idx(block_idx, idx),
                        segment_key.blockquote_child(idx),
                        fade,
                    ));
                }

                inner.into_any_element()
            }
            MarkdownBlock::Table {
                alignments,
                headers,
                rows,
                col_min_widths_bits,
            } => self.render_table(
                alignments,
                headers,
                rows,
                col_min_widths_bits,
                block_idx,
                segment_key,
                fade,
            ),
            MarkdownBlock::Image { .. } => self.render_image(block, block_idx),
            MarkdownBlock::Footnotes(items) => {
                self.render_footnotes(items, block_idx, segment_key, fade)
            }
            MarkdownBlock::ThematicBreak => div()
                .w_full()
                .h(px(1.0))
                .my(px(4.0))
                .bg(self.theme.border_subtle)
                .into_any_element(),
        }
    }

    fn render_paragraph(
        &mut self,
        spans: &StyledSpans,
        font_size: f32,
        line_height: Pixels,
        fg_color: Hsla,
        segment_key: FindSegmentKey,
        fade: Option<StreamFadeBinding<'ctx, TranscriptItemId>>,
    ) -> AnyElement {
        text_el(
            font_size,
            fg_color,
            self.render_spans(spans, font_size, fg_color, segment_key, fade),
        )
        .w_full()
        .line_height(line_height)
        .into_any_element()
    }

    fn render_owned_text(
        &self,
        text: SharedString,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        links: Vec<(Range<usize>, SharedString)>,
        fade: Option<StreamFadeSpec<'ctx, TranscriptItemId>>,
        find_lookup: FindSegmentLookup,
    ) -> AnyElement {
        if let Some(sel_ctx) = self.ctx.selection {
            sel_ctx
                .wrap_streaming_text(text, highlights, links, None, fade, Some(find_lookup))
                .into_any_element()
        } else if highlights.is_empty() {
            StyledText::new(text).into_any_element()
        } else {
            StyledText::new(text)
                .with_highlights(highlights)
                .into_any_element()
        }
    }

    fn render_spans(
        &mut self,
        spans: &StyledSpans,
        font_size_px: f32,
        fg_color: Hsla,
        segment_key: FindSegmentKey,
        fade: Option<StreamFadeBinding<'ctx, TranscriptItemId>>,
    ) -> AnyElement {
        let base_highlights = build_span_highlights(spans, self.theme);

        if !spans.inline_maths.is_empty() {
            let fg_rgba = pack_math_fg_rgba(fg_color, self.theme);

            let resolved_maths: Vec<_> = spans
                .inline_maths
                .iter()
                .filter_map(|math| {
                    match peek_or_queue_math(
                        &math.latex,
                        math.content_digest,
                        false,
                        font_size_px,
                        fg_rgba,
                        self.pending.math,
                    ) {
                        Some(MathCacheEntry::Ready(rendered)) => {
                            Some((math.range.clone(), rendered))
                        }
                        _ => None,
                    }
                })
                .collect();

            if !resolved_maths.is_empty() {
                let selection = self.ctx.selection.map(|sel| {
                    sel.allocate_text_binding(
                        spans.text.as_ref(),
                        Some(FindSegmentLookup::Full(segment_key)),
                    )
                });

                return InlineMathTextElement::new(
                    spans.text.clone(),
                    base_highlights,
                    collect_span_links(spans),
                    resolved_maths,
                    selection,
                )
                .into_any_element();
            }
        }

        let links = if self.ctx.selection.is_some() {
            collect_span_links(spans)
        } else {
            Vec::new()
        };

        self.render_owned_text(
            spans.text.clone(),
            base_highlights,
            links,
            fade.map(StreamFadeSpec::Auto),
            FindSegmentLookup::Full(segment_key),
        )
    }

    fn render_image(&mut self, block: &MarkdownBlock, block_idx: usize) -> AnyElement {
        let MarkdownBlock::Image { alt, href, .. } = block else {
            return div().into_any_element();
        };

        let resolved = self
            .ctx
            .resolved_markdown_images
            .and_then(|map| map.get(&block_idx).cloned())
            .unwrap_or_else(|| {
                resolve_markdown_image(
                    ImageResolveEnv {
                        row_key: self.ctx.row_key,
                        workspace_root: self.ctx.workspace_root,
                        is_dark: self.theme.is_dark(),
                        allow_local_file_images: self.ctx.allow_local_file_images,
                        auto_load_external_images: self.ctx.auto_load_external_images,
                        markdown_view_toggles: self.ctx.markdown_view_toggles,
                    },
                    block_idx,
                    block,
                )
            });

        match resolved {
            ResolvedMarkdownImage::Inline(item) => {
                let shared_gallery = self.ctx.message_image_gallery.as_ref().and_then(|g| {
                    g.iter()
                        .position(|c| c.source == item.source)
                        .map(|idx| (g, idx))
                });

                let items = [item];

                let gallery = render_inline_image_gallery(
                    &format!("{}-md-img-{block_idx}", self.ctx.row_key),
                    &items,
                    520.0,
                    360.0,
                    InlineImageRenderOpts {
                        media_epoch: self.ctx.local_media_epoch,
                        shared_gallery,
                        on_context_menu: self.ctx.on_image_context_menu.as_ref(),
                        on_open_url: self.ctx.on_open_url.as_ref(),
                    },
                    self.pending.images,
                    self.ctx.on_open_image.as_ref(),
                    self.cx,
                );

                let Some(link_href) = href.as_ref().filter(|u| !u.trim().is_empty()) else {
                    return gallery;
                };

                let link_id =
                    SharedString::from(format!("{}-img-link-{block_idx}", self.ctx.row_key));
                let debug_id = link_id.clone();
                let hover_bg = self.theme.accent_soft;

                let link_chip = attach_opt_action(
                    h_stack(5.0)
                        .id(link_id)
                        .debug_selector(move || debug_id.to_string())
                        .max_w(px(520.0))
                        .pad_xy(8.0, 3.0)
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .text_size(px(11.5))
                        .text_color(self.theme.accent)
                        .hover(move |s| s.bg(hover_bg))
                        .child(
                            Icon::new(IconName::ExternalLink)
                                .size(px(11.5))
                                .color(self.theme.accent),
                        )
                        .child(div().min_w_0().truncate().child(link_href.clone())),
                    self.ctx.on_open_url.as_ref(),
                    link_href.clone(),
                );

                v_stack(4.0)
                    .items_start()
                    .w_full()
                    .child(gallery)
                    .child(link_chip)
                    .into_any_element()
            }
            ResolvedMarkdownImage::LocalFileLink { path } => {
                let chip_id =
                    SharedString::from(format!("{}-img-file-{block_idx}", self.ctx.row_key));
                let debug_id = chip_id.clone();
                let hover_bg = self.theme.bg_control_hover;

                let label = if alt.trim().is_empty() {
                    short_display_path(path.as_ref())
                } else {
                    alt.clone()
                };

                let mut chip = h_stack(6.0)
                    .id(chip_id)
                    .debug_selector(move || debug_id.to_string())
                    .max_w(px(480.0))
                    .pad_xy(10.0, 5.0)
                    .surface(8.0, self.theme.border_subtle, self.theme.bg_panel)
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .text_color(self.theme.fg_primary)
                    .hover(move |s| s.bg(hover_bg))
                    .tooltip(tooltip_text(path.clone()))
                    .child(FileIcon::from_path(path.as_ref(), false, false).size(px(13.5)))
                    .child(div().min_w_0().truncate().child(label));

                if let Some(link_href) = href.as_ref().filter(|u| !u.trim().is_empty())
                    && self.ctx.on_open_url.is_some()
                {
                    chip =
                        attach_opt_action(chip, self.ctx.on_open_url.as_ref(), link_href.clone());
                } else {
                    chip = attach_opt_action(chip, self.ctx.on_open_file.as_ref(), path);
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
                    .as_ref()
                    .filter(|u| !u.trim().is_empty())
                    .cloned()
                    .unwrap_or(img_url);

                let hover_bg = self.theme.bg_control_hover;
                let card_id =
                    SharedString::from(format!("{}-ext-img-{block_idx}", self.ctx.row_key));
                let debug_id = card_id.clone();

                let title = if alt.trim().is_empty() {
                    tr!(self.cx, "lightbox.external_image")
                } else {
                    alt.clone()
                };

                let action_label = if href.is_some() {
                    tr!(self.cx, "chat.open_link")
                } else {
                    tr!(self.cx, "lightbox.open_external")
                };

                let mut actions = h_stack(8.0).flex_shrink_0();

                if let Some(on_toggle) = self.ctx.on_toggle_markdown_view.as_ref() {
                    let load_id = SharedString::from(format!(
                        "{}-ext-img-load-{block_idx}",
                        self.ctx.row_key
                    ));
                    let load_debug = load_id.clone();
                    let accent_soft = self.theme.accent_soft;

                    actions = actions.child(attach_opt_action(
                        h_stack(4.0)
                            .id(load_id)
                            .debug_selector(move || load_debug.to_string())
                            .pad_xy(8.0, 3.0)
                            .surface(6.0, self.theme.border_subtle, self.theme.bg_control)
                            .cursor_pointer()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(self.theme.accent)
                            .hover(move |s| s.bg(accent_soft))
                            .child(tr!(self.cx, "lightbox.load_image")),
                        Some(on_toggle),
                        external_image_toggle_key(self.ctx.row_key, block_idx),
                    ));
                }

                actions = actions.child(
                    h_stack(4.0)
                        .flex_shrink_0()
                        .text_size(px(11.5))
                        .text_color(self.theme.fg_secondary)
                        .child(action_label)
                        .child(
                            Icon::new(IconName::ExternalLink)
                                .size(px(12.0))
                                .color(self.theme.fg_muted),
                        ),
                );

                attach_opt_action(
                    h_between()
                        .id(card_id)
                        .debug_selector(move || debug_id.to_string())
                        .gap(px(10.0))
                        .max_w(px(520.0))
                        .pad_xy(12.0, 9.0)
                        .surface(10.0, self.theme.border_subtle, self.theme.bg_panel)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .child(
                            h_stack(8.0)
                                .flex_min_w_0()
                                .child(
                                    Icon::new(IconName::Image)
                                        .size(px(15.0))
                                        .color(self.theme.fg_muted),
                                )
                                .child(
                                    v_stack(1.0)
                                        .flex_min_w_0()
                                        .child(
                                            text_el(12.5, self.theme.fg_primary, title)
                                                .font_weight(FontWeight::MEDIUM)
                                                .truncate(),
                                        )
                                        .child(
                                            text_el(11.0, self.theme.fg_muted, target_url.clone())
                                                .truncate(),
                                        ),
                                ),
                        )
                        .child(actions),
                    self.ctx.on_open_url.as_ref(),
                    target_url,
                )
                .into_any_element()
            }
            ResolvedMarkdownImage::Invalid => div().into_any_element(),
        }
    }

    fn render_code_block(&mut self, input: CodeBlockInput<'_, 'ctx>) -> AnyElement {
        let block_key = code_block_key(self.ctx.row_key, input.block_idx);
        let wrap_key = code_block_wrap_key(self.ctx.row_key, input.block_idx);
        let label = input
            .language
            .cloned()
            .unwrap_or_else(|| SharedString::from("text"));

        let right = self.code_actions(
            self.wrap_btn(
                SharedString::from(format!("{block_key}-wrap")),
                wrap_key,
                false,
            ),
            self.copy_btn(
                SharedString::from(format!("{block_key}-copy")),
                input.code.clone(),
                false,
            ),
        );

        self.render_source_card(input, px(32.0), None, None, label, right, "scroll", None)
    }

    fn html_action_cb(&self, action: HtmlPreviewAction) -> Option<ModeTabActivateHandler> {
        self.ctx.on_html_preview_action.as_ref().map(|cb| {
            let cb = Rc::clone(cb);
            Rc::new(move |window: &mut Window, cx: &mut App| cb(action.clone(), window, cx))
                as ModeTabActivateHandler
        })
    }

    fn render_html_code_block(&mut self, input: CodeBlockInput<'_, 'ctx>) -> AnyElement {
        let block_idx = input.block_idx;
        let preview_key = SharedString::from(format!("{}-md-html-{block_idx}", self.ctx.row_key));
        let code_key = code_block_key(self.ctx.row_key, block_idx);
        let show_preview = self.ctx.has_view_toggle(&preview_key);
        let lang_label = input
            .language
            .cloned()
            .unwrap_or_else(|| SharedString::new_static("html"));

        let source = HtmlFrameSource::MarkdownCode {
            title: lang_label.clone(),
            code: input.code.clone(),
            initial_height: MARKDOWN_HTML_INITIAL_HEIGHT,
        };

        let code_tab = self.mode_tab_pill(
            SharedString::from(format!("{preview_key}-tab-code")),
            format!("{}-md-html-code-tab-{block_idx}", self.ctx.row_key),
            tr!(self.cx, "html_preview.code_tab"),
            !show_preview,
            show_preview
                .then(|| {
                    self.html_action_cb(HtmlPreviewAction::Close {
                        key: preview_key.clone(),
                    })
                })
                .flatten(),
        );

        let preview_tab = self.mode_tab_pill(
            SharedString::from(format!("{preview_key}-tab-preview")),
            format!("{}-md-html-preview-tab-{block_idx}", self.ctx.row_key),
            tr!(self.cx, "html_preview.preview_tab"),
            show_preview,
            (!show_preview)
                .then(|| {
                    self.html_action_cb(HtmlPreviewAction::Open {
                        key: preview_key.clone(),
                        source: source.clone(),
                    })
                })
                .flatten(),
        );

        let copy_btn = self.copy_btn(
            SharedString::from(format!("{code_key}-copy")),
            input.code.clone(),
            show_preview,
        );

        let mut right = h_stack(6.0).child(self.mode_tab_group(code_tab, preview_tab));

        if show_preview {
            let snapshot = self
                .ctx
                .html_preview_owner
                .and_then(|owner_id| peek_html_frame(owner_id, &preview_key, self.cx));

            if snapshot
                .as_ref()
                .is_some_and(|s| matches!(s.phase, HtmlFramePhase::Ready(_)))
                && let Some(on_reload) = self.html_action_cb(HtmlPreviewAction::Reload {
                    key: preview_key.clone(),
                })
            {
                right = right.child(self.header_icon_btn(
                    SharedString::from(format!("{preview_key}-reload")),
                    IconName::RotateCcw,
                    tr!(self.cx, "html_preview.reload"),
                    Some(on_reload),
                ));
            }

            let body = render_html_preview_body(
                &preview_key,
                snapshot,
                MARKDOWN_HTML_INITIAL_HEIGHT as f32,
                source,
                self.ctx.on_html_preview_action.as_ref(),
                self.theme,
                self.cx,
            );

            let header = self.code_card_header(
                px(34.0),
                Some(self.theme.bg_panel),
                Some((IconName::Globe, self.theme.accent)),
                lang_label,
                right.child(copy_btn).into_any_element(),
            );

            let non_text = self
                .ctx
                .selection
                .map(|sel| sel.reserve_non_text_segment(input.segment_key, input.code.as_ref()));

            return self.non_text_card_shell(
                self.theme.bg_canvas,
                None,
                Some(header),
                body,
                None,
                non_text,
            );
        }

        let wrap_btn = self.wrap_btn(
            SharedString::from(format!("{code_key}-wrap")),
            code_block_wrap_key(self.ctx.row_key, block_idx),
            false,
        );
        right = right.child(self.code_actions(wrap_btn, copy_btn));

        self.render_source_card(
            CodeBlockInput {
                is_closed: true,
                ..input
            },
            px(34.0),
            None,
            None,
            lang_label,
            right.into_any_element(),
            "scroll",
            None,
        )
    }

    fn render_mermaid_block(&mut self, input: CodeBlockInput<'_, 'ctx>) -> AnyElement {
        let block_idx = input.block_idx;
        let mermaid_lang = SharedString::new_static("mermaid");

        let mermaid_input = CodeBlockInput {
            language: Some(&mermaid_lang),
            is_closed: true,
            fade: None,
            ..input
        };

        let block_key = SharedString::from(format!("{}-mermaid-{block_idx}", self.ctx.row_key));
        let show_code = self.ctx.has_view_toggle(&block_key);

        let cache_entry = (!show_code)
            .then(|| {
                peek_or_queue_mermaid(
                    input.code,
                    Some(input.content_digest),
                    self.theme,
                    self.pending.mermaid,
                )
            })
            .flatten();

        if let Some(MermaidCacheEntry::Failed(reason)) = cache_entry {
            return self.render_fallback_card(
                &block_key,
                format!("{}-mermaid-fallback-{block_idx}", self.ctx.row_key),
                mermaid_input,
                "mermaid-code-scroll",
                tr!(self.cx, "mermaid.fallback_notice"),
                reason,
            );
        }

        let title = tr!(self.cx, "mermaid.title");

        let mut right = h_stack(6.0).child(self.toggle_mode_tabs(
            &block_key,
            (
                "tab-diagram",
                format!("{}-mermaid-diagram-tab-{block_idx}", self.ctx.row_key),
                tr!(self.cx, "mermaid.diagram_tab"),
            ),
            (
                "tab-code",
                format!("{}-mermaid-code-tab-{block_idx}", self.ctx.row_key),
                tr!(self.cx, "mermaid.code_tab"),
            ),
            show_code,
        ));

        if let Some(MermaidCacheEntry::Ready(ref diagram)) = cache_entry {
            let req = MermaidLightboxRequest {
                source: input.code.clone(),
                title: title.clone(),
                diagram: diagram.clone(),
            };

            let on_expand = self.ctx.on_open_mermaid.as_ref().map(|on_open| {
                let on_open = Rc::clone(on_open);
                Rc::new(move |window: &mut Window, cx: &mut App| on_open(req.clone(), window, cx))
                    as ModeTabActivateHandler
            });

            right = right.child(self.header_icon_btn(
                SharedString::from(format!("{block_key}-expand-lightbox")),
                IconName::ExternalLink,
                tr!(self.cx, "mermaid.expand"),
                on_expand,
            ));
        }

        if show_code
            && let Some(wrap_btn) = self.wrap_btn(
                SharedString::from(format!("{block_key}-wrap")),
                code_block_wrap_key(self.ctx.row_key, block_idx),
                true,
            )
        {
            right = right.child(wrap_btn);
        }

        right = right.child(self.copy_btn(
            SharedString::from(format!("{block_key}-copy")),
            input.code.clone(),
            true,
        ));

        let card_debug_id = format!("{}-mermaid-card-{block_idx}", self.ctx.row_key);

        if show_code {
            return self.render_source_card(
                mermaid_input,
                px(34.0),
                Some(self.theme.bg_panel),
                Some((IconName::Layers, self.theme.fg_muted)),
                title,
                right.into_any_element(),
                "mermaid-code-scroll",
                Some(card_debug_id),
            );
        }

        let header = self.code_card_header(
            px(34.0),
            Some(self.theme.bg_panel),
            Some((IconName::Layers, self.theme.fg_muted)),
            title.clone(),
            right.into_any_element(),
        );

        let non_text = self
            .ctx
            .selection
            .map(|sel| sel.reserve_non_text_segment(input.segment_key, input.code.as_ref()));
        let stage_bg = non_text_surface_bg(non_text.as_ref(), self.theme);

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

                let stage_debug = format!("{}-mermaid-img-{block_idx}", self.ctx.row_key);

                let mut canvas_box = h_flex()
                    .id(SharedString::from(format!("{block_key}-stage")))
                    .debug_selector(move || stage_debug.clone())
                    .w_full()
                    .p(px(16.0))
                    .justify_center()
                    .bg(stage_bg)
                    .cursor_pointer()
                    .child(
                        img(Arc::clone(&diagram.render_image))
                            .w(px(draw_w))
                            .h(px(draw_h))
                            .object_fit(ObjectFit::Contain),
                    );

                if let Some(on_open) = self.ctx.on_open_mermaid.as_ref().map(Rc::clone) {
                    canvas_box = attach_stop_prop_click(canvas_box, move |window, cx| {
                        on_open(req.clone(), window, cx);
                    });
                }

                canvas_box.into_any_element()
            }
            None => h_stack(8.0)
                .w_full()
                .h(px(180.0))
                .justify_center()
                .bg(stage_bg)
                .child(Spinner::new().size(px(15.0)).color(self.theme.fg_muted))
                .child(text_el(
                    12.0,
                    self.theme.fg_muted,
                    tr!(self.cx, "mermaid.rendering"),
                ))
                .into_any_element(),
            Some(MermaidCacheEntry::Failed(_)) => unreachable!("handled above"),
        };

        self.non_text_card_shell(
            self.theme.bg_panel,
            Some(card_debug_id),
            Some(header),
            stage,
            None,
            non_text,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_math_block(
        &mut self,
        latex: &SharedString,
        line_count: usize,
        is_closed: bool,
        content_digest: ContentDigest,
        block_idx: usize,
        segment_key: FindSegmentKey,
        fade: Option<StreamFadeBinding<'ctx, TranscriptItemId>>,
    ) -> AnyElement {
        if latex.is_empty() {
            return div().into_any_element();
        }
        if !is_closed {
            return self.render_muted_math_source(
                latex,
                segment_key,
                self.theme.bg_code,
                px(10.0),
                fade.map(StreamFadeSpec::Auto),
            );
        }

        let block_key = SharedString::from(format!("{}-math-{block_idx}", self.ctx.row_key));
        let latex_lang = SharedString::new_static("latex");

        let latex_input = CodeBlockInput {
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

        if self.ctx.has_view_toggle(&block_key) {
            let mut right = h_stack(6.0).child(self.toggle_mode_tabs(
                &block_key,
                (
                    "tab-formula",
                    format!("{}-math-formula-tab-{block_idx}", self.ctx.row_key),
                    tr!(self.cx, "math.formula_tab"),
                ),
                (
                    "tab-source",
                    format!("{}-math-source-tab-{block_idx}", self.ctx.row_key),
                    tr!(self.cx, "math.source_tab"),
                ),
                true,
            ));

            if let Some(wrap_btn) = self.wrap_btn(
                SharedString::from(format!("{block_key}-wrap")),
                code_block_wrap_key(self.ctx.row_key, block_idx),
                true,
            ) {
                right = right.child(wrap_btn);
            }

            right = right.child(self.copy_btn(
                SharedString::from(format!("{block_key}-copy")),
                latex.clone(),
                true,
            ));

            return self.render_source_card(
                latex_input,
                px(34.0),
                Some(self.theme.bg_panel),
                None,
                tr!(self.cx, "math.title"),
                right.into_any_element(),
                "math-source-scroll",
                None,
            );
        }

        let math_font_size = (self.theme.typography.body_font_size * 1.12).clamp(12.0, 28.0);
        let fg_rgba = pack_math_fg_rgba(self.theme.fg_primary, self.theme);

        match peek_or_queue_math(
            latex,
            content_digest,
            true,
            math_font_size,
            fg_rgba,
            self.pending.math,
        ) {
            Some(MathCacheEntry::Ready(rendered)) => {
                let non_text = self
                    .ctx
                    .selection
                    .map(|sel| sel.reserve_non_text_segment(segment_key, latex.as_ref()));
                let border_color = non_text_find_border_color(non_text.as_ref(), self.theme);
                let card_bg = non_text_surface_bg(non_text.as_ref(), self.theme);
                let active_rect_out = non_text.and_then(|s| s.active_rect_out);
                let hover_group = SharedString::from(format!("{block_key}-hover"));
                let card_debug_id = format!("{}-math-card-{block_idx}", self.ctx.row_key);
                let hover_bg = self.theme.bg_control_hover;
                let hover_fg = self.theme.fg_primary;

                let source_btn = attach_opt_action(
                    h_flex()
                        .id(SharedString::from(format!("{block_key}-to-source")))
                        .h(px(22.0))
                        .px(px(7.0))
                        .rounded(px(6.0))
                        .text_size(px(11.5))
                        .text_color(self.theme.fg_muted)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                        .child(tr!(self.cx, "math.source_tab")),
                    self.ctx.on_toggle_markdown_view.as_ref(),
                    block_key.clone(),
                );

                let toolbar = h_stack(2.0)
                    .absolute()
                    .top(px(6.0))
                    .right(px(8.0))
                    .p(px(2.0))
                    .surface(7.0, self.theme.border_subtle, self.theme.bg_panel)
                    .opacity(0.0)
                    .group_hover(hover_group.clone(), |s| s.opacity(1.0))
                    .child(source_btn)
                    .child(self.copy_btn(
                        SharedString::from(format!("{block_key}-copy")),
                        latex.clone(),
                        true,
                    ));

                let mut card = div()
                    .group(hover_group)
                    .debug_selector(move || card_debug_id.clone())
                    .relative()
                    .w_full()
                    .surface(10.0, border_color, card_bg)
                    .overflow_hidden()
                    .child(
                        HorizontalScrollArea::new(SharedString::from(format!(
                            "{block_key}-scroll"
                        )))
                        .child(
                            center_box().min_w_full().pad_xy(16.0, 12.0).child(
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
            Some(MathCacheEntry::Failed(reason)) => self.render_fallback_card(
                &block_key,
                format!("{}-math-fallback-{block_idx}", self.ctx.row_key),
                latex_input,
                "math-fallback-scroll",
                tr!(self.cx, "math.fallback_notice"),
                reason,
            ),
            None => self.render_muted_math_source(
                latex,
                segment_key,
                self.theme.bg_panel,
                px(12.0),
                None,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_source_card(
        &mut self,
        input: CodeBlockInput<'_, 'ctx>,
        header_height: Pixels,
        header_bg: Option<Hsla>,
        leading_icon: Option<(IconName, Hsla)>,
        label: SharedString,
        right_controls: AnyElement,
        scroll_id_suffix: &str,
        debug_id: Option<String>,
    ) -> AnyElement {
        let code_body = self.render_code_body(input, scroll_id_suffix);

        let header = self.code_card_header(
            header_height,
            header_bg,
            leading_icon,
            label,
            right_controls,
        );

        self.non_text_card_shell(
            self.theme.bg_code,
            debug_id,
            Some(header),
            code_body.body,
            code_body.footer,
            None,
        )
    }

    fn render_fallback_card(
        &mut self,
        block_key: &SharedString,
        fallback_debug: String,
        input: CodeBlockInput<'_, 'ctx>,
        scroll_id_suffix: &str,
        notice: SharedString,
        reason: SharedString,
    ) -> AnyElement {
        let actions = self.code_actions(
            self.wrap_btn(
                SharedString::from(format!("{block_key}-fallback-wrap")),
                code_block_wrap_key(self.ctx.row_key, input.block_idx),
                true,
            ),
            self.copy_btn(
                SharedString::from(format!("{block_key}-fallback-copy")),
                input.code.clone(),
                true,
            ),
        );

        let code_body = self.render_code_body(input, scroll_id_suffix);

        let banner = h_between()
            .id(SharedString::from(format!("{block_key}-fallback-banner")))
            .debug_selector(move || fallback_debug.clone())
            .gap(px(8.0))
            .min_h(px(32.0))
            .pad_xy(12.0, 4.0)
            .border_b_1()
            .border_color(self.theme.border_subtle)
            .bg(self.theme.warn_soft)
            .tooltip(tooltip_text(reason))
            .child(
                h_stack(6.0)
                    .min_w_0()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(12.5))
                            .color(self.theme.warn),
                    )
                    .child(
                        text_el(11.5, self.theme.fg_secondary, notice)
                            .font_weight(FontWeight::MEDIUM)
                            .truncate(),
                    ),
            )
            .child(actions)
            .into_any_element();

        self.non_text_card_shell(
            self.theme.bg_code,
            None,
            Some(banner),
            code_body.body,
            code_body.footer,
            None,
        )
    }

    fn render_muted_math_source(
        &self,
        latex: &SharedString,
        segment_key: FindSegmentKey,
        bg: Hsla,
        pad_y: Pixels,
        fade: Option<StreamFadeSpec<'ctx, TranscriptItemId>>,
    ) -> AnyElement {
        let code_font_size = self.theme.typography.code_font_size;

        div()
            .w_full()
            .surface(10.0, self.theme.border_subtle, bg)
            .px(px(14.0))
            .py(pad_y)
            .font_family(self.theme.mono_font_family.clone())
            .text_size(px(code_font_size))
            .line_height(px(code_font_size * 1.5))
            .text_color(self.theme.fg_muted)
            .child(self.render_owned_text(
                latex.clone(),
                Vec::new(),
                Vec::new(),
                fade,
                FindSegmentLookup::Full(segment_key),
            ))
            .into_any_element()
    }

    fn non_text_card_shell(
        &self,
        bg: Hsla,
        debug_id: Option<String>,
        header: Option<AnyElement>,
        body: AnyElement,
        footer: Option<AnyElement>,
        non_text: Option<NonTextSegmentState>,
    ) -> AnyElement {
        let border_color = non_text_find_border_color(non_text.as_ref(), self.theme);
        let active_rect_out = non_text.and_then(|s| s.active_rect_out);

        let mut card = v_flex()
            .w_full()
            .surface(10.0, border_color, bg)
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

    fn code_card_header(
        &self,
        height: Pixels,
        bg: Option<Hsla>,
        leading_icon: Option<(IconName, Hsla)>,
        label: SharedString,
        right_controls: AnyElement,
    ) -> AnyElement {
        let label_el = text_el(11.5, self.theme.fg_muted, label).font_weight(FontWeight::MEDIUM);

        let left: AnyElement = if let Some((icon, color)) = leading_icon {
            h_stack(6.0)
                .child(Icon::new(icon).size(px(12.5)).color(color))
                .child(label_el)
                .into_any_element()
        } else {
            label_el.into_any_element()
        };

        let mut header = h_between()
            .h(height)
            .px(px(12.0))
            .border_b_1()
            .border_color(self.theme.border_subtle);

        if let Some(bg) = bg {
            header = header.bg(bg);
        }

        header.child(left).child(right_controls).into_any_element()
    }

    fn mode_tab_group(&self, first: AnyElement, second: AnyElement) -> AnyElement {
        h_stack(2.0)
            .p(px(2.0))
            .surface(7.0, self.theme.border_subtle, self.theme.bg_canvas)
            .child(first)
            .child(second)
            .into_any_element()
    }

    fn mode_tab_pill(
        &self,
        id: SharedString,
        debug_id: String,
        label: SharedString,
        active: bool,
        on_activate: Option<ModeTabActivateHandler>,
    ) -> AnyElement {
        let hover_fg = self.theme.fg_primary;

        let (weight, fg, bg) = if active {
            (
                FontWeight::MEDIUM,
                self.theme.fg_primary,
                self.theme.bg_control,
            )
        } else {
            (FontWeight::NORMAL, self.theme.fg_muted, transparent_black())
        };

        let mut btn = h_stack(4.0)
            .id(id)
            .debug_selector(move || debug_id.clone())
            .h(px(22.0))
            .px(px(8.0))
            .rounded(px(5.0))
            .text_size(px(11.5))
            .font_weight(weight)
            .text_color(fg)
            .bg(bg)
            .cursor_pointer()
            .hover(move |s| s.text_color(hover_fg))
            .child(label);

        if !active && let Some(on_activate) = on_activate {
            btn = attach_stop_prop_click(btn, move |window, cx| on_activate(window, cx));
        }

        btn.into_any_element()
    }

    fn toggle_mode_tabs(
        &self,
        block_key: &SharedString,
        first: (&str, String, SharedString),
        second: (&str, String, SharedString),
        second_active: bool,
    ) -> AnyElement {
        let make_cb = |active: bool| {
            (!active)
                .then_some(self.ctx.on_toggle_markdown_view.as_ref())
                .flatten()
                .map(|cb| {
                    let cb = Rc::clone(cb);
                    let key = block_key.clone();
                    Rc::new(move |window: &mut Window, cx: &mut App| cb(key.clone(), window, cx))
                        as ModeTabActivateHandler
                })
        };

        let a = self.mode_tab_pill(
            SharedString::from(format!("{block_key}-{}", first.0)),
            first.1,
            first.2,
            !second_active,
            make_cb(!second_active),
        );

        let b = self.mode_tab_pill(
            SharedString::from(format!("{block_key}-{}", second.0)),
            second.1,
            second.2,
            second_active,
            make_cb(second_active),
        );

        self.mode_tab_group(a, b)
    }

    fn header_icon_btn(
        &self,
        id: SharedString,
        icon: IconName,
        tooltip: SharedString,
        on_click: Option<ModeTabActivateHandler>,
    ) -> AnyElement {
        let hover_bg = self.theme.bg_control_hover;

        let mut btn = center_box()
            .id(id)
            .size(px(22.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .tooltip(tooltip_text(tooltip))
            .child(Icon::new(icon).size(px(12.5)).color(self.theme.fg_muted));

        if let Some(on_click) = on_click {
            btn = attach_stop_prop_click(btn, move |window, cx| on_click(window, cx));
        }

        btn.into_any_element()
    }

    fn copy_btn(
        &self,
        id: SharedString,
        code_text: SharedString,
        stop_propagation: bool,
    ) -> AnyElement {
        let hover_bg = self.theme.bg_control_hover;
        let hover_fg = self.theme.fg_primary;
        let debug_id = id.clone();

        let btn = h_stack(4.0)
            .id(id)
            .debug_selector(move || debug_id.to_string())
            .h(px(22.0))
            .px(px(7.0))
            .rounded(px(6.0))
            .text_size(px(11.5))
            .text_color(self.theme.fg_muted)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
            .child(
                Icon::new(IconName::Copy)
                    .size(px(12.0))
                    .color(self.theme.fg_muted),
            )
            .child(tr!(self.cx, "chat.copy"));

        let btn = if let Some(on_copy) = self.ctx.on_copy_code.as_ref().map(Rc::clone) {
            attach_code_click(btn, stop_propagation, move |window, cx| {
                on_copy(code_text.clone(), window, cx);
            })
        } else {
            btn.on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
        };

        btn.into_any_element()
    }

    fn code_actions(&self, wrap_btn: Option<AnyElement>, copy_btn: AnyElement) -> AnyElement {
        let mut actions = h_stack(4.0);
        if let Some(wrap_btn) = wrap_btn {
            actions = actions.child(wrap_btn);
        }
        actions.child(copy_btn).into_any_element()
    }

    fn wrap_btn(
        &self,
        id: SharedString,
        block_key: SharedString,
        stop_propagation: bool,
    ) -> Option<AnyElement> {
        let on_toggle = self.ctx.on_toggle_markdown_view.as_ref().map(Rc::clone)?;
        let is_wrapped = self.ctx.is_code_block_wrapped(&block_key);
        let debug_id = id.clone();
        let hover_bg = self.theme.bg_control_hover;

        let (icon_color, bg, tooltip) = if is_wrapped {
            (
                self.theme.fg_primary,
                self.theme.bg_control,
                tr!(self.cx, "chat.wrap_lines_on"),
            )
        } else {
            (
                self.theme.fg_muted,
                transparent_black(),
                tr!(self.cx, "chat.wrap_lines_off"),
            )
        };

        Some(
            attach_code_click(
                h_flex()
                    .id(id)
                    .debug_selector(move || debug_id.to_string())
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .bg(bg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .tooltip(tooltip_text(tooltip))
                    .child(
                        Icon::new(IconName::WrapText)
                            .size(px(12.5))
                            .color(icon_color),
                    ),
                stop_propagation,
                move |window, cx| on_toggle(block_key.clone(), window, cx),
            )
            .into_any_element(),
        )
    }

    fn render_code_body(
        &mut self,
        input: CodeBlockInput<'_, 'ctx>,
        scroll_id_suffix: &str,
    ) -> CodeBodySection {
        let block_key = code_block_key(self.ctx.row_key, input.block_idx);
        let wrap_key = code_block_wrap_key(self.ctx.row_key, input.block_idx);
        let is_expanded = self.ctx.has_view_toggle(&block_key);
        let is_wrapped = self.ctx.is_code_block_wrapped(&wrap_key);
        let code_font_size = self.theme.typography.code_font_size;

        let slice = resolve_visible_code_slice(
            input.code,
            input.collapsed_preview,
            input.content_digest,
            input.collapsed_digest,
            input.line_count,
            input.is_closed,
            is_expanded,
        );

        let highlighted_runs = peek_or_queue_code_highlight_with_digest(
            input.language,
            &slice.text,
            slice.digest,
            input.is_closed,
            self.theme,
            self.pending.highlights,
        );

        let code_fade = (slice.hidden_lines == 0 && slice.streaming_hidden_lines == 0)
            .then_some(input.fade)
            .flatten();

        let find_lookup = if slice.using_preview {
            FindSegmentLookup::Preview(input.segment_key)
        } else {
            FindSegmentLookup::Full(input.segment_key)
        };

        let code_body_el: AnyElement = if let Some(sel_ctx) = self.ctx.selection {
            sel_ctx
                .wrap_streaming_text_shared(
                    slice.text,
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
            StyledText::new(slice.text)
                .with_highlights(runs.iter().cloned())
                .into_any_element()
        } else {
            StyledText::new(slice.text).into_any_element()
        };

        let scroll_id = SharedString::from(format!("{block_key}-{scroll_id_suffix}"));

        let code_inner = div()
            .pad_xy(12.0, 10.0)
            .font_family(self.theme.mono_font_family.clone())
            .text_size(px(code_font_size))
            .line_height(px(code_font_size * 1.55))
            .text_color(self.theme.fg_primary)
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

        let body = if slice.streaming_hidden_lines > 0 {
            v_flex()
                .w_full()
                .child(
                    div()
                        .w_full()
                        .pad_xy(12.0, 5.0)
                        .border_b_1()
                        .border_color(self.theme.border_subtle)
                        .bg(self.theme.bg_code)
                        .text_size(px(11.0))
                        .text_color(self.theme.fg_muted)
                        .child(tr!(
                            self.cx,
                            "background_task.earlier_lines_omitted",
                            count = slice.streaming_hidden_lines
                        )),
                )
                .child(scroll_body)
                .into_any_element()
        } else {
            scroll_body
        };

        let footer = (slice.hidden_lines > 0
            || (input.is_closed && is_expanded && input.line_count > INITIAL_VISIBLE_CODE_LINES))
            .then(|| self.expand_toggle_footer(block_key, slice.hidden_lines));

        CodeBodySection { body, footer }
    }

    fn expand_toggle_footer(&self, toggle_key: SharedString, hidden_count: usize) -> AnyElement {
        let toggle_label = if hidden_count > 0 {
            tr!(self.cx, "chat.show_more_lines", count = hidden_count)
        } else {
            tr!(self.cx, "chat.collapse_output")
        };

        let hover_bg = self.theme.bg_control;

        let mut footer_el = center_box()
            .id(SharedString::from(format!("{toggle_key}-expand")))
            .h(px(30.0))
            .rounded_b(px(9.0))
            .border_t_1()
            .border_color(self.theme.border_subtle)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(self.theme.fg_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(toggle_label);

        if let Some(on_toggle) = self.ctx.on_toggle_markdown_view.as_ref().map(Rc::clone) {
            footer_el = footer_el.on_click(move |_event: &ClickEvent, window, cx| {
                on_toggle(toggle_key.clone(), window, cx);
            });
        }

        footer_el.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_table(
        &mut self,
        alignments: &[TableAlignment],
        headers: &[StyledSpans],
        rows: &[Vec<StyledSpans>],
        col_min_widths_bits: &[u32],
        block_idx: usize,
        segment_key: FindSegmentKey,
        fade: Option<StreamFadeBinding<'ctx, TranscriptItemId>>,
    ) -> AnyElement {
        let table_id = SharedString::from(format!("{}-table-scroll-{block_idx}", self.ctx.row_key));
        let table_key = table_block_key(self.ctx.row_key, block_idx);
        let debug_id = table_key.to_string();
        let is_expanded = self.ctx.has_view_toggle(&table_key);

        let hidden_rows = if !is_expanded {
            rows.len().saturating_sub(INITIAL_VISIBLE_TABLE_ROWS)
        } else {
            0
        };

        let visible_rows = if hidden_rows > 0 {
            &rows[..INITIAL_VISIBLE_TABLE_ROWS]
        } else {
            rows
        };

        let fg = self.theme.fg_primary;

        let header_cells: Vec<AnyElement> = headers
            .iter()
            .enumerate()
            .map(|(c, cell)| self.render_spans(cell, 12.5, fg, segment_key.table_header(c), fade))
            .collect();

        let body_rows: Vec<Vec<AnyElement>> = visible_rows
            .iter()
            .enumerate()
            .map(|(r, row)| {
                row.iter()
                    .enumerate()
                    .map(|(c, cell)| {
                        self.render_spans(cell, 13.0, fg, segment_key.table_cell(r, c), fade)
                    })
                    .collect()
            })
            .collect();

        let host_widths = self
            .ctx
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
            self.ctx.on_resize_table_columns.as_ref().map(Rc::clone),
        );

        let footer = (hidden_rows > 0 || (is_expanded && rows.len() > INITIAL_VISIBLE_TABLE_ROWS))
            .then(|| self.expand_toggle_footer(table_key, hidden_rows));

        self.non_text_card_shell(
            self.theme.bg_panel,
            Some(debug_id),
            None,
            table_el.into_any_element(),
            footer,
            None,
        )
    }

    fn render_footnotes(
        &mut self,
        items: &[FootnoteItem],
        block_idx: usize,
        segment_key: FindSegmentKey,
        fade: Option<StreamFadeBinding<'ctx, TranscriptItemId>>,
    ) -> AnyElement {
        let footnote_size = (self.theme.typography.body_font_size - 1.5).max(11.5);
        let footnote_lh = px(footnote_size * self.theme.typography.body_line_height);
        let debug_id = SharedString::from(format!("{}-footnotes-{block_idx}", self.ctx.row_key));

        let mut container = v_stack(6.0)
            .debug_selector(move || debug_id.to_string())
            .w_full()
            .mt(px(4.0))
            .pt(px(8.0))
            .border_t_1()
            .border_color(self.theme.border_subtle);

        for (item_idx, item) in items.iter().enumerate() {
            let mut body = v_stack(4.0).flex_min_w_0();

            for (child_idx, child) in item.blocks.iter().enumerate() {
                let child_seg_key = segment_key.footnote_child(item_idx, child_idx);

                let child_el = match child {
                    MarkdownBlock::Paragraph(spans) => self.render_paragraph(
                        spans,
                        footnote_size,
                        footnote_lh,
                        self.theme.fg_secondary,
                        child_seg_key,
                        fade,
                    ),
                    other => self.render_block(
                        other,
                        footnote_child_block_idx(block_idx, item_idx, child_idx),
                        child_seg_key,
                        fade,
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
                        shrink0_text(
                            footnote_size,
                            self.theme.fg_muted,
                            format!("{}.", item.label),
                        )
                        .min_w(px(20.0))
                        .line_height(footnote_lh)
                        .font_weight(FontWeight::MEDIUM),
                    )
                    .child(body),
            );
        }

        container.into_any_element()
    }
}

fn external_image_toggle_key(row_key: &str, block_idx: usize) -> SharedString {
    SharedString::from(format!("{row_key}-ext-img-{block_idx}"))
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
    block: &MarkdownBlock,
) -> ResolvedMarkdownImage {
    let MarkdownBlock::Image {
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
    } = block
    else {
        return ResolvedMarkdownImage::Invalid;
    };

    let (themed, themed_digest) = if env.is_dark {
        (dark_src.as_ref(), *dark_src_digest)
    } else {
        (light_src.as_ref(), *light_src_digest)
    };

    let (effective_src, effective_digest) = match themed {
        Some(c) if !c.trim().is_empty() => (c, themed_digest),
        _ => (src, *src_digest),
    };

    let make_inline = |source: ImageSourceRef| {
        let alt_opt = (!alt.trim().is_empty()).then(|| alt.clone());
        ResolvedMarkdownImage::Inline(
            ImageGalleryItem::from_source(source, alt_opt)
                .with_authored_size(*authored_width_px, *authored_height_px),
        )
    };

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
        Some(MarkdownImageTarget::Local(source)) => make_inline(source),
        Some(MarkdownImageTarget::ExternalUrl(img_url)) => {
            let approved = env.auto_load_external_images
                || env.markdown_view_toggles.is_some_and(|set| {
                    set.contains(&external_image_toggle_key(env.row_key, block_idx))
                });

            if approved {
                make_inline(ImageSourceRef::RemoteUrl { url: img_url })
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
        walk_markdown_block_tree(
            block,
            block_idx,
            FindSegmentKey::markdown_root(block_idx),
            &mut |node| {
                if let MarkdownTreeNode::Image { block_idx, block } = node {
                    let resolved = resolve_markdown_image(env, block_idx, block);

                    if let ResolvedMarkdownImage::Inline(ref item) = resolved
                        && !items.iter().any(|existing| existing.source == item.source)
                    {
                        items.push(item.clone());
                    }

                    resolved_blocks.insert(block_idx, resolved);
                }
            },
        );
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

fn push_merged_highlight(
    merged: &mut Vec<(Range<usize>, HighlightStyle)>,
    range: Range<usize>,
    style: HighlightStyle,
) {
    if let Some((last_range, last_style)) = merged.last_mut()
        && last_range.end == range.start
        && *last_style == style
    {
        last_range.end = range.end;
    } else {
        merged.push((range, style));
    }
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

        non_overlapping_sorted &= start >= prev_end;
        prev_end = prev_end.max(end);
        styled_runs.push((start..end, style_for_inline_span(&run.ty, theme)));
    }

    if styled_runs.is_empty() {
        return Vec::new();
    }

    let mut merged: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(styled_runs.len());

    if non_overlapping_sorted {
        for (range, style) in styled_runs {
            push_merged_highlight(&mut merged, range, style);
        }
        return merged;
    }

    let mut events: Vec<(usize, bool, usize)> = Vec::with_capacity(styled_runs.len() * 2);

    for (idx, (range, _)) in styled_runs.iter().enumerate() {
        events.push((range.start, true, idx));
        events.push((range.end, false, idx));
    }

    events.sort_unstable_by_key(|&(pos, _, _)| pos);

    let mut active: SmallVec<[usize; 8]> = SmallVec::new();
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

        if pos < next_pos {
            active.sort_unstable();

            if let Some(style) = active
                .iter()
                .map(|&idx| styled_runs[idx].1)
                .reduce(merge_highlight_style)
            {
                push_merged_highlight(&mut merged, pos..next_pos, style);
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

fn non_text_find_border_color(non_text: Option<&NonTextSegmentState>, theme: &Theme) -> Hsla {
    match non_text {
        Some(s) if s.is_active_find => theme.accent,
        Some(s) if s.has_find_match => theme.warn,
        _ => theme.border_subtle,
    }
}

fn non_text_surface_bg(non_text: Option<&NonTextSegmentState>, theme: &Theme) -> Hsla {
    match non_text {
        Some(s) if s.is_selected => theme.accent.opacity(0.14),
        Some(s) if s.is_active_find => theme.accent_soft,
        Some(s) if s.has_find_match => theme.warn_soft,
        _ => theme.bg_panel,
    }
}

fn active_find_rect_probe(rect_out: Rc<Cell<Option<Bounds<Pixels>>>>) -> AnyElement {
    canvas(
        move |bounds, _window, _cx| rect_out.set(Some(bounds)),
        |_bounds, _state, _window, _cx| {},
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

fn attach_code_click<E: StatefulInteractiveElement>(
    el: E,
    stop_click_propagation: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> E {
    el.on_mouse_down(MouseButton::Left, |_, window, cx| {
        window.prevent_default();
        cx.stop_propagation();
    })
    .on_click(move |_event: &ClickEvent, window, cx| {
        if stop_click_propagation {
            cx.stop_propagation();
        }
        on_click(window, cx);
    })
}

fn attach_stop_prop_click<E: StatefulInteractiveElement>(
    el: E,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> E {
    attach_code_click(el, true, on_click)
}

fn attach_opt_action<E: StatefulInteractiveElement>(
    el: E,
    handler: Option<&CodeBlockActionHandler>,
    payload: SharedString,
) -> E {
    let Some(cb) = handler.map(Rc::clone) else {
        return el;
    };
    attach_stop_prop_click(el, move |window, cx| cb(payload.clone(), window, cx))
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

            let mut ctx = MarkdownRenderContext::test_empty("r", &self.toggles, self.blocks.len())
                .on_copy_code(Some(Rc::new(move |text, _, _| copied.lock().push(text))));

            if self.allow_html_preview {
                ctx.html_preview_owner = Some(cx.entity().entity_id());
                ctx.on_html_preview_action = Some(Rc::new(
                    |_: HtmlPreviewAction, _: &mut Window, _: &mut App| {},
                ));
            }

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
            UiLocale::set(cx, ResolvedLocale::En);
            clear_math_cache(cx);
        });

        let mut blocks = parse_markdown_blocks(
            concat!(
                "```rust\nlet x = 1;\n```\n\n",
                "```html\n<div>hi</div>\n```\n\n",
                "$$\n\\badmacro{1}\n$$\n\n",
                "```html\n<div>streaming"
            ),
            true,
        );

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
            let (copied, renders, queued_mermaid, queued_math) = (
                Arc::clone(&copied),
                Rc::clone(&renders),
                Arc::clone(&queued_mermaid),
                Arc::clone(&queued_math),
            );

            move |_window, _cx| MarkdownTestHost {
                blocks,
                allow_html_preview: true,
                copied,
                renders,
                queued_mermaid,
                queued_math,
                toggles: HashSet::new(),
            }
        });
        visual_cx.run_until_parked();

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

        assert!(visual_cx.debug_bounds("r-md-html-preview-tab-3").is_none());
        assert!(visual_cx.debug_bounds("r-mermaid-card-4").is_none());
        assert_eq!(*queued_mermaid.lock(), 0);
        assert_eq!(*queued_math.lock(), 0);

        let math_copy = visual_cx
            .debug_bounds("r-math-2-fallback-copy")
            .expect("math fallback copy");
        assert!(visual_cx.debug_bounds("r-math-fallback-2").is_some());

        for pt in [rust_copy.center(), html_copy.center(), math_copy.center()] {
            visual_cx.simulate_click(pt, Modifiers::none());
        }

        visual_cx.run_until_parked();

        assert_eq!(
            *copied.lock(),
            vec![
                SharedString::from("let x = 1;"),
                SharedString::from("<div>hi</div>"),
                SharedString::from("\\badmacro{1}"),
            ]
        );

        let settled = renders.get();
        visual_cx.run_until_parked();
        assert_eq!(renders.get(), settled);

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
