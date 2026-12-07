//! Streaming-tolerant GFM Markdown block parser and GPUI block renderer.

use std::borrow::Cow;
use std::collections::HashSet;
use std::mem;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, FontStyle, FontWeight, HighlightStyle, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, SharedString, StatefulInteractiveElement,
    StrikethroughStyle, Styled, StyledImage, StyledText, UnderlineStyle, Window, div, img, px,
    transparent_black,
};
use nmt_ui::{ActiveTheme, Icon, IconName, Spinner, Theme, tooltip_text, tr};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::highlight::{HighlightRequest, peek_or_queue_code_highlight};
use crate::image_cache::{
    ImageDecodeRequest, ImageGalleryItem, ImageOpenHandler, MarkdownImageTarget,
    classify_markdown_image_src, compute_inline_display_size, render_inline_image_gallery,
};
use crate::mermaid::{
    MermaidCacheEntry, MermaidLightboxRequest, MermaidOpenHandler, MermaidRenderRequest,
    is_mermaid_language, peek_or_queue_mermaid,
};
use crate::selection::SelectionRenderContext;
use crate::stream_fade::{StreamFadeParams, StreamFadeSpec};

pub const INITIAL_VISIBLE_CODE_LINES: usize = 160;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineSpanKind {
    Bold,
    Italic,
    BoldItalic,
    Code,
    Strikethrough,
    Link(SharedString),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineStyleRun {
    pub range: Range<usize>,
    pub kind: InlineSpanKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyledSpans {
    pub text: SharedString,
    pub runs: Vec<InlineStyleRun>,
}

impl StyledSpans {
    pub fn plain(text: impl Into<SharedString>) -> Self {
        Self {
            text: text.into(),
            runs: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListItemBlock {
    pub checked: Option<bool>,
    pub spans: StyledSpans,
    pub children: Vec<MarkdownBlock>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading {
        level: u8,
        spans: StyledSpans,
    },
    Paragraph(StyledSpans),
    CodeBlock {
        language: Option<SharedString>,
        code: SharedString,
        line_count: usize,
        is_closed: bool,
    },
    List {
        ordered_start: Option<u64>,
        items: Vec<ListItemBlock>,
    },
    BlockQuote(Vec<MarkdownBlock>),
    Table {
        headers: Vec<StyledSpans>,
        rows: Vec<Vec<StyledSpans>>,
    },
    Image {
        alt: SharedString,
        src: SharedString,
    },
    ThematicBreak,
}

/// Stable boundary byte offset outside fenced code blocks where preceding Markdown blocks are
/// complete and can be cached across streaming appends.
pub fn find_stable_markdown_split(source: &str) -> usize {
    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut fence_len = 0usize;
    let mut last_stable = 0usize;
    let mut offset = 0usize;
    let mut prev_blank = false;

    for raw_line in source.split_inclusive('\n') {
        let line_end = offset + raw_line.len();
        let trimmed = raw_line.trim();

        if let Some((ch, count, rest)) = detect_fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = count;
            } else if ch == fence_char && count >= fence_len && rest.trim().is_empty() {
                in_fence = false;
                fence_char = '\0';
                fence_len = 0;

                if raw_line.ends_with('\n') {
                    last_stable = line_end;
                }
            }

            prev_blank = false;
            offset = line_end;

            continue;
        }

        if !in_fence && trimmed.is_empty() {
            if !prev_blank && raw_line.ends_with('\n') {
                last_stable = line_end;
            }

            prev_blank = true;
        } else {
            prev_blank = false;
        }

        offset = line_end;
    }

    last_stable
}

/// Parses GFM Markdown into precomputed `MarkdownBlock` nodes.
/// When `streaming` is true, an unclosed trailing code fence is emitted with `is_closed = false`
/// and dangling inline markers on the active tail are closed so rendering stays stable.
pub fn parse_markdown_blocks(source: &str, streaming: bool) -> Vec<MarkdownBlock> {
    if source.is_empty() {
        return Vec::new();
    }

    if streaming && let Some(split) = split_unclosed_trailing_fence(source) {
        let mut blocks = if split.prefix.trim().is_empty() {
            Vec::new()
        } else {
            parse_complete_gfm(split.prefix)
        };

        let code = SharedString::from(split.code.to_string());
        let line_count = count_code_lines(split.code);

        blocks.push(MarkdownBlock::CodeBlock {
            language: split.language,
            code,
            line_count,
            is_closed: false,
        });

        return blocks;
    }

    let prepared = if streaming {
        close_dangling_inline_syntax(source)
    } else {
        Cow::Borrowed(source)
    };

    parse_complete_gfm(&prepared)
}

struct UnclosedFenceSplit<'a> {
    prefix: &'a str,
    language: Option<SharedString>,
    code: &'a str,
}

fn detect_fence_marker(trimmed: &str) -> Option<(char, usize, &str)> {
    let first = trimmed.chars().next()?;

    if first != '`' && first != '~' {
        return None;
    }

    let count = trimmed.chars().take_while(|&ch| ch == first).count();

    if count < 3 {
        return None;
    }

    Some((first, count, &trimmed[count..]))
}

fn split_unclosed_trailing_fence(source: &str) -> Option<UnclosedFenceSplit<'_>> {
    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut fence_len = 0usize;
    let mut fence_start = 0usize;
    let mut body_start = 0usize;
    let mut fence_lang: Option<SharedString> = None;
    let mut offset = 0usize;

    for raw_line in source.split_inclusive('\n') {
        let line_end = offset + raw_line.len();
        let trimmed = raw_line.trim();

        if let Some((ch, count, rest)) = detect_fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = count;
                fence_start = offset;
                body_start = line_end;

                let lang_token = rest.split_whitespace().next().unwrap_or("");

                fence_lang =
                    (!lang_token.is_empty()).then(|| SharedString::from(lang_token.to_string()));
            } else if ch == fence_char && count >= fence_len && rest.trim().is_empty() {
                in_fence = false;
                fence_char = '\0';
                fence_len = 0;
                fence_lang = None;
            }
        }

        offset = line_end;
    }

    if !in_fence {
        return None;
    }

    let code = source.get(body_start..).unwrap_or("");

    Some(UnclosedFenceSplit {
        prefix: &source[..fence_start],
        language: fence_lang,
        code,
    })
}

fn close_dangling_inline_syntax(source: &str) -> Cow<'_, str> {
    let tail_start = source.rfind("\n\n").map_or(0, |idx| idx + 2);
    let tail = &source[tail_start..];

    let mut backticks = 0usize;
    let mut double_stars = 0usize;
    let mut double_tildes = 0usize;

    let bytes = tail.as_bytes();

    let mut idx = 0usize;

    while idx < bytes.len() {
        match bytes[idx] {
            b'`' => {
                backticks += 1;
                idx += 1;
            }
            b'*' if backticks.is_multiple_of(2)
                && idx + 1 < bytes.len()
                && bytes[idx + 1] == b'*' =>
            {
                double_stars += 1;
                idx += 2;
            }
            b'~' if backticks.is_multiple_of(2)
                && idx + 1 < bytes.len()
                && bytes[idx + 1] == b'~' =>
            {
                double_tildes += 1;
                idx += 2;
            }
            _ => {
                idx += 1;
            }
        }
    }

    if backticks.is_multiple_of(2)
        && double_stars.is_multiple_of(2)
        && double_tildes.is_multiple_of(2)
    {
        return Cow::Borrowed(source);
    }

    let mut owned = String::with_capacity(source.len() + 6);

    owned.push_str(source);

    if !backticks.is_multiple_of(2) {
        owned.push('`');
    }

    if !double_stars.is_multiple_of(2) {
        owned.push_str("**");
    }

    if !double_tildes.is_multiple_of(2) {
        owned.push_str("~~");
    }

    Cow::Owned(owned)
}

fn count_code_lines(code: &str) -> usize {
    if code.is_empty() {
        0
    } else {
        code.lines().count().max(1)
    }
}

#[derive(Default)]
struct InlineBuilder {
    text: String,
    runs: Vec<InlineStyleRun>,
    bold_depth: usize,
    italic_depth: usize,
    strike_depth: usize,
    link_stack: Vec<SharedString>,
}

impl InlineBuilder {
    fn new() -> Self {
        Self {
            text: String::new(),
            runs: Vec::new(),
            bold_depth: 0,
            italic_depth: 0,
            strike_depth: 0,
            link_stack: Vec::new(),
        }
    }

    fn push_text(&mut self, fragment: &str) {
        if fragment.is_empty() {
            return;
        }

        let start = self.text.len();

        self.text.push_str(fragment);

        let end = self.text.len();

        if self.bold_depth > 0 && self.italic_depth > 0 {
            self.runs.push(InlineStyleRun {
                range: start..end,
                kind: InlineSpanKind::BoldItalic,
            });
        } else if self.bold_depth > 0 {
            self.runs.push(InlineStyleRun {
                range: start..end,
                kind: InlineSpanKind::Bold,
            });
        } else if self.italic_depth > 0 {
            self.runs.push(InlineStyleRun {
                range: start..end,
                kind: InlineSpanKind::Italic,
            });
        }

        if self.strike_depth > 0 {
            self.runs.push(InlineStyleRun {
                range: start..end,
                kind: InlineSpanKind::Strikethrough,
            });
        }

        if let Some(url) = self.link_stack.last() {
            self.runs.push(InlineStyleRun {
                range: start..end,
                kind: InlineSpanKind::Link(url.clone()),
            });
        }
    }

    fn push_inline_code(&mut self, code: &str) {
        if code.is_empty() {
            return;
        }

        let start = self.text.len();

        self.text.push_str(code);

        let end = self.text.len();

        self.runs.push(InlineStyleRun {
            range: start..end,
            kind: InlineSpanKind::Code,
        });
    }

    fn finish(self) -> StyledSpans {
        StyledSpans {
            text: SharedString::from(self.text),
            runs: self.runs,
        }
    }
}

enum ContainerFrame {
    Root(Vec<MarkdownBlock>),
    Heading {
        level: u8,
        inline: InlineBuilder,
    },
    Paragraph(InlineBuilder),
    CodeBlock {
        language: Option<SharedString>,
        code: String,
    },
    BlockQuote(Vec<MarkdownBlock>),
    List {
        ordered_start: Option<u64>,
        items: Vec<ListItemBlock>,
    },
    ListItem {
        checked: Option<bool>,
        inline: InlineBuilder,
        children: Vec<MarkdownBlock>,
    },
    Table {
        headers: Vec<StyledSpans>,
        rows: Vec<Vec<StyledSpans>>,
        in_head: bool,
        current_row: Vec<StyledSpans>,
        current_cell: Option<InlineBuilder>,
    },
    Image {
        src: SharedString,
        alt: String,
    },
}

fn parse_complete_gfm(source: &str) -> Vec<MarkdownBlock> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;

    let parser = Parser::new_ext(source, options);

    let mut stack: Vec<ContainerFrame> = vec![ContainerFrame::Root(Vec::new())];

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    stack.push(ContainerFrame::Heading {
                        level: heading_level_u8(level),
                        inline: InlineBuilder::new(),
                    });
                }
                Tag::Paragraph => {
                    if !matches!(stack.last(), Some(ContainerFrame::ListItem { .. })) {
                        stack.push(ContainerFrame::Paragraph(InlineBuilder::new()));
                    } else if let Some(ContainerFrame::ListItem { inline, .. }) = stack.last_mut()
                        && !inline.text.is_empty()
                    {
                        inline.push_text("\n");
                    }
                }
                Tag::CodeBlock(kind) => {
                    let language = match kind {
                        CodeBlockKind::Fenced(info) => {
                            let token = info.split_whitespace().next().unwrap_or("");

                            (!token.is_empty()).then(|| SharedString::from(token.to_string()))
                        }
                        CodeBlockKind::Indented => None,
                    };

                    stack.push(ContainerFrame::CodeBlock {
                        language,
                        code: String::new(),
                    });
                }
                Tag::BlockQuote(_) => {
                    stack.push(ContainerFrame::BlockQuote(Vec::new()));
                }
                Tag::List(start) => {
                    stack.push(ContainerFrame::List {
                        ordered_start: start,
                        items: Vec::new(),
                    });
                }
                Tag::Item => {
                    stack.push(ContainerFrame::ListItem {
                        checked: None,
                        inline: InlineBuilder::new(),
                        children: Vec::new(),
                    });
                }
                Tag::Table(_) => {
                    stack.push(ContainerFrame::Table {
                        headers: Vec::new(),
                        rows: Vec::new(),
                        in_head: false,
                        current_row: Vec::new(),
                        current_cell: None,
                    });
                }
                Tag::TableHead => {
                    if let Some(ContainerFrame::Table {
                        in_head,
                        current_row,
                        ..
                    }) = stack.last_mut()
                    {
                        *in_head = true;

                        current_row.clear();
                    }
                }
                Tag::TableRow => {
                    if let Some(ContainerFrame::Table { current_row, .. }) = stack.last_mut() {
                        current_row.clear();
                    }
                }
                Tag::TableCell => {
                    if let Some(ContainerFrame::Table { current_cell, .. }) = stack.last_mut() {
                        *current_cell = Some(InlineBuilder::new());
                    }
                }
                Tag::Strong => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline.bold_depth += 1;
                    }
                }
                Tag::Emphasis => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline.italic_depth += 1;
                    }
                }
                Tag::Strikethrough => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline.strike_depth += 1;
                    }
                }
                Tag::Link { dest_url, .. } => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline
                            .link_stack
                            .push(SharedString::from(dest_url.to_string()));
                    }
                }
                Tag::Image { dest_url, .. } => {
                    stack.push(ContainerFrame::Image {
                        src: SharedString::from(dest_url.to_string()),
                        alt: String::new(),
                    });
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    if let Some(ContainerFrame::Heading { level, inline }) = stack.pop() {
                        let spans = inline.finish();

                        if !spans.is_empty() {
                            push_block(&mut stack, MarkdownBlock::Heading { level, spans });
                        }
                    }
                }
                TagEnd::Paragraph => {
                    if matches!(stack.last(), Some(ContainerFrame::Paragraph(_)))
                        && let Some(ContainerFrame::Paragraph(inline)) = stack.pop()
                    {
                        let spans = inline.finish();

                        if !spans.is_empty() {
                            push_block(&mut stack, MarkdownBlock::Paragraph(spans));
                        }
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(ContainerFrame::CodeBlock { language, mut code }) = stack.pop() {
                        if code.ends_with('\n') {
                            code.pop();
                        }

                        let line_count = count_code_lines(&code);

                        push_block(
                            &mut stack,
                            MarkdownBlock::CodeBlock {
                                language,
                                code: SharedString::from(code),
                                line_count,
                                is_closed: true,
                            },
                        );
                    }
                }
                TagEnd::BlockQuote(_) => {
                    if let Some(ContainerFrame::BlockQuote(children)) = stack.pop()
                        && !children.is_empty()
                    {
                        push_block(&mut stack, MarkdownBlock::BlockQuote(children));
                    }
                }
                TagEnd::List(_) => {
                    if let Some(ContainerFrame::List {
                        ordered_start,
                        items,
                    }) = stack.pop()
                        && !items.is_empty()
                    {
                        push_block(
                            &mut stack,
                            MarkdownBlock::List {
                                ordered_start,
                                items,
                            },
                        );
                    }
                }
                TagEnd::Item => {
                    if let Some(ContainerFrame::ListItem {
                        checked,
                        inline,
                        children,
                    }) = stack.pop()
                    {
                        let item = ListItemBlock {
                            checked,
                            spans: inline.finish(),
                            children,
                        };

                        if let Some(ContainerFrame::List { items, .. }) = stack.last_mut() {
                            items.push(item);
                        }
                    }
                }
                TagEnd::TableCell => {
                    if let Some(ContainerFrame::Table {
                        current_row,
                        current_cell,
                        ..
                    }) = stack.last_mut()
                        && let Some(cell) = current_cell.take()
                    {
                        current_row.push(cell.finish());
                    }
                }
                TagEnd::TableHead => {
                    if let Some(ContainerFrame::Table {
                        headers,
                        in_head,
                        current_row,
                        ..
                    }) = stack.last_mut()
                    {
                        *headers = mem::take(current_row);
                        *in_head = false;
                    }
                }
                TagEnd::TableRow => {
                    if let Some(ContainerFrame::Table {
                        headers,
                        rows,
                        in_head,
                        current_row,
                        ..
                    }) = stack.last_mut()
                    {
                        let row = mem::take(current_row);

                        if !row.is_empty() {
                            if *in_head {
                                *headers = row;
                            } else {
                                rows.push(row);
                            }
                        }
                    }
                }
                TagEnd::Table => {
                    if let Some(ContainerFrame::Table { headers, rows, .. }) = stack.pop()
                        && (!headers.is_empty() || !rows.is_empty())
                    {
                        push_block(&mut stack, MarkdownBlock::Table { headers, rows });
                    }
                }
                TagEnd::Strong => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline.bold_depth = inline.bold_depth.saturating_sub(1);
                    }
                }
                TagEnd::Emphasis => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline.italic_depth = inline.italic_depth.saturating_sub(1);
                    }
                }
                TagEnd::Strikethrough => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline.strike_depth = inline.strike_depth.saturating_sub(1);
                    }
                }
                TagEnd::Link => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline.link_stack.pop();
                    }
                }
                TagEnd::Image => {
                    if let Some(ContainerFrame::Image { src, alt }) = stack.pop()
                        && !src.trim().is_empty()
                    {
                        if let Some(ContainerFrame::Paragraph(inline)) = stack.last_mut()
                            && !inline.text.is_empty()
                        {
                            let preceding = mem::take(inline).finish();

                            if !preceding.is_empty() {
                                let paragraph = stack.pop();

                                push_block(&mut stack, MarkdownBlock::Paragraph(preceding));

                                if let Some(frame) = paragraph {
                                    stack.push(frame);
                                }
                            }
                        }

                        let block = MarkdownBlock::Image {
                            alt: SharedString::from(alt.trim().to_string()),
                            src,
                        };

                        if matches!(stack.last(), Some(ContainerFrame::Paragraph(_))) {
                            let para = stack.pop();

                            push_block(&mut stack, block);

                            if let Some(frame) = para {
                                stack.push(frame);
                            }
                        } else {
                            push_block(&mut stack, block);
                        }
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some(ContainerFrame::CodeBlock { code, .. }) = stack.last_mut() {
                    code.push_str(&text);
                } else if let Some(ContainerFrame::Image { alt, .. }) = stack.last_mut() {
                    alt.push_str(&text);
                } else if let Some(inline) = active_inline_mut(&mut stack) {
                    inline.push_text(&text);
                }
            }
            Event::Code(code) => {
                if let Some(ContainerFrame::Image { alt, .. }) = stack.last_mut() {
                    alt.push_str(&code);
                } else if let Some(inline) = active_inline_mut(&mut stack) {
                    inline.push_inline_code(&code);
                }
            }
            Event::SoftBreak => {
                if let Some(inline) = active_inline_mut(&mut stack) {
                    inline.push_text(" ");
                }
            }
            Event::HardBreak => {
                if let Some(inline) = active_inline_mut(&mut stack) {
                    inline.push_text("\n");
                }
            }
            Event::Rule => {
                push_block(&mut stack, MarkdownBlock::ThematicBreak);
            }
            Event::TaskListMarker(is_checked) => {
                if let Some(ContainerFrame::ListItem { checked, .. }) = stack.last_mut() {
                    *checked = Some(is_checked);
                }
            }
            _ => {}
        }
    }

    while stack.len() > 1 {
        let Some(frame) = stack.pop() else {
            break;
        };

        match frame {
            ContainerFrame::Paragraph(inline) => {
                let spans = inline.finish();

                if !spans.is_empty() {
                    push_block(&mut stack, MarkdownBlock::Paragraph(spans));
                }
            }
            ContainerFrame::Heading { level, inline } => {
                let spans = inline.finish();

                if !spans.is_empty() {
                    push_block(&mut stack, MarkdownBlock::Heading { level, spans });
                }
            }
            ContainerFrame::CodeBlock { language, code } => {
                let line_count = count_code_lines(&code);

                push_block(
                    &mut stack,
                    MarkdownBlock::CodeBlock {
                        language,
                        code: SharedString::from(code),
                        line_count,
                        is_closed: false,
                    },
                );
            }
            ContainerFrame::BlockQuote(children) if !children.is_empty() => {
                push_block(&mut stack, MarkdownBlock::BlockQuote(children));
            }
            ContainerFrame::List {
                ordered_start,
                items,
            } if !items.is_empty() => {
                push_block(
                    &mut stack,
                    MarkdownBlock::List {
                        ordered_start,
                        items,
                    },
                );
            }
            _ => {}
        }
    }

    match stack.pop() {
        Some(ContainerFrame::Root(blocks)) => blocks,
        _ => Vec::new(),
    }
}

fn active_inline_mut(stack: &mut [ContainerFrame]) -> Option<&mut InlineBuilder> {
    match stack.last_mut()? {
        ContainerFrame::Heading { inline, .. }
        | ContainerFrame::Paragraph(inline)
        | ContainerFrame::ListItem { inline, .. } => Some(inline),
        ContainerFrame::Table { current_cell, .. } => current_cell.as_mut(),
        _ => None,
    }
}

fn push_block(stack: &mut [ContainerFrame], block: MarkdownBlock) {
    match stack.last_mut() {
        Some(ContainerFrame::Root(blocks)) | Some(ContainerFrame::BlockQuote(blocks)) => {
            blocks.push(block);
        }
        Some(ContainerFrame::ListItem { children, .. }) => {
            children.push(block);
        }
        _ => {}
    }
}

const fn heading_level_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

pub type CodeBlockActionHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub struct MarkdownRenderContext<'a> {
    pub row_key: &'a str,
    pub workspace_root: Option<&'a str>,
    pub expanded_code_blocks: &'a HashSet<SharedString>,
    pub mermaid_code_blocks: &'a HashSet<SharedString>,
    pub selection: Option<&'a SelectionRenderContext<'a>>,
    pub stream_fade: Option<StreamFadeParams>,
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
    let theme = cx.theme();

    let mut column = div().flex().flex_col().gap(px(8.0)).w_full();

    for (idx, block) in blocks.iter().enumerate() {
        let block_fade = ctx.stream_fade.map(|params| {
            if idx < ctx.stable_block_count {
                params.with_animate_initial(false)
            } else {
                params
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
    fade: Option<StreamFadeParams>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending: &mut MarkdownPendingRequests<'_>,
    cx: &App,
) -> AnyElement {
    let chat_size = theme.typography.chat_font_size;
    let chat_line_height = px(chat_size * theme.typography.chat_line_height);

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
            line_count,
            is_closed,
        } => {
            if *is_closed && is_mermaid_language(language.as_ref()) {
                render_mermaid_block(code, *line_count, block_idx, ctx, theme, pending, cx)
            } else {
                render_code_block(
                    language.as_ref(),
                    code,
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
                        block_idx * 31 + item_idx * 7 + child_idx + 1,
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
                    block_idx * 17 + idx + 1,
                    fade,
                    ctx,
                    theme,
                    pending,
                    cx,
                ));
            }

            inner.into_any_element()
        }
        MarkdownBlock::Table { headers, rows } => render_table(headers, rows, fade, ctx, theme),
        MarkdownBlock::Image { alt, src } => {
            render_markdown_image(alt, src, block_idx, ctx, theme, pending.images, cx)
        }
        MarkdownBlock::ThematicBreak => div()
            .w_full()
            .h(px(1.0))
            .my(px(4.0))
            .bg(theme.border_subtle)
            .into_any_element(),
    }
}

fn render_markdown_image(
    alt: &SharedString,
    src: &SharedString,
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

            render_inline_image_gallery(
                &prefix,
                &items,
                520.0,
                360.0,
                pending_images,
                ctx.on_open_image.as_ref(),
                cx,
            )
        }
        Some(MarkdownImageTarget::ExternalUrl(url)) => {
            let hover_bg = theme.bg_control_hover;
            let card_id = SharedString::from(format!("{}-ext-img-{block_idx}", ctx.row_key));
            let debug_id = card_id.clone();

            let title = if alt.trim().is_empty() {
                tr!(cx, "lightbox.external_image")
            } else {
                alt.clone()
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
                                        .child(url.clone()),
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
                        .child(tr!(cx, "lightbox.open_external"))
                        .child(
                            Icon::new(IconName::ExternalLink)
                                .size(px(12.0))
                                .color(theme.fg_muted),
                        ),
                );

            if let Some(on_open_url) = ctx.on_open_url.as_ref().map(Rc::clone) {
                card = card.on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_open_url(url.clone(), window, cx);
                });
            }

            card.into_any_element()
        }
        None => div().into_any_element(),
    }
}

fn render_selectable_spans(
    spans: &StyledSpans,
    fade: Option<StreamFadeParams>,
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

fn build_span_highlights(
    spans: &StyledSpans,
    theme: &Theme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    if spans.runs.is_empty() {
        return Vec::new();
    }

    spans
        .runs
        .iter()
        .map(|run| {
            let style = match &run.kind {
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
            };

            (run.range.clone(), style)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render_code_block(
    language: Option<&SharedString>,
    code: &SharedString,
    line_count: usize,
    is_closed: bool,
    block_idx: usize,
    fade: Option<StreamFadeParams>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let block_key = SharedString::from(format!("{}-code-{block_idx}", ctx.row_key));
    let is_expanded = ctx.expanded_code_blocks.contains(&block_key);
    let code_font_size = theme.typography.code_font_size;

    let lang_label = language
        .cloned()
        .unwrap_or_else(|| SharedString::from("text"));

    let hidden_lines = if is_closed && !is_expanded && line_count > INITIAL_VISIBLE_CODE_LINES {
        line_count - INITIAL_VISIBLE_CODE_LINES
    } else {
        0
    };

    let visible_code: SharedString = if hidden_lines > 0 {
        let truncated: String = code
            .lines()
            .take(INITIAL_VISIBLE_CODE_LINES)
            .collect::<Vec<_>>()
            .join("\n");

        SharedString::from(truncated)
    } else {
        code.clone()
    };

    let highlighted_runs = peek_or_queue_code_highlight(
        language,
        &visible_code,
        is_closed,
        theme,
        pending_highlights,
    );

    let base_highlights: Vec<(Range<usize>, HighlightStyle)> = highlighted_runs
        .map(|runs| runs.as_ref().clone())
        .unwrap_or_default();

    let code_fade = (hidden_lines == 0).then_some(fade).flatten();

    let code_body_el: AnyElement = if let Some(sel_ctx) = ctx.selection {
        sel_ctx
            .wrap_streaming_text(
                visible_code,
                base_highlights,
                Vec::new(),
                language.cloned(),
                code_fade.map(StreamFadeSpec::Auto),
            )
            .into_any_element()
    } else if base_highlights.is_empty() {
        StyledText::new(visible_code).into_any_element()
    } else {
        StyledText::new(visible_code)
            .with_highlights(base_highlights)
            .into_any_element()
    };

    let hover_bg = theme.bg_control_hover;
    let hover_fg = theme.fg_primary;
    let copy_code_text = code.clone();

    let mut copy_btn = div()
        .id(SharedString::from(format!("{block_key}-copy")))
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
            on_copy(copy_code_text.clone(), window, cx);
        });
    }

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
        .child(
            div()
                .w_full()
                .px(px(12.0))
                .py(px(10.0))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(code_font_size))
                .line_height(px(code_font_size * 1.55))
                .text_color(theme.fg_primary)
                .child(code_body_el),
        );

    if hidden_lines > 0 || (is_closed && is_expanded && line_count > INITIAL_VISIBLE_CODE_LINES) {
        let toggle_label = if hidden_lines > 0 {
            tr!(cx, "chat.show_more_lines", count = hidden_lines)
        } else {
            tr!(cx, "chat.collapse_output")
        };

        let toggle_key = block_key.clone();
        let footer_hover_bg = theme.bg_control;

        let mut footer = div()
            .id(SharedString::from(format!("{block_key}-expand")))
            .flex()
            .items_center()
            .justify_center()
            .h(px(30.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(footer_hover_bg))
            .child(toggle_label);

        if let Some(on_toggle) = ctx.on_toggle_code_expand.as_ref().map(Rc::clone) {
            footer = footer.on_click(move |_event: &ClickEvent, window, cx| {
                on_toggle(toggle_key.clone(), window, cx);
            });
        }

        card = card.child(footer);
    }

    card.into_any_element()
}

fn render_mermaid_block(
    code: &SharedString,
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
        peek_or_queue_mermaid(code, theme, pending.mermaid)
    };

    if let Some(MermaidCacheEntry::Failed(reason)) = cache_entry {
        return render_mermaid_fallback_block(
            code,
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
    let hover_fg = theme.fg_primary;
    let title = tr!(cx, "mermaid.title");

    let toggle_to_diagram = {
        let key = block_key.clone();
        let debug_id = format!("{}-mermaid-diagram-tab-{block_idx}", ctx.row_key);
        let active = !show_code;

        let mut btn = div()
            .id(SharedString::from(format!("{block_key}-tab-diagram")))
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
            .child(tr!(cx, "mermaid.diagram_tab"));

        if show_code && let Some(on_toggle) = ctx.on_toggle_mermaid_code.as_ref().map(Rc::clone) {
            btn = btn.on_click(move |_event: &ClickEvent, window, cx| {
                cx.stop_propagation();

                on_toggle(key.clone(), window, cx);
            });
        }

        btn
    };

    let toggle_to_code = {
        let key = block_key.clone();
        let debug_id = format!("{}-mermaid-code-tab-{block_idx}", ctx.row_key);
        let active = show_code;

        let mut btn = div()
            .id(SharedString::from(format!("{block_key}-tab-code")))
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
            .child(tr!(cx, "mermaid.code_tab"));

        if !show_code && let Some(on_toggle) = ctx.on_toggle_mermaid_code.as_ref().map(Rc::clone) {
            btn = btn.on_click(move |_event: &ClickEvent, window, cx| {
                cx.stop_propagation();

                on_toggle(key.clone(), window, cx);
            });
        }

        btn
    };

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

    let copy_code_text = code.clone();

    let mut copy_btn = div()
        .id(SharedString::from(format!("{block_key}-copy")))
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
            cx.stop_propagation();

            on_copy(copy_code_text.clone(), window, cx);
        });
    }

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
            line_count,
            true,
            block_idx,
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
        Some(MermaidCacheEntry::Failed(_)) => div().into_any_element(),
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
    let hover_bg = theme.bg_control_hover;
    let hover_fg = theme.fg_primary;
    let copy_code_text = code.clone();

    let mut copy_btn = div()
        .id(SharedString::from(format!("{block_key}-fallback-copy")))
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
            cx.stop_propagation();

            on_copy(copy_code_text.clone(), window, cx);
        });
    }

    let code_body = render_code_body_section(
        Some(&SharedString::from("mermaid")),
        code,
        line_count,
        true,
        block_idx,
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

#[allow(clippy::too_many_arguments)]
fn render_code_body_section(
    language: Option<&SharedString>,
    code: &SharedString,
    line_count: usize,
    is_closed: bool,
    block_idx: usize,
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

    let visible_code: SharedString = if hidden_lines > 0 {
        let truncated: String = code
            .lines()
            .take(INITIAL_VISIBLE_CODE_LINES)
            .collect::<Vec<_>>()
            .join("\n");

        SharedString::from(truncated)
    } else {
        code.clone()
    };

    let highlighted_runs = peek_or_queue_code_highlight(
        language,
        &visible_code,
        is_closed,
        theme,
        pending_highlights,
    );

    let code_styled = match highlighted_runs {
        Some(runs) if !runs.is_empty() => {
            StyledText::new(visible_code.clone()).with_highlights(runs.iter().cloned())
        }
        _ => StyledText::new(visible_code.clone()),
    };

    let code_body_el: AnyElement = if let Some(sel_ctx) = ctx.selection {
        sel_ctx
            .wrap_text(code_styled, visible_code, Vec::new(), language.cloned())
            .into_any_element()
    } else {
        code_styled.into_any_element()
    };

    let body = div()
        .w_full()
        .px(px(12.0))
        .py(px(10.0))
        .font_family(theme.mono_font_family.clone())
        .text_size(px(code_font_size))
        .line_height(px(code_font_size * 1.55))
        .text_color(theme.fg_primary)
        .child(code_body_el)
        .into_any_element();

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

fn render_table(
    headers: &[StyledSpans],
    rows: &[Vec<StyledSpans>],
    fade: Option<StreamFadeParams>,
    ctx: &MarkdownRenderContext<'_>,
    theme: &Theme,
) -> AnyElement {
    let mut table = div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .overflow_hidden();

    if !headers.is_empty() {
        let mut header_row = div()
            .flex()
            .w_full()
            .bg(theme.bg_code)
            .border_b_1()
            .border_color(theme.border_subtle);

        for cell in headers {
            header_row = header_row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(10.0))
                    .py(px(7.0))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(render_selectable_spans(cell, fade, ctx, theme)),
            );
        }

        table = table.child(header_row);
    }

    for (row_idx, row) in rows.iter().enumerate() {
        let mut row_el = div().flex().w_full();

        if row_idx > 0 {
            row_el = row_el.border_t_1().border_color(theme.border_subtle);
        }

        for cell in row {
            row_el = row_el.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(10.0))
                    .py(px(7.0))
                    .text_size(px(13.0))
                    .text_color(theme.fg_primary)
                    .child(render_selectable_spans(cell, fade, ctx, theme)),
            );
        }

        table = table.child(row_el);
    }

    table.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_parser_extracts_standalone_and_inline_images() {
        let source = "Intro line\n\n![Architecture](./docs/arch.png)\n\nBefore ![Remote](https://example.com/pic.png) after";
        let blocks = parse_markdown_blocks(source, false);

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image { alt, src }
                if alt.as_ref() == "Architecture" && src.as_ref() == "./docs/arch.png"
        )));

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image { alt, src }
                if alt.as_ref() == "Remote" && src.as_ref() == "https://example.com/pic.png"
        )));

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Paragraph(spans) if spans.text.contains("Before")
        )));
    }
}
