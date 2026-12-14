//! GPUI Markdown block renderer for headings, paragraphs, code/Mermaid blocks, tables, and footnotes.

use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, FontStyle, FontWeight, HighlightStyle, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, SharedString, StatefulInteractiveElement,
    StrikethroughStyle, Styled, StyledImage, StyledText, UnderlineStyle, Window, div, img, px,
    transparent_black,
};
use nmd_i18n::tr;
use nmd_ui::{ActiveTheme, Icon, IconName, Spinner, Theme, tooltip_text};

use super::parser::{build_collapsed_code_preview, build_streaming_code_tail_preview};
use super::{
    FootnoteItem, INITIAL_VISIBLE_CODE_LINES, INITIAL_VISIBLE_TABLE_ROWS, InlineSpanKind,
    MarkdownBlock, StyledSpans, TableAlignment, blockquote_child_block_idx,
    footnote_child_block_idx, list_item_child_block_idx,
};
use crate::cache_util::ContentDigest;
use crate::highlight::{HighlightRequest, peek_or_queue_code_highlight_with_digest};
use crate::image_cache::{
    ImageDecodeRequest, ImageGalleryItem, ImageOpenHandler, MarkdownImageTarget,
    classify_markdown_image_src, compute_inline_display_size, render_inline_image_gallery,
};
use crate::mermaid::{
    MermaidCacheEntry, MermaidLightboxRequest, MermaidOpenHandler, MermaidRenderRequest,
    is_mermaid_language, peek_or_queue_mermaid,
};
use crate::selection::SelectionRenderContext;
use crate::stream_fade::{StreamFadeBinding, StreamFadeSpec};

pub type CodeBlockActionHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub struct MarkdownRenderContext<'a> {
    pub row_key: &'a str,
    pub workspace_root: Option<&'a str>,
    pub expanded_code_blocks: &'a HashSet<SharedString>,
    pub mermaid_code_blocks: &'a HashSet<SharedString>,
    pub selection: Option<&'a SelectionRenderContext<'a>>,
    pub stream_fade: Option<StreamFadeBinding<'a>>,
    pub stable_block_count: usize,
    pub on_copy_code: Option<CodeBlockActionHandler>,
    pub on_toggle_code_expand: Option<CodeBlockActionHandler>,
    pub on_toggle_mermaid_code: Option<CodeBlockActionHandler>,
    pub on_open_image: Option<ImageOpenHandler>,
    pub on_open_mermaid: Option<MermaidOpenHandler>,
    pub on_open_url: Option<CodeBlockActionHandler>,
}

/// Asynchronous asset queues populated during a single Markdown render pass.
pub struct MarkdownPendingRequests<'a> {
    pub highlights: &'a mut Vec<HighlightRequest>,
    pub images: &'a mut Vec<ImageDecodeRequest>,
    pub mermaid: &'a mut Vec<MermaidRenderRequest>,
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
            block, idx, block_fade, ctx, theme, pending, cx,
        ));
    }

    column.into_any_element()
}

fn render_markdown_block(
    block: &MarkdownBlock,
    block_idx: usize,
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
                .child(render_selectable_spans(spans, fade, ctx, theme))
                .into_any_element()
        }
        MarkdownBlock::Paragraph(spans) => div()
            .w_full()
            .text_size(px(chat_size))
            .line_height(chat_line_height)
            .text_color(theme.fg_primary)
            .child(render_selectable_spans(spans, fade, ctx, theme))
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
            if *is_closed && is_mermaid_language(language.as_ref()) {
                render_mermaid_block(
                    code,
                    collapsed_preview.as_ref(),
                    *content_digest,
                    *collapsed_digest,
                    *line_count,
                    block_idx,
                    ctx,
                    theme,
                    pending,
                    cx,
                )
            } else {
                render_code_block(
                    language.as_ref(),
                    code,
                    collapsed_preview.as_ref(),
                    *content_digest,
                    *collapsed_digest,
                    *line_count,
                    *is_closed,
                    block_idx,
                    fade,
                    ctx,
                    theme,
                    pending.highlights,
                    cx,
                )
            }
        }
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
                            .child(render_selectable_spans(&item.spans, fade, ctx, theme)),
                    );
                }

                for (child_idx, child) in item.children.iter().enumerate() {
                    body = body.child(render_markdown_block(
                        child,
                        list_item_child_block_idx(block_idx, item_idx, child_idx),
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
            fade,
            ctx,
            theme,
            cx,
        ),
        MarkdownBlock::Image { alt, src, href } => render_markdown_image(
            alt,
            src,
            href.as_ref(),
            block_idx,
            ctx,
            theme,
            pending.images,
            cx,
        ),
        MarkdownBlock::Footnotes(items) => {
            render_footnotes(items, block_idx, fade, ctx, theme, pending, cx)
        }
        MarkdownBlock::ThematicBreak => div()
            .w_full()
            .h(px(1.0))
            .my(px(4.0))
            .bg(theme.border_subtle)
            .into_any_element(),
    }
}

#[allow(clippy::too_many_arguments)]
fn render_markdown_image(
    alt: &SharedString,
    src: &SharedString,
    href: Option<&SharedString>,
    block_idx: usize,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_images: &mut Vec<ImageDecodeRequest>,
    cx: &App,
) -> AnyElement {
    match classify_markdown_image_src(src, ctx.workspace_root) {
        Some(MarkdownImageTarget::Local(source)) => {
            let alt_opt = (!alt.trim().is_empty()).then(|| alt.clone());
            let items = [ImageGalleryItem::from_source(source, alt_opt)];
            let prefix = format!("{}-md-img-{block_idx}", ctx.row_key);

            let gallery = render_inline_image_gallery(
                &prefix,
                &items,
                520.0,
                360.0,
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
                link_chip = link_chip.on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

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
        Some(MarkdownImageTarget::ExternalUrl(img_url)) => {
            let target_url = href
                .filter(|url| !url.trim().is_empty())
                .cloned()
                .unwrap_or(img_url);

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

            let mut card = div()
                .id(card_id)
                .debug_selector(move || debug_id.to_string())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .max_w(px(480.0))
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
                .child(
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

            if let Some(on_open_url) = ctx.on_open_url.as_ref().map(Rc::clone) {
                card = card.on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_open_url(target_url.clone(), window, cx);
                });
            }

            card.into_any_element()
        }
        None => div().into_any_element(),
    }
}

fn render_selectable_spans(
    spans: &StyledSpans,
    fade: Option<StreamFadeBinding<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
) -> AnyElement {
    let base_highlights = build_span_highlights(spans, theme);

    let Some(sel_ctx) = ctx.selection else {
        return if base_highlights.is_empty() {
            StyledText::new(spans.text.clone()).into_any_element()
        } else {
            StyledText::new(spans.text.clone())
                .with_highlights(base_highlights)
                .into_any_element()
        };
    };

    let links: Vec<(Range<usize>, SharedString)> = spans
        .runs
        .iter()
        .filter_map(|run| match &run.kind {
            InlineSpanKind::Link(href) => Some((run.range.clone(), href.clone())),
            _ => None,
        })
        .collect();

    sel_ctx
        .wrap_streaming_text(
            spans.text.clone(),
            base_highlights,
            links,
            None,
            fade.map(StreamFadeSpec::Auto),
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

        let style = style_for_inline_span(&run.kind, theme);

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

fn style_for_inline_span(kind: &InlineSpanKind, theme: &Theme) -> HighlightStyle {
    match kind {
        InlineSpanKind::Bold => HighlightStyle {
            font_weight: Some(FontWeight::SEMIBOLD),
            ..HighlightStyle::default()
        },
        InlineSpanKind::Italic => HighlightStyle {
            font_style: Some(FontStyle::Italic),
            ..HighlightStyle::default()
        },
        InlineSpanKind::BoldItalic => HighlightStyle {
            font_weight: Some(FontWeight::SEMIBOLD),
            font_style: Some(FontStyle::Italic),
            ..HighlightStyle::default()
        },
        InlineSpanKind::Code => HighlightStyle {
            color: Some(theme.fg_primary),
            background_color: Some(theme.bg_inline_code),
            ..HighlightStyle::default()
        },
        InlineSpanKind::Strikethrough => HighlightStyle {
            color: Some(theme.fg_muted),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(theme.fg_muted),
            }),
            ..HighlightStyle::default()
        },
        InlineSpanKind::Link(_) => HighlightStyle {
            color: Some(theme.accent),
            underline: Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(theme.accent.opacity(0.6)),
                wavy: false,
                dashed: false,
            }),
            ..HighlightStyle::default()
        },
        InlineSpanKind::FootnoteRef => HighlightStyle {
            color: Some(theme.accent),
            font_weight: Some(FontWeight::MEDIUM),
            ..HighlightStyle::default()
        },
    }
}

fn merge_highlight_style(mut base: HighlightStyle, overlay: HighlightStyle) -> HighlightStyle {
    if overlay.color.is_some() {
        base.color = overlay.color;
    }

    if overlay.font_weight.is_some() {
        base.font_weight = overlay.font_weight;
    }

    if overlay.font_style.is_some() {
        base.font_style = overlay.font_style;
    }

    if overlay.background_color.is_some() {
        base.background_color = overlay.background_color;
    }

    if overlay.underline.is_some() {
        base.underline = overlay.underline;
    }

    if overlay.strikethrough.is_some() {
        base.strikethrough = overlay.strikethrough;
    }

    if overlay.fade_out.is_some() {
        base.fade_out = overlay.fade_out;
    }

    base
}

#[allow(clippy::too_many_arguments)]
fn render_code_block(
    language: Option<&SharedString>,
    code: &SharedString,
    collapsed_preview: Option<&SharedString>,
    content_digest: ContentDigest,
    collapsed_digest: Option<ContentDigest>,
    line_count: usize,
    is_closed: bool,
    block_idx: usize,
    fade: Option<StreamFadeBinding<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let block_key = SharedString::from(format!("{}-code-{block_idx}", ctx.row_key));

    let lang_label = language
        .cloned()
        .unwrap_or_else(|| SharedString::from("text"));

    let copy_btn = render_code_copy_button(
        SharedString::from(format!("{block_key}-copy")),
        code.clone(),
        false,
        ctx,
        theme,
        cx,
    );

    let code_body = render_code_body_section(
        language,
        code,
        collapsed_preview,
        content_digest,
        collapsed_digest,
        line_count,
        is_closed,
        block_idx,
        "scroll",
        fade,
        ctx,
        theme,
        pending_highlights,
        cx,
    );

    let mut card = div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_code)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .h(px(32.0))
                .px(px(12.0))
                .border_b_1()
                .border_color(theme.border_subtle)
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(lang_label),
                )
                .child(copy_btn),
        )
        .child(code_body.body);

    if let Some(footer) = code_body.footer {
        card = card.child(footer);
    }

    card.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_mermaid_block(
    code: &SharedString,
    collapsed_preview: Option<&SharedString>,
    content_digest: ContentDigest,
    collapsed_digest: Option<ContentDigest>,
    line_count: usize,
    block_idx: usize,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let block_key = SharedString::from(format!("{}-mermaid-{block_idx}", ctx.row_key));
    let show_code = ctx.mermaid_code_blocks.contains(&block_key);

    let cache_entry = if show_code {
        None
    } else {
        peek_or_queue_mermaid(code, Some(content_digest), theme, pending.mermaid)
    };

    if let Some(MermaidCacheEntry::Failed(reason)) = cache_entry {
        return render_mermaid_fallback_block(
            code,
            collapsed_preview,
            content_digest,
            collapsed_digest,
            line_count,
            block_idx,
            reason,
            ctx,
            theme,
            pending.highlights,
            cx,
        );
    }

    let hover_bg = theme.bg_control_hover;
    let title = tr!(cx, "mermaid.title");

    let toggle_to_diagram = render_mermaid_tab_button(
        SharedString::from(format!("{block_key}-tab-diagram")),
        format!("{}-mermaid-diagram-tab-{block_idx}", ctx.row_key),
        tr!(cx, "mermaid.diagram_tab"),
        !show_code,
        block_key.clone(),
        ctx,
        theme,
    );

    let toggle_to_code = render_mermaid_tab_button(
        SharedString::from(format!("{block_key}-tab-code")),
        format!("{}-mermaid-code-tab-{block_idx}", ctx.row_key),
        tr!(cx, "mermaid.code_tab"),
        show_code,
        block_key.clone(),
        ctx,
        theme,
    );

    let mode_tabs = div()
        .flex()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(7.0))
        .bg(theme.bg_canvas)
        .border_1()
        .border_color(theme.border_subtle)
        .child(toggle_to_diagram)
        .child(toggle_to_code);

    let copy_btn = render_code_copy_button(
        SharedString::from(format!("{block_key}-copy")),
        code.clone(),
        true,
        ctx,
        theme,
        cx,
    );

    let mut right_controls = div().flex().items_center().gap(px(6.0)).child(mode_tabs);

    if let Some(MermaidCacheEntry::Ready(ref diagram)) = cache_entry {
        let req = MermaidLightboxRequest {
            source: code.clone(),
            title: title.clone(),
            diagram: diagram.clone(),
        };

        let mut expand_btn = div()
            .id(SharedString::from(format!("{block_key}-expand-lightbox")))
            .flex()
            .items_center()
            .justify_center()
            .size(px(22.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .tooltip(tooltip_text(tr!(cx, "mermaid.expand")))
            .child(
                Icon::new(IconName::ExternalLink)
                    .size(px(12.5))
                    .color(theme.fg_muted),
            );

        if let Some(on_open) = ctx.on_open_mermaid.as_ref().map(Rc::clone) {
            expand_btn = expand_btn.on_click(move |_event: &ClickEvent, window, cx| {
                cx.stop_propagation();

                on_open(req.clone(), window, cx);
            });
        }

        right_controls = right_controls.child(expand_btn);
    }

    right_controls = right_controls.child(copy_btn);

    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .h(px(34.0))
        .px(px(12.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    Icon::new(IconName::Layers)
                        .size(px(12.5))
                        .color(theme.fg_muted),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(title.clone()),
                ),
        )
        .child(right_controls);

    let card_debug_id = format!("{}-mermaid-card-{block_idx}", ctx.row_key);

    if show_code {
        let code_body = render_code_body_section(
            Some(&SharedString::from("mermaid")),
            code,
            collapsed_preview,
            content_digest,
            collapsed_digest,
            line_count,
            true,
            block_idx,
            "mermaid-code-scroll",
            None,
            ctx,
            theme,
            pending.highlights,
            cx,
        );

        let mut card = div()
            .debug_selector(move || card_debug_id.clone())
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_code)
            .overflow_hidden()
            .child(header)
            .child(code_body.body);

        if let Some(footer) = code_body.footer {
            card = card.child(footer);
        }

        return card.into_any_element();
    }

    let stage: AnyElement = match cache_entry {
        Some(MermaidCacheEntry::Ready(diagram)) => {
            let (draw_w, draw_h) = compute_inline_display_size(
                diagram.natural_width,
                diagram.natural_height,
                680.0,
                420.0,
            );

            let req = MermaidLightboxRequest {
                source: code.clone(),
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
                .bg(theme.bg_panel)
                .cursor_pointer()
                .child(
                    img(Arc::clone(&diagram.render_image))
                        .w(px(draw_w))
                        .h(px(draw_h))
                        .object_fit(ObjectFit::Contain),
                );

            if let Some(on_open) = ctx.on_open_mermaid.as_ref().map(Rc::clone) {
                canvas_box = canvas_box.on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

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
            .bg(theme.bg_panel)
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

    div()
        .debug_selector(move || card_debug_id.clone())
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .overflow_hidden()
        .child(header)
        .child(stage)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_mermaid_fallback_block(
    code: &SharedString,
    collapsed_preview: Option<&SharedString>,
    content_digest: ContentDigest,
    collapsed_digest: Option<ContentDigest>,
    line_count: usize,
    block_idx: usize,
    reason: SharedString,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let block_key = SharedString::from(format!("{}-mermaid-{block_idx}", ctx.row_key));
    let fallback_debug = format!("{}-mermaid-fallback-{block_idx}", ctx.row_key);

    let copy_btn = render_code_copy_button(
        SharedString::from(format!("{block_key}-fallback-copy")),
        code.clone(),
        true,
        ctx,
        theme,
        cx,
    );

    let code_body = render_code_body_section(
        Some(&SharedString::from("mermaid")),
        code,
        collapsed_preview,
        content_digest,
        collapsed_digest,
        line_count,
        true,
        block_idx,
        "mermaid-code-scroll",
        None,
        ctx,
        theme,
        pending_highlights,
        cx,
    );

    let mut card = div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_code)
        .overflow_hidden()
        .child(
            div()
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
                                .child(tr!(cx, "mermaid.fallback_notice")),
                        ),
                )
                .child(copy_btn),
        )
        .child(code_body.body);

    if let Some(footer) = code_body.footer {
        card = card.child(footer);
    }

    card.into_any_element()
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

    let mut copy_btn = div()
        .id(id)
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

fn render_mermaid_tab_button(
    id: SharedString,
    debug_id: String,
    label: SharedString,
    active: bool,
    block_key: SharedString,
    ctx: &MarkdownRenderContext<'_>,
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

    if !active && let Some(on_toggle) = ctx.on_toggle_mermaid_code.as_ref().map(Rc::clone) {
        btn = btn.on_click(move |_event: &ClickEvent, window, cx| {
            cx.stop_propagation();

            on_toggle(block_key.clone(), window, cx);
        });
    }

    btn.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_code_body_section(
    language: Option<&SharedString>,
    code: &SharedString,
    collapsed_preview: Option<&SharedString>,
    content_digest: ContentDigest,
    collapsed_digest: Option<ContentDigest>,
    line_count: usize,
    is_closed: bool,
    block_idx: usize,
    scroll_id_suffix: &str,
    fade: Option<StreamFadeBinding<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> CodeBodySection {
    let block_key = SharedString::from(format!("{}-code-{block_idx}", ctx.row_key));
    let is_expanded = ctx.expanded_code_blocks.contains(&block_key);
    let code_font_size = theme.typography.code_font_size;

    let hidden_lines = if is_closed && !is_expanded && line_count > INITIAL_VISIBLE_CODE_LINES {
        line_count - INITIAL_VISIBLE_CODE_LINES
    } else {
        0
    };

    let streaming_hidden_lines = if !is_closed && line_count > INITIAL_VISIBLE_CODE_LINES {
        line_count - INITIAL_VISIBLE_CODE_LINES
    } else {
        0
    };

    let (visible_code, visible_digest): (SharedString, Option<ContentDigest>) = if hidden_lines > 0
    {
        if let Some(preview) = collapsed_preview {
            (preview.clone(), collapsed_digest)
        } else {
            let preview =
                build_collapsed_code_preview(code, line_count).unwrap_or_else(|| code.clone());

            (preview, None)
        }
    } else if streaming_hidden_lines > 0 {
        let tail =
            build_streaming_code_tail_preview(code, line_count).unwrap_or_else(|| code.clone());

        (tail, None)
    } else {
        (code.clone(), is_closed.then_some(content_digest))
    };

    let highlighted_runs = peek_or_queue_code_highlight_with_digest(
        language,
        &visible_code,
        visible_digest,
        is_closed,
        theme,
        pending_highlights,
    );

    let code_fade = (hidden_lines == 0 && streaming_hidden_lines == 0)
        .then_some(fade)
        .flatten();

    let code_body_el: AnyElement = if let Some(sel_ctx) = ctx.selection {
        sel_ctx
            .wrap_streaming_text_shared(
                visible_code,
                highlighted_runs.as_deref(),
                Vec::new(),
                language.cloned(),
                code_fade.map(StreamFadeSpec::Auto),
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

    let scroll_body = div()
        .id(SharedString::from(format!(
            "{block_key}-{scroll_id_suffix}"
        )))
        .w_full()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .child(
            div()
                .min_w_full()
                .whitespace_nowrap()
                .px(px(12.0))
                .py(px(10.0))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(code_font_size))
                .line_height(px(code_font_size * 1.55))
                .text_color(theme.fg_primary)
                .child(code_body_el),
        );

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
        scroll_body.into_any_element()
    };

    let footer = if hidden_lines > 0
        || (is_closed && is_expanded && line_count > INITIAL_VISIBLE_CODE_LINES)
    {
        let toggle_label = if hidden_lines > 0 {
            tr!(cx, "chat.show_more_lines", count = hidden_lines)
        } else {
            tr!(cx, "chat.collapse_output")
        };

        let toggle_key = block_key.clone();
        let footer_hover_bg = theme.bg_control;

        let mut footer_el = div()
            .id(SharedString::from(format!("{block_key}-expand")))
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

        Some(footer_el.into_any_element())
    } else {
        None
    };

    CodeBodySection { body, footer }
}

#[allow(clippy::too_many_arguments)]
fn render_table(
    alignments: &[TableAlignment],
    headers: &[StyledSpans],
    rows: &[Vec<StyledSpans>],
    col_min_widths_bits: &[u32],
    block_idx: usize,
    fade: Option<StreamFadeBinding<'_>>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let total_min_w: f32 = col_min_widths_bits
        .iter()
        .map(|&bits| f32::from_bits(bits))
        .sum();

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

    let mut inner = div().flex().flex_col().w_full().min_w(px(total_min_w));

    if !headers.is_empty() {
        let mut header_row = div()
            .flex()
            .w_full()
            .bg(theme.bg_code)
            .border_b_1()
            .border_color(theme.border_subtle);

        for (col_idx, cell) in headers.iter().enumerate() {
            let align = alignments.get(col_idx).copied().unwrap_or_default();

            let min_w = col_min_widths_bits
                .get(col_idx)
                .map_or(88.0, |&bits| f32::from_bits(bits));

            let mut cell_el = div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(min_w))
                .px(px(10.0))
                .py(px(7.0))
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary);

            if col_idx > 0 {
                cell_el = cell_el.border_l_1().border_color(theme.border_subtle);
            }

            cell_el = match align {
                TableAlignment::Left => cell_el.items_start().text_left(),
                TableAlignment::Center => cell_el.items_center().text_center(),
                TableAlignment::Right => cell_el.items_end().text_right(),
            };

            header_row =
                header_row.child(cell_el.child(render_selectable_spans(cell, fade, ctx, theme)));
        }

        inner = inner.child(header_row);
    }

    for (row_idx, row) in visible_rows.iter().enumerate() {
        let mut row_el = div().flex().w_full();

        if row_idx > 0 {
            row_el = row_el.border_t_1().border_color(theme.border_subtle);
        }

        if row_idx % 2 == 1 {
            row_el = row_el.bg(theme.bg_control.opacity(0.35));
        }

        for (col_idx, cell) in row.iter().enumerate() {
            let align = alignments.get(col_idx).copied().unwrap_or_default();

            let min_w = col_min_widths_bits
                .get(col_idx)
                .map_or(88.0, |&bits| f32::from_bits(bits));

            let mut cell_el = div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(min_w))
                .px(px(10.0))
                .py(px(7.0))
                .text_size(px(13.0))
                .text_color(theme.fg_primary);

            if col_idx > 0 {
                cell_el = cell_el.border_l_1().border_color(theme.border_subtle);
            }

            cell_el = match align {
                TableAlignment::Left => cell_el.items_start().text_left(),
                TableAlignment::Center => cell_el.items_center().text_center(),
                TableAlignment::Right => cell_el.items_end().text_right(),
            };

            row_el = row_el.child(cell_el.child(render_selectable_spans(cell, fade, ctx, theme)));
        }

        inner = inner.child(row_el);
    }

    let scroll_el = div()
        .id(table_id)
        .w_full()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .child(inner);

    let mut card = div()
        .debug_selector(move || debug_id.to_string())
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .overflow_hidden()
        .child(scroll_el);

    if hidden_rows > 0 || (is_expanded && rows.len() > INITIAL_VISIBLE_TABLE_ROWS) {
        let toggle_label = if hidden_rows > 0 {
            tr!(cx, "chat.show_more_lines", count = hidden_rows)
        } else {
            tr!(cx, "chat.collapse_output")
        };

        let toggle_key = table_key.clone();
        let footer_hover_bg = theme.bg_control;

        let mut footer_el = div()
            .id(SharedString::from(format!("{table_key}-expand")))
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

        card = card.child(footer_el);
    }

    card.into_any_element()
}

fn render_footnotes(
    items: &[FootnoteItem],
    block_idx: usize,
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
            let child_el = match child {
                MarkdownBlock::Paragraph(spans) => div()
                    .w_full()
                    .text_size(px(footnote_size))
                    .line_height(footnote_line_height)
                    .text_color(theme.fg_secondary)
                    .child(render_selectable_spans(spans, fade, ctx, theme))
                    .into_any_element(),
                other => render_markdown_block(
                    other,
                    footnote_child_block_idx(block_idx, item_idx, child_idx),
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
