//! Streaming-tolerant GFM Markdown block parser and GPUI block renderer.

pub use self::parser::{find_stable_markdown_split, parse_markdown_blocks};
pub use self::render::{MarkdownPendingRequests, MarkdownRenderContext, render_markdown_blocks};
pub use self::table::{
    TABLE_RESIZE_MAX_COL_WIDTH, TABLE_RESIZE_MIN_COL_WIDTH, TableColResizeHandler, TableColWidths,
};

pub(crate) use self::parser::{build_collapsed_code_preview, build_streaming_code_tail_preview};
pub(crate) use self::render::{collect_message_image_gallery, render_markdown_block_iter};

mod inline_math;
mod parser;
mod render;
mod table;

use std::ops::Range;

use gpui::SharedString;

use crate::cache_util::ContentDigest;
use crate::chat_find::FindSegmentKey;

pub const INITIAL_VISIBLE_CODE_LINES: usize = 160;
pub const INITIAL_VISIBLE_TABLE_ROWS: usize = 40;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineSpanType {
    Bold,
    Italic,
    BoldItalic,
    Code,
    Math,
    Strikethrough,
    Link(SharedString),
    FootnoteRef,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TableAlignment {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FootnoteItem {
    pub label: SharedString,
    pub blocks: Vec<MarkdownBlock>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineStyleRun {
    pub range: Range<usize>,
    pub ty: InlineSpanType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineMathSpan {
    pub range: Range<usize>,
    pub latex: SharedString,
    pub content_digest: ContentDigest,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StyledSpans {
    pub text: SharedString,
    pub runs: Vec<InlineStyleRun>,
    pub inline_maths: Vec<InlineMathSpan>,
}

impl StyledSpans {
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
        collapsed_preview: Option<SharedString>,
        line_count: usize,
        is_closed: bool,
        content_digest: ContentDigest,
        collapsed_digest: Option<ContentDigest>,
    },
    MathBlock {
        latex: SharedString,
        line_count: usize,
        is_closed: bool,
        content_digest: ContentDigest,
    },
    List {
        ordered_start: Option<u64>,
        items: Vec<ListItemBlock>,
    },
    BlockQuote(Vec<MarkdownBlock>),
    Table {
        alignments: Vec<TableAlignment>,
        headers: Vec<StyledSpans>,
        rows: Vec<Vec<StyledSpans>>,
        col_min_widths_bits: Vec<u32>,
    },
    Image {
        alt: SharedString,
        src: SharedString,
        src_digest: Option<ContentDigest>,
        dark_src: Option<SharedString>,
        dark_src_digest: Option<ContentDigest>,
        light_src: Option<SharedString>,
        light_src_digest: Option<ContentDigest>,
        href: Option<SharedString>,
        authored_width_px: Option<u32>,
        authored_height_px: Option<u32>,
    },
    Footnotes(Vec<FootnoteItem>),
    ThematicBreak,
}

pub(crate) const fn blockquote_child_block_idx(block_idx: usize, idx: usize) -> usize {
    block_idx * 17 + idx + 1
}

pub(crate) const fn list_item_child_block_idx(
    block_idx: usize,
    item_idx: usize,
    child_idx: usize,
) -> usize {
    block_idx * 31 + item_idx * 7 + child_idx + 1
}

pub(crate) const fn footnote_child_block_idx(
    block_idx: usize,
    item_idx: usize,
    child_idx: usize,
) -> usize {
    block_idx * 41 + item_idx * 11 + child_idx + 1
}

pub(crate) fn code_block_key(row_key: &str, block_idx: usize) -> SharedString {
    SharedString::from(format!("{row_key}-code-{block_idx}"))
}

pub(crate) fn table_block_key(row_key: &str, block_idx: usize) -> SharedString {
    SharedString::from(format!("{row_key}-table-{block_idx}"))
}

pub(crate) const fn is_cjk_closing_punct(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。' | '、' | '；' | '：' | '！' | '？' | '）' | '】' | '》' | '」' | '』'
    )
}

pub(crate) fn count_byte_run(bytes: &[u8], start: usize, target: u8) -> usize {
    bytes[start..].iter().take_while(|&&b| b == target).count()
}

pub(crate) fn find_closing_dollar_math(
    bytes: &[u8],
    start: usize,
    delim_len: usize,
) -> Option<usize> {
    let mut idx = start;

    while idx < bytes.len() {
        if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
            idx += 2;
        } else if delim_len == 1 && bytes[idx] == b'\n' {
            return None;
        } else if bytes[idx] == b'$' {
            let run = count_byte_run(bytes, idx, b'$');
            if run == delim_len {
                return Some(idx + run);
            }
            idx += run;
        } else {
            idx += 1;
        }
    }

    None
}

/// Shared inline byte scanner for balanced backtick spans, backslash escapes, and `$`/`$$` math.
pub(crate) struct MarkdownInlineScanner<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) idx: usize,
    pub(crate) open_backticks: Option<usize>,
}

impl<'a> MarkdownInlineScanner<'a> {
    pub(crate) const fn new(bytes: &'a [u8], start: usize) -> Self {
        Self {
            bytes,
            idx: start,
            open_backticks: None,
        }
    }

    /// Consumes one step inside an active backtick span or opens a new backtick span.
    pub(crate) fn step_backtick(&mut self) -> bool {
        if let Some(expected) = self.open_backticks {
            if self.bytes[self.idx] == b'`' {
                let run = count_byte_run(self.bytes, self.idx, b'`');
                if run == expected {
                    self.open_backticks = None;
                }
                self.idx += run;
            } else {
                self.idx += 1;
            }

            return true;
        }

        if self.bytes[self.idx] == b'`' {
            let run = count_byte_run(self.bytes, self.idx, b'`');
            self.open_backticks = Some(run);
            self.idx += run;
            return true;
        }

        false
    }

    /// Skips backtick code spans, backslash escapes, and balanced `$` or `$$` math spans.
    pub(crate) fn skip_protected(&mut self) -> bool {
        if self.step_backtick() {
            return true;
        }
        if self.bytes[self.idx] == b'\\' && self.idx + 1 < self.bytes.len() {
            self.idx += 2;
            return true;
        }

        if self.bytes[self.idx] == b'$' {
            let run = count_byte_run(self.bytes, self.idx, b'$');
            self.idx = (run <= 2)
                .then(|| find_closing_dollar_math(self.bytes, self.idx + run, run))
                .flatten()
                .unwrap_or(self.idx + run);
            return true;
        }

        false
    }
}

/// Leaf node yielded in render order by [`walk_markdown_block_tree`].
pub(crate) enum MarkdownTreeNode<'a> {
    HeadingOrParagraph {
        segment_key: FindSegmentKey,
        spans: &'a StyledSpans,
    },
    ListItemSpans {
        segment_key: FindSegmentKey,
        spans: &'a StyledSpans,
    },
    CodeBlock {
        block_idx: usize,
        segment_key: FindSegmentKey,
        code: &'a SharedString,
        collapsed_preview: Option<&'a SharedString>,
        line_count: usize,
        is_closed: bool,
    },
    MathBlock {
        segment_key: FindSegmentKey,
        latex: &'a SharedString,
    },
    Table {
        block_idx: usize,
        segment_key: FindSegmentKey,
        headers: &'a [StyledSpans],
        rows: &'a [Vec<StyledSpans>],
    },
    Image {
        block_idx: usize,
        block: &'a MarkdownBlock,
    },
}

/// Walks `block` and all nested blockquotes, lists, and footnotes in exact render order.
pub(crate) fn walk_markdown_block_tree<'a>(
    block: &'a MarkdownBlock,
    block_idx: usize,
    segment_key: FindSegmentKey,
    visit: &mut impl FnMut(MarkdownTreeNode<'a>),
) {
    match block {
        MarkdownBlock::Heading { spans, .. } | MarkdownBlock::Paragraph(spans) => {
            visit(MarkdownTreeNode::HeadingOrParagraph { segment_key, spans });
        }
        MarkdownBlock::CodeBlock {
            code,
            collapsed_preview,
            line_count,
            is_closed,
            ..
        } => visit(MarkdownTreeNode::CodeBlock {
            block_idx,
            segment_key,
            code,
            collapsed_preview: collapsed_preview.as_ref(),
            line_count: *line_count,
            is_closed: *is_closed,
        }),
        MarkdownBlock::MathBlock { latex, .. } => {
            visit(MarkdownTreeNode::MathBlock { segment_key, latex });
        }
        MarkdownBlock::List { items, .. } => {
            for (item_idx, item) in items.iter().enumerate() {
                if !item.spans.is_empty() {
                    visit(MarkdownTreeNode::ListItemSpans {
                        segment_key: segment_key.list_item_spans(item_idx),
                        spans: &item.spans,
                    });
                }

                for (child_idx, child) in item.children.iter().enumerate() {
                    walk_markdown_block_tree(
                        child,
                        list_item_child_block_idx(block_idx, item_idx, child_idx),
                        segment_key.list_item_child(item_idx, child_idx),
                        visit,
                    );
                }
            }
        }
        MarkdownBlock::BlockQuote(children) => {
            for (child_idx, child) in children.iter().enumerate() {
                walk_markdown_block_tree(
                    child,
                    blockquote_child_block_idx(block_idx, child_idx),
                    segment_key.blockquote_child(child_idx),
                    visit,
                );
            }
        }
        MarkdownBlock::Table { headers, rows, .. } => visit(MarkdownTreeNode::Table {
            block_idx,
            segment_key,
            headers,
            rows,
        }),
        MarkdownBlock::Footnotes(items) => {
            for (item_idx, item) in items.iter().enumerate() {
                for (child_idx, child) in item.blocks.iter().enumerate() {
                    walk_markdown_block_tree(
                        child,
                        footnote_child_block_idx(block_idx, item_idx, child_idx),
                        segment_key.footnote_child(item_idx, child_idx),
                        visit,
                    );
                }
            }
        }
        MarkdownBlock::Image { .. } => visit(MarkdownTreeNode::Image { block_idx, block }),
        MarkdownBlock::ThematicBreak => {}
    }
}

pub(crate) struct VisibleCodeSlice {
    pub text: SharedString,
    pub digest: Option<ContentDigest>,
    pub hidden_lines: usize,
    pub streaming_hidden_lines: usize,
    pub using_preview: bool,
}

/// Resolves the visible code text and digest for a closed or streaming code block.
pub(crate) fn resolve_visible_code_slice(
    code: &SharedString,
    collapsed_preview: Option<&SharedString>,
    content_digest: ContentDigest,
    collapsed_digest: Option<ContentDigest>,
    line_count: usize,
    is_closed: bool,
    is_expanded: bool,
) -> VisibleCodeSlice {
    let overflow = line_count.saturating_sub(INITIAL_VISIBLE_CODE_LINES);

    let hidden_lines = if is_closed && !is_expanded {
        overflow
    } else {
        0
    };

    let streaming_hidden_lines = if !is_closed { overflow } else { 0 };

    let (text, digest, using_preview) = if hidden_lines > 0 {
        if let Some(preview) = collapsed_preview {
            (preview.clone(), collapsed_digest, true)
        } else if let Some(preview) = build_collapsed_code_preview(code, line_count) {
            (preview, None, true)
        } else {
            (code.clone(), None, false)
        }
    } else if streaming_hidden_lines > 0 {
        if let Some(tail) = collapsed_preview
            .cloned()
            .or_else(|| build_streaming_code_tail_preview(code, line_count))
        {
            (tail, None, true)
        } else {
            (code.clone(), None, false)
        }
    } else {
        (code.clone(), is_closed.then_some(content_digest), false)
    };

    VisibleCodeSlice {
        text,
        digest,
        hidden_lines,
        streaming_hidden_lines,
        using_preview,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_paragraph(source: &str, streaming: bool) -> StyledSpans {
        match parse_markdown_blocks(source, streaming).into_iter().next() {
            Some(MarkdownBlock::Paragraph(spans)) => spans,
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    fn has_run(spans: &StyledSpans, pred: impl Fn(&InlineSpanType) -> bool) -> bool {
        spans.runs.iter().any(|run| pred(&run.ty))
    }

    #[test]
    fn table_preserves_alignments_pads_short_rows_and_converts_cell_images() {
        let blocks = parse_markdown_blocks(
            "| Name | Status | Count |\n| :--- | :---: | ---: |\n| Alpha | [![CI](https://img.example.com/ci.svg)](https://ci.example.com) | 42 |\n| Beta |",
            false,
        );

        let MarkdownBlock::Table {
            alignments,
            headers,
            rows,
            ..
        } = &blocks[0]
        else {
            panic!("expected table");
        };

        assert_eq!(
            alignments,
            &vec![
                TableAlignment::Left,
                TableAlignment::Center,
                TableAlignment::Right
            ]
        );
        assert_eq!((headers.len(), rows.len(), rows[1].len()), (3, 2, 3));
        assert_eq!(rows[0][1].text.as_ref(), "CI");
        assert!(has_run(
            &rows[0][1],
            |ty| matches!(ty, InlineSpanType::Link(u) if u.as_ref() == "https://ci.example.com")
        ));
    }

    #[test]
    fn streaming_closes_dangling_links_images_emphasis_and_backticks() {
        let spans = first_paragraph("See [API docs](https://docs.rs/gpui", true);
        assert_eq!(spans.text.as_ref(), "See API docs");
        assert!(!has_run(&spans, |ty| matches!(ty, InlineSpanType::Link(_))));

        let code_spans = first_paragraph("Open [`markdown.rs`](file:///c:/Projects", true);
        assert_eq!(code_spans.text.as_ref(), "Open markdown.rs");
        assert!(has_run(&code_spans, |ty| matches!(
            ty,
            InlineSpanType::Code
        )));

        let partial_img = parse_markdown_blocks("Before ![arch](./docs/ar", true);

        assert!(
            !partial_img
                .iter()
                .any(|b| matches!(b, MarkdownBlock::Image { .. }))
        );

        let nested = first_paragraph("Try **bold and *italic", true);
        assert_eq!(nested.text.as_ref(), "Try bold and italic");
        assert!(has_run(&nested, |ty| matches!(
            ty,
            InlineSpanType::BoldItalic
        )));

        assert!(has_run(
            &first_paragraph("Use ``code with `tick", true),
            |ty| matches!(ty, InlineSpanType::Code)
        ));
        assert!(!has_run(
            &first_paragraph("Keep \\*literal and 2 * 3 = 6", true),
            |ty| matches!(ty, InlineSpanType::Italic)
        ));
    }

    #[test]
    fn gfm_autolinks_bare_urls_and_skips_code_and_existing_links() {
        let spans = first_paragraph(
            "Visit https://example.com/a, (https://en.wikipedia.org/wiki/Rust_(lang))! Also www.rust-lang.org/learn，以及 http://localhost:8080/api；跳过 `https://skip.me`。",
            false,
        );

        let links: Vec<(&str, &str)> = spans
            .runs
            .iter()
            .filter_map(|r| match &r.ty {
                InlineSpanType::Link(href) => Some((&spans.text[r.range.clone()], href.as_ref())),
                _ => None,
            })
            .collect();

        assert_eq!(
            links,
            vec![
                ("https://example.com/a", "https://example.com/a"),
                (
                    "https://en.wikipedia.org/wiki/Rust_(lang)",
                    "https://en.wikipedia.org/wiki/Rust_(lang)"
                ),
                ("www.rust-lang.org/learn", "https://www.rust-lang.org/learn"),
                ("http://localhost:8080/api", "http://localhost:8080/api"),
            ]
        );
    }

    #[test]
    fn footnotes_assign_consistent_ordinals_and_collect_definitions() {
        let blocks = parse_markdown_blocks(
            "Claim one[^alpha] and two[^beta].\n\n[^beta]: Second note.\n[^alpha]: First note.",
            false,
        );

        let MarkdownBlock::Paragraph(spans) = &blocks[0] else {
            panic!("expected paragraph");
        };

        assert_eq!(spans.text.as_ref(), "Claim one[1] and two[2].");
        assert_eq!(
            spans
                .runs
                .iter()
                .filter(|r| matches!(r.ty, InlineSpanType::FootnoteRef))
                .count(),
            2
        );

        let MarkdownBlock::Footnotes(items) = blocks.last().expect("footnotes block") else {
            panic!("expected footnotes block");
        };

        assert_eq!(items.len(), 2);
        assert_eq!(
            (items[0].label.as_ref(), items[1].label.as_ref()),
            ("1", "2")
        );
        assert!(
            matches!(&items[0].blocks[0], MarkdownBlock::Paragraph(s) if s.text.as_ref() == "First note.")
        );
        assert!(
            matches!(&items[1].blocks[0], MarkdownBlock::Paragraph(s) if s.text.as_ref() == "Second note.")
        );
    }

    #[test]
    fn latex_delimiters_parse_block_and_inline_math_while_ignoring_code_and_escapes() {
        let blocks = parse_markdown_blocks(
            concat!(
                "Inline $E = mc^2$ and \\( a^2 + b^2 = c^2 \\).\n\n",
                "$$\n\\sum_{i=1}^n i = \\frac{n(n+1)}{2}\n$$\n\n",
                "\\[\n\\int_0^1 x^2\\,dx = \\frac{1}{3}\n\\]\n\n",
                "```math\n\\det(A) = 0\n```\n\n",
                "```latex\n\\documentclass{article}\n```\n\n",
                "Keep `$x$` and \\$5 and \\\\(not math\\\\) literal."
            ),
            false,
        );

        let MarkdownBlock::Paragraph(first_p) = &blocks[0] else {
            panic!("expected opening paragraph");
        };

        assert_eq!(first_p.inline_maths.len(), 2);
        assert_eq!(first_p.inline_maths[0].latex.as_ref(), "E = mc^2");
        assert_eq!(first_p.inline_maths[1].latex.as_ref(), "a^2 + b^2 = c^2");
        assert_eq!(
            &first_p.text[first_p.inline_maths[0].range.clone()],
            "E = mc^2"
        );
        assert_eq!(
            first_p
                .runs
                .iter()
                .filter(|r| matches!(r.ty, InlineSpanType::Math))
                .count(),
            2
        );

        let math_blocks: Vec<&str> = blocks
            .iter()
            .filter_map(|b| match b {
                MarkdownBlock::MathBlock {
                    latex,
                    is_closed: true,
                    content_digest,
                    ..
                } => {
                    assert_ne!(*content_digest, ContentDigest::ZERO);
                    Some(latex.as_ref())
                }
                _ => None,
            })
            .collect();

        assert_eq!(
            math_blocks,
            vec![
                "\\sum_{i=1}^n i = \\frac{n(n+1)}{2}",
                "\\int_0^1 x^2\\,dx = \\frac{1}{3}",
                "\\det(A) = 0",
            ]
        );
        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::CodeBlock { language, code, is_closed: true, .. }
                if language.as_deref() == Some("latex") && code.contains("\\documentclass")
        )));

        let Some(MarkdownBlock::Paragraph(last_p)) = blocks.last() else {
            panic!("expected trailing literal paragraph");
        };

        assert!(last_p.inline_maths.is_empty());
    }

    #[test]
    fn currency_and_shell_vars_do_not_false_positive_as_inline_math() {
        let spans = first_paragraph(
            "Prices are $5, $10-$20, or $5 to $10 per seat; env is $HOME/$USER.",
            false,
        );

        assert!(
            spans.inline_maths.is_empty(),
            "unexpected: {:?}",
            spans.inline_maths
        );
        assert!(spans.text.contains("$10-$20") && spans.text.contains("$HOME/$USER"));
    }

    #[test]
    fn streaming_math_blocks_stay_stable_across_blank_lines_and_unclosed_tails() {
        assert_eq!(
            find_stable_markdown_split("Intro\n\n$$\na = 1\n\nb = 2\n"),
            "Intro\n\n".len()
        );
        assert_eq!(
            find_stable_markdown_split("Intro\n\n$$\na = 1\n\nb = 2\n$$\nTail"),
            "Intro\n\n$$\na = 1\n\nb = 2\n$$\n".len()
        );

        for (src, expected_latex) in [
            ("Before\n\n$$\n\\frac{a}{b", "\\frac{a}{b"),
            ("Before\n\n\\[\nx + y", "x + y"),
            ("```math\nx^2 + 1", "x^2 + 1"),
        ] {
            let parsed = parse_markdown_blocks(src, true);

            assert!(matches!(
                parsed.last(),
                Some(MarkdownBlock::MathBlock {
                    latex,
                    is_closed: false,
                    content_digest,
                    ..
                }) if latex.as_ref() == expected_latex && *content_digest == ContentDigest::ZERO
            ));
        }

        let mul_spans = first_paragraph("Compute $a * b$ then next", true);
        assert_eq!(mul_spans.inline_maths.len(), 1);
        assert!(!has_run(&mul_spans, |ty| matches!(
            ty,
            InlineSpanType::Italic
        )));
    }

    #[test]
    fn html_img_and_picture_parse_theme_sources_dimensions_and_links() {
        let blocks = parse_markdown_blocks(
            concat!(
                "<!-- <img src=\"./ignored.png\" alt=\"Hidden\"> -->\n\n",
                "<picture>\n",
                "  <source media=\"(prefers-color-scheme: dark)\" srcset=\"./arch-dark.png 1x, ./arch-dark@2x.png 2x\">\n",
                "  <source media=\"(prefers-color-scheme: light)\" srcset=\"./arch-light.png\">\n",
                "  <img src=\"./arch.png\" alt=\"Architecture &amp; Flow\" width=\"420px\" height=\"240\">\n",
                "</picture>\n\n",
                "<a href=\"https://example.com/spec\"><img src=\"./badge.svg\" alt=\"Build\"></a>\n\n",
                "Before <img src=\"C:\\tmp\\shot.png\" width=\"300\"> after"
            ),
            false,
        );

        assert!(!blocks.iter().any(
            |b| matches!(b, MarkdownBlock::Image { src, .. } if src.as_ref() == "./ignored.png")
        ));
        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image {
                alt, src, dark_src, light_src, href: None,
                authored_width_px: Some(420), authored_height_px: Some(240), ..
            } if alt.as_ref() == "Architecture & Flow"
                && src.as_ref() == "./arch.png"
                && dark_src.as_deref() == Some("./arch-dark.png")
                && light_src.as_deref() == Some("./arch-light.png")
        )));
        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image { alt, src, href, .. }
                if alt.as_ref() == "Build"
                    && src.as_ref() == "./badge.svg"
                    && href.as_deref() == Some("https://example.com/spec")
        )));
        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image { src, authored_width_px: Some(300), authored_height_px: None, .. }
                if src.as_ref() == r"C:\tmp\shot.png"
        )));
    }
}
