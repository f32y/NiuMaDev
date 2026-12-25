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

#[cfg(test)]
mod tests {
    use nmd_ui::Theme;

    use super::render::build_span_highlights;
    use super::*;

    #[test]
    fn markdown_parser_extracts_standalone_and_inline_images() {
        let source = "Intro line\n\n![Architecture](./docs/arch.png)\n\nBefore ![Remote](https://example.com/pic.png) after";
        let blocks = parse_markdown_blocks(source, false);

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image {
                alt,
                src,
                href: None,
                ..
            } if alt.as_ref() == "Architecture" && src.as_ref() == "./docs/arch.png"
        )));

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image {
                alt,
                src,
                href: None,
                ..
            } if alt.as_ref() == "Remote" && src.as_ref() == "https://example.com/pic.png"
        )));

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Paragraph(spans) if spans.text.contains("Before")
        )));
    }

    #[test]
    fn linked_inline_code_and_overlapping_highlights_merge_without_overlap() {
        let source =
            "Open [`chat_view.rs`](file:///repo/chat_view.rs) and **[docs](https://example.com)**";
        let blocks = parse_markdown_blocks(source, false);

        let MarkdownBlock::Paragraph(spans) = &blocks[0] else {
            panic!("expected paragraph");
        };

        let code_range = spans
            .runs
            .iter()
            .find_map(|run| matches!(run.ty, InlineSpanType::Code).then(|| run.range.clone()))
            .expect("inline code run");
        assert_eq!(&spans.text[code_range.clone()], "chat_view.rs");

        assert!(spans.runs.iter().any(|run| {
            run.range == code_range
                && matches!(&run.ty, InlineSpanType::Link(url) if url.as_ref() == "file:///repo/chat_view.rs")
        }));
        let theme = Theme::default_dark();
        let highlights = build_span_highlights(spans, &theme);

        for pair in highlights.windows(2) {
            assert!(
                pair[0].0.end <= pair[1].0.start,
                "merged highlights must stay strictly non-overlapping"
            );
        }

        let merged_code = highlights
            .iter()
            .find(|(range, _)| *range == code_range)
            .map(|(_, style)| *style)
            .expect("merged style for linked code");
        assert_eq!(merged_code.background_color, Some(theme.bg_inline_code));
        assert_eq!(merged_code.color, Some(theme.accent));
        assert!(merged_code.underline.is_some());
    }

    #[test]
    fn table_preserves_alignments_pads_short_rows_and_converts_cell_images() {
        let source = "| Name | Status | Count |\n| :--- | :---: | ---: |\n| Alpha | [![CI](https://img.example.com/ci.svg)](https://ci.example.com) | 42 |\n| Beta |";
        let blocks = parse_markdown_blocks(source, false);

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
                TableAlignment::Right,
            ]
        );
        assert_eq!(headers.len(), 3);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].len(), 3);
        assert_eq!(rows[0][1].text.as_ref(), "CI");
        assert!(rows[0][1].runs.iter().any(|run| {
            matches!(&run.ty, InlineSpanType::Link(url) if url.as_ref() == "https://ci.example.com")
        }));
    }

    #[test]
    fn streaming_closes_dangling_links_images_emphasis_and_backticks() {
        let partial_link = parse_markdown_blocks("See [API docs](https://docs.rs/gpui", true);

        let MarkdownBlock::Paragraph(spans) = &partial_link[0] else {
            panic!("expected paragraph");
        };

        assert_eq!(spans.text.as_ref(), "See API docs");
        assert!(
            !spans
                .runs
                .iter()
                .any(|run| matches!(run.ty, InlineSpanType::Link(_)))
        );

        let partial_code_link =
            parse_markdown_blocks("Open [`markdown.rs`](file:///c:/Projects", true);

        let MarkdownBlock::Paragraph(code_spans) = &partial_code_link[0] else {
            panic!("expected paragraph");
        };

        assert_eq!(code_spans.text.as_ref(), "Open markdown.rs");
        assert!(
            code_spans
                .runs
                .iter()
                .any(|run| matches!(run.ty, InlineSpanType::Code))
        );

        let partial_img = parse_markdown_blocks("Before ![arch](./docs/ar", true);

        assert!(
            !partial_img
                .iter()
                .any(|b| matches!(b, MarkdownBlock::Image { .. }))
        );

        let nested_delim = parse_markdown_blocks("Try **bold and *italic", true);

        let MarkdownBlock::Paragraph(nested_spans) = &nested_delim[0] else {
            panic!("expected paragraph");
        };

        assert_eq!(nested_spans.text.as_ref(), "Try bold and italic");
        assert!(
            nested_spans
                .runs
                .iter()
                .any(|run| matches!(run.ty, InlineSpanType::BoldItalic))
        );

        let multi_tick = parse_markdown_blocks("Use ``code with `tick", true);

        let MarkdownBlock::Paragraph(tick_spans) = &multi_tick[0] else {
            panic!("expected paragraph");
        };

        assert!(
            tick_spans
                .runs
                .iter()
                .any(|run| matches!(run.ty, InlineSpanType::Code))
        );

        let escaped = parse_markdown_blocks("Keep \\*literal and 2 * 3 = 6", true);

        let MarkdownBlock::Paragraph(escaped_spans) = &escaped[0] else {
            panic!("expected paragraph");
        };

        assert!(
            !escaped_spans
                .runs
                .iter()
                .any(|run| matches!(run.ty, InlineSpanType::Italic))
        );
    }

    #[test]
    fn linked_images_preserve_href_and_surrounding_link_text() {
        let source = "[![Diagram](./docs/arch.png)](https://example.com/spec)\n\n[See ![Pic](https://example.com/p.png) details](https://example.com/post)";
        let blocks = parse_markdown_blocks(source, false);

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image {
                alt,
                src,
                href,
                ..
            } if alt.as_ref() == "Diagram"
                && src.as_ref() == "./docs/arch.png"
                && href.as_deref() == Some("https://example.com/spec")
        )));

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image { src, href, .. }
                if src.as_ref() == "https://example.com/p.png"
                    && href.as_deref() == Some("https://example.com/post")
        )));

        assert!(blocks.iter().any(|b| match b {
            MarkdownBlock::Paragraph(spans) if spans.text.contains("details") => {
                spans.runs.iter().any(|run| {
                    matches!(&run.ty, InlineSpanType::Link(url) if url.as_ref() == "https://example.com/post")
                })
            }
            _ => false,
        }));
    }

    #[test]
    fn gfm_autolinks_bare_urls_and_skips_code_and_existing_links() {
        let source = "Visit https://example.com/a, (https://en.wikipedia.org/wiki/Rust_(lang))! Also www.rust-lang.org/learn，以及 http://localhost:8080/api；跳过 `https://skip.me`。";
        let blocks = parse_markdown_blocks(source, false);

        let MarkdownBlock::Paragraph(spans) = &blocks[0] else {
            panic!("expected paragraph");
        };

        let links: Vec<(&str, &str)> = spans
            .runs
            .iter()
            .filter_map(|run| match &run.ty {
                InlineSpanType::Link(href) => Some((&spans.text[run.range.clone()], href.as_ref())),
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
        let source =
            "Claim one[^alpha] and two[^beta].\n\n[^beta]: Second note.\n[^alpha]: First note.";
        let blocks = parse_markdown_blocks(source, false);

        let MarkdownBlock::Paragraph(spans) = &blocks[0] else {
            panic!("expected paragraph");
        };

        assert_eq!(spans.text.as_ref(), "Claim one[1] and two[2].");
        assert_eq!(
            spans
                .runs
                .iter()
                .filter(|run| matches!(run.ty, InlineSpanType::FootnoteRef))
                .count(),
            2
        );

        let MarkdownBlock::Footnotes(items) = blocks.last().expect("footnotes block") else {
            panic!("expected footnotes block");
        };

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].label.as_ref(), "1");
        assert_eq!(items[1].label.as_ref(), "2");

        assert!(matches!(
            &items[0].blocks[0],
            MarkdownBlock::Paragraph(s) if s.text.as_ref() == "First note."
        ));
        assert!(matches!(
            &items[1].blocks[0],
            MarkdownBlock::Paragraph(s) if s.text.as_ref() == "Second note."
        ));
    }

    #[test]
    fn streaming_code_tail_preview_keeps_last_initial_visible_lines() {
        let short: String = (1..=INITIAL_VISIBLE_CODE_LINES)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(build_streaming_code_tail_preview(&short, INITIAL_VISIBLE_CODE_LINES).is_none());

        let total = INITIAL_VISIBLE_CODE_LINES + 25;
        let long: String = (1..=total)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = build_streaming_code_tail_preview(&long, total).expect("tail slice");
        let tail_lines: Vec<&str> = tail.lines().collect();
        assert_eq!(tail_lines.len(), INITIAL_VISIBLE_CODE_LINES);
        assert_eq!(tail_lines.first().copied(), Some("line 26"));
        assert_eq!(tail_lines.last().copied(), Some("line 185"));

        let long_trailing_nl = format!("{long}\n");
        let tail_nl = build_streaming_code_tail_preview(&long_trailing_nl, total)
            .expect("tail slice with trailing newline");
        let tail_nl_lines: Vec<&str> = tail_nl.lines().collect();
        assert_eq!(tail_nl_lines.len(), INITIAL_VISIBLE_CODE_LINES);
        assert_eq!(tail_nl_lines.first().copied(), Some("line 26"));
        assert_eq!(tail_nl_lines.last().copied(), Some("line 185"));
    }

    #[test]
    fn latex_delimiters_parse_block_and_inline_math_while_ignoring_code_and_escapes() {
        let source = concat!(
            "Inline $E = mc^2$ and \\( a^2 + b^2 = c^2 \\).\n\n",
            "$$\n\\sum_{i=1}^n i = \\frac{n(n+1)}{2}\n$$\n\n",
            "\\[\n\\int_0^1 x^2\\,dx = \\frac{1}{3}\n\\]\n\n",
            "```math\n\\det(A) = 0\n```\n\n",
            "```latex\n\\documentclass{article}\n```\n\n",
            "Keep `$x$` and \\$5 and \\\\(not math\\\\) literal."
        );
        let blocks = parse_markdown_blocks(source, false);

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
        assert!(
            first_p
                .runs
                .iter()
                .filter(|run| matches!(run.ty, InlineSpanType::Math))
                .count()
                == 2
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

        assert!(
            last_p.inline_maths.is_empty(),
            "code spans and escaped delimiters must not parse as math"
        );
    }

    #[test]
    fn currency_and_shell_vars_do_not_false_positive_as_inline_math() {
        let source = "Prices are $5, $10-$20, or $5 to $10 per seat; env is $HOME/$USER.";
        let blocks = parse_markdown_blocks(source, false);

        let MarkdownBlock::Paragraph(spans) = &blocks[0] else {
            panic!("expected paragraph");
        };

        assert!(
            spans.inline_maths.is_empty(),
            "unexpected inline math detected: {:?}",
            spans.inline_maths
        );
        assert!(spans.text.contains("$10-$20"));
        assert!(spans.text.contains("$HOME/$USER"));
    }

    #[test]
    fn streaming_math_blocks_stay_stable_across_blank_lines_and_unclosed_tails() {
        let with_blank = "Intro\n\n$$\na = 1\n\nb = 2\n";

        assert_eq!(
            find_stable_markdown_split(with_blank),
            "Intro\n\n".len(),
            "must not split inside unclosed multi-line math block"
        );

        let closed = "Intro\n\n$$\na = 1\n\nb = 2\n$$\nTail";
        assert_eq!(
            find_stable_markdown_split(closed),
            "Intro\n\n$$\na = 1\n\nb = 2\n$$\n".len()
        );
        let unclosed_dollar = parse_markdown_blocks("Before\n\n$$\n\\frac{a}{b", true);

        assert!(matches!(
            unclosed_dollar.last(),
            Some(MarkdownBlock::MathBlock {
                latex,
                is_closed: false,
                content_digest,
                ..
            }) if latex.as_ref() == "\\frac{a}{b" && *content_digest == ContentDigest::ZERO
        ));

        let unclosed_bracket = parse_markdown_blocks("Before\n\n\\[\nx + y", true);

        assert!(matches!(
            unclosed_bracket.last(),
            Some(MarkdownBlock::MathBlock {
                latex,
                is_closed: false,
                ..
            }) if latex.as_ref() == "x + y"
        ));

        let unclosed_fence = parse_markdown_blocks("```math\nx^2 + 1", true);

        assert!(matches!(
            unclosed_fence.last(),
            Some(MarkdownBlock::MathBlock {
                latex,
                is_closed: false,
                ..
            }) if latex.as_ref() == "x^2 + 1"
        ));

        let mul_stream = parse_markdown_blocks("Compute $a * b$ then next", true);

        let MarkdownBlock::Paragraph(mul_spans) = &mul_stream[0] else {
            panic!("expected paragraph");
        };

        assert_eq!(mul_spans.inline_maths.len(), 1);
        assert!(
            !mul_spans
                .runs
                .iter()
                .any(|run| matches!(run.ty, InlineSpanType::Italic)),
            "asterisks inside inline math must not trigger dangling emphasis closure"
        );
    }

    #[test]
    fn display_math_in_headings_and_tables_degrades_to_inline_math() {
        let source = "# Title $$x^2$$\n\n| Expr |\n| --- |\n| $$a + b$$ |";
        let blocks = parse_markdown_blocks(source, false);

        let MarkdownBlock::Heading { spans, .. } = &blocks[0] else {
            panic!("expected heading");
        };

        assert_eq!(spans.inline_maths.len(), 1);
        assert_eq!(spans.inline_maths[0].latex.as_ref(), "x^2");

        let MarkdownBlock::Table { rows, .. } = &blocks[1] else {
            panic!("expected table");
        };

        assert_eq!(rows[0][0].inline_maths.len(), 1);
        assert_eq!(rows[0][0].inline_maths[0].latex.as_ref(), "a + b");
    }

    #[test]
    fn table_column_min_widths_keep_short_columns_compact_for_six_col_tables() {
        let source = concat!(
            "| 序号 | 功能说明 | 状态 | 数量 | 耗时 | 占比 |\n",
            "| ---: | --- | :---: | ---: | ---: | ---: |\n",
            "| 1 | 这是一段中等长度的中文说明文字用于验证列宽分配 | 完成 | 128 | 1.2s | 42% |\n",
            "| 2 | 另一条常规表格描述内容 | 运行 | 64 | 0.8s | 21% |"
        );
        let blocks = parse_markdown_blocks(source, false);

        let MarkdownBlock::Table {
            col_min_widths_bits,
            ..
        } = &blocks[0]
        else {
            panic!("expected table block");
        };

        let widths: Vec<f32> = col_min_widths_bits
            .iter()
            .map(|&bits| f32::from_bits(bits))
            .collect();

        assert_eq!(widths.len(), 6);
        assert!(
            widths[0] <= 56.0,
            "index column should be compact, got {}",
            widths[0]
        );
        assert!(
            widths[1] <= 220.0 && widths[1] >= 160.0,
            "Chinese description column should stay bounded for wrapping, got {}",
            widths[1]
        );

        for &col_w in &widths[2..] {
            assert!(
                col_w <= 68.0,
                "short status/numeric columns should stay compact, got {col_w}"
            );
        }

        let total_min_w: f32 = widths.iter().sum();
        assert!(
            total_min_w < 600.0,
            "6-column table total min width should comfortably fit default chat width, got {total_min_w}"
        );
    }

    #[test]
    fn html_img_and_picture_parse_theme_sources_dimensions_and_links() {
        let source = concat!(
            "<!-- <img src=\"./ignored.png\" alt=\"Hidden\"> -->\n\n",
            "<picture>\n",
            "  <source media=\"(prefers-color-scheme: dark)\" srcset=\"./arch-dark.png 1x, ./arch-dark@2x.png 2x\">\n",
            "  <source media=\"(prefers-color-scheme: light)\" srcset=\"./arch-light.png\">\n",
            "  <img src=\"./arch.png\" alt=\"Architecture &amp; Flow\" width=\"420px\" height=\"240\">\n",
            "</picture>\n\n",
            "<a href=\"https://example.com/spec\"><img src=\"./badge.svg\" alt=\"Build\"></a>\n\n",
            "Before <img src=\"C:\\tmp\\shot.png\" width=\"300\"> after"
        );
        let blocks = parse_markdown_blocks(source, false);

        assert!(
            !blocks.iter().any(|b| matches!(
                b,
                MarkdownBlock::Image { src, .. } if src.as_ref() == "./ignored.png"
            )),
            "commented HTML img tag must be ignored"
        );

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image {
                alt,
                src,
                dark_src,
                light_src,
                href: None,
                authored_width_px: Some(420),
                authored_height_px: Some(240),
                ..
            } if alt.as_ref() == "Architecture & Flow"
                && src.as_ref() == "./arch.png"
                && dark_src.as_deref() == Some("./arch-dark.png")
                && light_src.as_deref() == Some("./arch-light.png")
        )));

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image {
                alt,
                src,
                href,
                ..
            } if alt.as_ref() == "Build"
                && src.as_ref() == "./badge.svg"
                && href.as_deref() == Some("https://example.com/spec")
        )));

        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::Image {
                src,
                authored_width_px: Some(300),
                authored_height_px: None,
                ..
            } if src.as_ref() == r"C:\tmp\shot.png"
        )));
    }

    #[test]
    fn streaming_markdown_handles_unclosed_code_fences_and_inline_markers() {
        let blocks = parse_markdown_blocks(
            "Here is a **partial bold\n\n```rust\nfn main() {\n    println!(\"hi\");",
            true,
        );
        assert_eq!(blocks.len(), 2);

        assert!(matches!(blocks[0], MarkdownBlock::Paragraph(_)));

        match &blocks[1] {
            MarkdownBlock::CodeBlock {
                language,
                code,
                line_count,
                is_closed,
                ..
            } => {
                assert_eq!(language.as_deref(), Some("rust"));
                assert!(!*is_closed);
                assert_eq!(*line_count, 2);
                assert!(code.contains("fn main()"));
            }
            other => panic!("expected unclosed code block, got {other:?}"),
        }

        let closed_blocks = parse_markdown_blocks("```rust\nfn ok() {}\n```\n", false);
        assert_eq!(closed_blocks.len(), 1);

        match &closed_blocks[0] {
            MarkdownBlock::CodeBlock { is_closed, .. } => assert!(*is_closed),
            other => panic!("expected closed code block, got {other:?}"),
        }
    }
}
