//! Streaming-tolerant GFM Markdown parser, dangling-syntax closer, and autolinker.

use std::borrow::Cow;
use std::collections::HashMap;
use std::mem;
use std::ops::Range;

use gpui::SharedString;
use nmd_base::path::starts_with_ignore_ascii_case;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::{
    FootnoteItem, INITIAL_VISIBLE_CODE_LINES, InlineMathSpan, InlineSpanType, InlineStyleRun,
    ListItemBlock, MarkdownBlock, MarkdownInlineScanner, StyledSpans, TableAlignment,
    is_cjk_closing_punct,
};
use crate::cache_util::ContentDigest;

pub(super) const TABLE_COL_MIN_WIDTH: f32 = 44.0;
const TABLE_COL_MAX_WIDTH: f32 = 220.0;

fn data_uri_digest_if_applicable(src: &str) -> Option<ContentDigest> {
    let trimmed = src.trim();
    starts_with_ignore_ascii_case(trimmed, "data:image/").then(|| ContentDigest::of_str(trimmed))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MathBlockType {
    Dollar,
    Bracket,
}

fn is_math_language(language: Option<&SharedString>) -> bool {
    language.is_some_and(|lang| lang.trim().eq_ignore_ascii_case("math"))
}

fn detect_fence_marker(trimmed: &str) -> Option<(char, usize, &str)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&ch| ch == first).count();
    (count >= 3).then_some((first, count, &trimmed[count..]))
}

#[derive(Default)]
struct CodeFenceState {
    in_fence: bool,
    fence_char: char,
    fence_len: usize,
}

enum CodeFenceEvent<'a> {
    Opened { rest: &'a str },
    Closed,
    Inside,
    Outside,
}

impl CodeFenceState {
    fn step<'a>(&mut self, trimmed: &'a str) -> CodeFenceEvent<'a> {
        if let Some((ch, count, rest)) = detect_fence_marker(trimmed) {
            if !self.in_fence {
                self.in_fence = true;
                self.fence_char = ch;
                self.fence_len = count;
                return CodeFenceEvent::Opened { rest };
            }

            if ch == self.fence_char && count >= self.fence_len && rest.trim().is_empty() {
                *self = Self::default();
                return CodeFenceEvent::Closed;
            }

            return CodeFenceEvent::Inside;
        }

        if self.in_fence {
            CodeFenceEvent::Inside
        } else {
            CodeFenceEvent::Outside
        }
    }
}

#[derive(Default)]
struct FenceMathScanner {
    fence: CodeFenceState,
    in_math_block: Option<MathBlockType>,
}

enum FenceMathEvent<'a> {
    FenceOpened { rest: &'a str },
    FenceClosed,
    MathOpened,
    MathClosed,
    InsideBlock,
    OutsideBlank,
    OutsideText,
}

impl FenceMathScanner {
    fn step<'a>(&mut self, trimmed: &'a str) -> FenceMathEvent<'a> {
        if self.in_math_block.is_none() {
            match self.fence.step(trimmed) {
                CodeFenceEvent::Opened { rest } => return FenceMathEvent::FenceOpened { rest },
                CodeFenceEvent::Closed => return FenceMathEvent::FenceClosed,
                CodeFenceEvent::Inside => return FenceMathEvent::InsideBlock,
                CodeFenceEvent::Outside => {}
            }
        }

        if let Some(ty) = self.in_math_block {
            let close = match ty {
                MathBlockType::Dollar => "$$",
                MathBlockType::Bracket => r"\]",
            };

            if trimmed == close || trimmed.ends_with(close) {
                self.in_math_block = None;
                return FenceMathEvent::MathClosed;
            }

            return FenceMathEvent::InsideBlock;
        }

        let opened = trimmed
            .strip_prefix("$$")
            .filter(|r| !r.contains("$$"))
            .map(|_| MathBlockType::Dollar)
            .or_else(|| {
                trimmed
                    .strip_prefix(r"\[")
                    .filter(|r| !r.contains(r"\]"))
                    .map(|_| MathBlockType::Bracket)
            });

        if let Some(ty) = opened {
            self.in_math_block = Some(ty);
            return FenceMathEvent::MathOpened;
        }

        if trimmed.is_empty() {
            FenceMathEvent::OutsideBlank
        } else {
            FenceMathEvent::OutsideText
        }
    }
}

fn scan_lines_with_fence_math<'a>(
    source: &'a str,
    mut on_line: impl FnMut(usize, usize, &'a str, FenceMathEvent<'a>),
) -> FenceMathScanner {
    let mut scanner = FenceMathScanner::default();
    let mut offset = 0usize;

    for raw_line in source.split_inclusive('\n') {
        let line_end = offset + raw_line.len();
        let ev = scanner.step(raw_line.trim());
        on_line(offset, line_end, raw_line, ev);
        offset = line_end;
    }

    scanner
}

/// Stable boundary byte offset outside fenced code blocks and multi-line math blocks where
/// preceding Markdown blocks are complete and can be cached across streaming appends.
pub fn find_stable_markdown_split(source: &str) -> usize {
    let mut last_stable = 0usize;
    let mut prev_blank = false;

    scan_lines_with_fence_math(source, |_, line_end, raw_line, ev| match ev {
        FenceMathEvent::FenceClosed | FenceMathEvent::MathClosed => {
            if raw_line.ends_with('\n') {
                last_stable = line_end;
            }
            prev_blank = false;
        }
        FenceMathEvent::OutsideBlank => {
            if !prev_blank && raw_line.ends_with('\n') {
                last_stable = line_end;
            }
            prev_blank = true;
        }
        _ => prev_blank = false,
    });

    last_stable
}

fn make_math_block(raw: &str, is_closed: bool) -> MarkdownBlock {
    let trimmed = raw.trim();

    MarkdownBlock::MathBlock {
        latex: SharedString::from(trimmed.to_string()),
        line_count: count_code_lines(trimmed),
        is_closed,
        content_digest: if is_closed {
            ContentDigest::of_str(trimmed)
        } else {
            ContentDigest::ZERO
        },
    }
}

fn make_code_block(language: Option<SharedString>, code: String, is_closed: bool) -> MarkdownBlock {
    let line_count = count_code_lines(&code);

    let (collapsed_preview, content_digest, collapsed_digest) = if is_closed {
        let preview = build_collapsed_code_preview(&code, line_count);
        let preview_digest = preview.as_deref().map(ContentDigest::of_str);
        (preview, ContentDigest::of_str(&code), preview_digest)
    } else {
        (
            build_streaming_code_tail_preview(&code, line_count),
            ContentDigest::ZERO,
            None,
        )
    };

    MarkdownBlock::CodeBlock {
        language,
        code: SharedString::from(code),
        collapsed_preview,
        line_count,
        is_closed,
        content_digest,
        collapsed_digest,
    }
}

/// Parses GFM Markdown into precomputed `MarkdownBlock` nodes.
/// When `streaming` is true, an unclosed trailing code fence or display math block is emitted
/// with `is_closed = false` and dangling inline markers on the active tail are closed so
/// rendering stays stable.
pub fn parse_markdown_blocks(source: &str, streaming: bool) -> Vec<MarkdownBlock> {
    if source.is_empty() {
        return Vec::new();
    }

    if streaming && let Some((prefix, trailing)) = split_unclosed_trailing_block(source) {
        let mut blocks = if prefix.trim().is_empty() {
            Vec::new()
        } else {
            parse_complete_gfm(prefix)
        };

        blocks.push(trailing);

        return blocks;
    }

    let prepared = if streaming {
        close_dangling_inline_syntax(source)
    } else {
        Cow::Borrowed(source)
    };

    parse_complete_gfm(&prepared)
}

fn split_unclosed_trailing_block(source: &str) -> Option<(&str, MarkdownBlock)> {
    let mut block_start = 0usize;
    let mut body_start = 0usize;
    let mut fence_lang: Option<SharedString> = None;

    let scanner = scan_lines_with_fence_math(source, |offset, line_end, raw_line, ev| match ev {
        FenceMathEvent::FenceOpened { rest } => {
            block_start = offset;
            body_start = line_end;
            let token = rest.split_whitespace().next().unwrap_or("");
            fence_lang = (!token.is_empty()).then(|| SharedString::from(token.to_string()));
        }
        FenceMathEvent::FenceClosed => fence_lang = None,
        FenceMathEvent::MathOpened => {
            block_start = offset;
            let leading_ws = raw_line.len() - raw_line.trim_start().len();

            body_start = if raw_line[leading_ws + 2..].trim().is_empty() {
                line_end
            } else {
                offset + leading_ws + 2
            };
        }
        _ => {}
    });

    let body = source.get(body_start..).unwrap_or("");

    if scanner.fence.in_fence {
        let block = if is_math_language(fence_lang.as_ref()) {
            make_math_block(body, false)
        } else {
            make_code_block(fence_lang, body.to_string(), false)
        };

        return Some((&source[..block_start], block));
    }
    if scanner.in_math_block.is_some() {
        return Some((&source[..block_start], make_math_block(body, false)));
    }

    None
}

fn close_dangling_inline_syntax(source: &str) -> Cow<'_, str> {
    let mut tail_start = 0usize;

    scan_lines_with_fence_math(source, |_, line_end, _, ev| {
        if matches!(
            ev,
            FenceMathEvent::FenceClosed | FenceMathEvent::MathClosed | FenceMathEvent::OutsideBlank
        ) {
            tail_start = line_end;
        }
    });

    let tail = &source[tail_start..];
    let rewritten_tail = rewrite_dangling_link_or_image(tail);
    let suffix = compute_dangling_delimiter_suffix(&rewritten_tail);

    if matches!(rewritten_tail, Cow::Borrowed(_)) && suffix.is_empty() {
        return Cow::Borrowed(source);
    }

    let mut owned = String::with_capacity(tail_start + rewritten_tail.len() + suffix.len());
    owned.push_str(&source[..tail_start]);
    owned.push_str(&rewritten_tail);
    owned.push_str(&suffix);

    Cow::Owned(owned)
}

fn rewrite_dangling_link_or_image(tail: &str) -> Cow<'_, str> {
    let bytes = tail.as_bytes();
    let len = bytes.len();
    let mut scanner = MarkdownInlineScanner::new(bytes, 0);

    while scanner.idx < len {
        if scanner.skip_protected() {
            continue;
        }

        let idx = scanner.idx;
        let is_image = bytes[idx] == b'!' && idx + 1 < len && bytes[idx + 1] == b'[';

        if !is_image && bytes[idx] != b'[' {
            scanner.idx += 1;
            continue;
        }

        let bracket_open = if is_image { idx + 1 } else { idx };

        let Some(bracket_close) = find_matching_bracket(bytes, bracket_open) else {
            scanner.idx = bracket_open + 1;
            continue;
        };
        if bracket_close + 1 >= len || bytes[bracket_close + 1] != b'(' {
            scanner.idx = bracket_open + 1;
            continue;
        }

        match scan_link_destination_end(bytes, bracket_close + 1) {
            LinkDestScan::Closed(close_paren) => scanner.idx = close_paren + 1,
            LinkDestScan::UnclosedAtEof => {
                let mut out = String::with_capacity(tail.len());
                out.push_str(&tail[..idx]);
                if !is_image {
                    out.push_str(&tail[bracket_open + 1..bracket_close]);
                }
                return Cow::Owned(out);
            }
            LinkDestScan::BrokenAtNewline => scanner.idx = bracket_close + 2,
        }
    }

    Cow::Borrowed(tail)
}

enum LinkDestScan {
    Closed(usize),
    UnclosedAtEof,
    BrokenAtNewline,
}

fn find_matching_bracket(bytes: &[u8], open_idx: usize) -> Option<usize> {
    let mut scanner = MarkdownInlineScanner::new(bytes, open_idx + 1);
    let mut depth = 1usize;

    while scanner.idx < bytes.len() {
        if scanner.skip_protected() {
            continue;
        }

        match bytes[scanner.idx] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(scanner.idx);
                }
            }
            b'\n' => return None,
            _ => {}
        }

        scanner.idx += 1;
    }

    None
}

fn scan_link_destination_end(bytes: &[u8], open_paren: usize) -> LinkDestScan {
    let mut idx = open_paren + 1;
    let mut depth = 1usize;

    while idx < bytes.len() {
        if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
            idx += 2;
            continue;
        }

        match bytes[idx] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return LinkDestScan::Closed(idx);
                }
            }
            b'\n' => return LinkDestScan::BrokenAtNewline,
            _ => {}
        }

        idx += 1;
    }

    LinkDestScan::UnclosedAtEof
}

fn compute_dangling_delimiter_suffix(tail: &str) -> String {
    let bytes = tail.as_bytes();
    let len = bytes.len();
    let mut scanner = MarkdownInlineScanner::new(bytes, 0);
    let mut open_delims: Vec<&'static str> = Vec::new();
    let mut line_start = 0usize;

    while scanner.idx < len {
        let idx = scanner.idx;

        if idx == line_start && scanner.open_backticks.is_none() {
            let line_end = tail[line_start..]
                .find('\n')
                .map_or(len, |rel| line_start + rel);

            if is_star_thematic_break(&tail[line_start..line_end]) {
                scanner.idx = (line_end + 1).min(len);
                line_start = scanner.idx;
                continue;
            }
        }

        if bytes[idx] == b'\n' {
            scanner.idx += 1;
            line_start = scanner.idx;
            continue;
        }

        if scanner.skip_protected() {
            continue;
        }

        let prev_byte = idx.checked_sub(1).and_then(|p| bytes.get(p).copied());

        if bytes[idx..].starts_with(b"**") {
            toggle_dangling_delim(
                &mut open_delims,
                "**",
                prev_byte,
                bytes.get(idx + 2).copied(),
            );

            scanner.idx += 2;
        } else if bytes[idx] == b'*' {
            let is_bullet = bytes[line_start..idx]
                .iter()
                .all(|&b| b == b' ' || b == b'\t')
                && bytes.get(idx + 1).is_some_and(|&b| b == b' ' || b == b'\t');

            if !is_bullet {
                toggle_dangling_delim(
                    &mut open_delims,
                    "*",
                    prev_byte,
                    bytes.get(idx + 1).copied(),
                );
            }

            scanner.idx += 1;
        } else if bytes[idx..].starts_with(b"~~") {
            toggle_dangling_delim(
                &mut open_delims,
                "~~",
                prev_byte,
                bytes.get(idx + 2).copied(),
            );

            scanner.idx += 2;
        } else {
            scanner.idx += 1;
        }
    }

    let mut suffix = String::new();

    if let Some(run) = scanner.open_backticks {
        for _ in 0..run {
            suffix.push('`');
        }
    }

    for delim in open_delims.into_iter().rev() {
        suffix.push_str(delim);
    }

    suffix
}

fn toggle_dangling_delim(
    open_delims: &mut Vec<&'static str>,
    delim: &'static str,
    prev_byte: Option<u8>,
    next_byte: Option<u8>,
) {
    if let Some(pos) = open_delims.iter().rposition(|&d| d == delim) {
        if !prev_byte.is_some_and(|b| b.is_ascii_whitespace()) {
            open_delims.remove(pos);
        }
    } else if next_byte.is_some_and(|b| !b.is_ascii_whitespace()) {
        open_delims.push(delim);
    }
}

fn is_star_thematic_break(line: &str) -> bool {
    let mut stars = 0usize;

    for ch in line.trim().chars() {
        if ch == '*' {
            stars += 1;
        } else if !ch.is_whitespace() {
            return false;
        }
    }

    stars >= 3
}

fn count_code_lines(code: &str) -> usize {
    if code.is_empty() {
        0
    } else {
        code.lines().count().max(1)
    }
}

pub(crate) fn build_collapsed_code_preview(code: &str, line_count: usize) -> Option<SharedString> {
    if line_count <= INITIAL_VISIBLE_CODE_LINES {
        return None;
    }
    if !code.contains('\r')
        && let Some((idx, _)) = code
            .bytes()
            .enumerate()
            .filter(|&(_, b)| b == b'\n')
            .nth(INITIAL_VISIBLE_CODE_LINES - 1)
    {
        return Some(SharedString::from(code[..idx].to_string()));
    }

    let truncated: String = code
        .lines()
        .take(INITIAL_VISIBLE_CODE_LINES)
        .collect::<Vec<_>>()
        .join("\n");

    Some(SharedString::from(truncated))
}

/// Slices the trailing `INITIAL_VISIBLE_CODE_LINES` lines from an unclosed streaming code block
/// via a reverse byte scan, avoiding per-frame layout of thousands of streaming code lines.
pub(crate) fn build_streaming_code_tail_preview(
    code: &str,
    line_count: usize,
) -> Option<SharedString> {
    if line_count <= INITIAL_VISIBLE_CODE_LINES {
        return None;
    }

    let trimmed = code.strip_suffix('\n').unwrap_or(code);

    let (idx, _) = trimmed
        .as_bytes()
        .iter()
        .enumerate()
        .rev()
        .filter(|&(_, &b)| b == b'\n')
        .nth(INITIAL_VISIBLE_CODE_LINES - 1)?;

    Some(SharedString::from(code[idx + 1..].to_string()))
}

#[derive(Default)]
struct InlineBuilder {
    text: String,
    runs: Vec<InlineStyleRun>,
    inline_maths: Vec<InlineMathSpan>,
    bold_depth: usize,
    italic_depth: usize,
    strike_depth: usize,
    link_stack: Vec<SharedString>,
}

impl InlineBuilder {
    fn append_range(&mut self, fragment: &str) -> Option<Range<usize>> {
        if fragment.is_empty() {
            return None;
        }
        let start = self.text.len();
        self.text.push_str(fragment);
        Some(start..self.text.len())
    }

    fn push_run(&mut self, range: Range<usize>, ty: InlineSpanType) {
        self.runs.push(InlineStyleRun { range, ty });
    }

    fn push_active_link(&mut self, range: Range<usize>) {
        if let Some(url) = self.link_stack.last().cloned() {
            self.push_run(range, InlineSpanType::Link(url));
        }
    }

    fn push_text(&mut self, fragment: &str) {
        let Some(range) = self.append_range(fragment) else {
            return;
        };

        let emphasis = match (self.bold_depth > 0, self.italic_depth > 0) {
            (true, true) => Some(InlineSpanType::BoldItalic),
            (true, false) => Some(InlineSpanType::Bold),
            (false, true) => Some(InlineSpanType::Italic),
            (false, false) => None,
        };

        if let Some(ty) = emphasis {
            self.push_run(range.clone(), ty);
        }
        if self.strike_depth > 0 {
            self.push_run(range.clone(), InlineSpanType::Strikethrough);
        }

        self.push_active_link(range);
    }

    fn push_inline_code(&mut self, code: &str) {
        if let Some(range) = self.append_range(code) {
            self.push_run(range.clone(), InlineSpanType::Code);
            self.push_active_link(range);
        }
    }

    fn push_inline_math(&mut self, latex: &str) {
        let trimmed = latex.trim();

        let Some(range) = self.append_range(trimmed) else {
            return;
        };

        self.push_run(range.clone(), InlineSpanType::Math);
        self.push_active_link(range.clone());

        self.inline_maths.push(InlineMathSpan {
            range,
            latex: SharedString::from(trimmed.to_string()),
            content_digest: ContentDigest::of_str(trimmed),
        });
    }

    fn push_tagged(&mut self, text: &str, ty: InlineSpanType) {
        if let Some(range) = self.append_range(text) {
            self.push_run(range, ty);
        }
    }

    fn take_spans(&mut self) -> StyledSpans {
        let mut runs = mem::take(&mut self.runs);
        let inline_maths = mem::take(&mut self.inline_maths);
        let text = mem::take(&mut self.text);
        append_bare_url_autolinks(&text, &mut runs);

        StyledSpans {
            text: SharedString::from(text),
            runs,
            inline_maths,
        }
    }

    fn finish(mut self) -> StyledSpans {
        self.take_spans()
    }
}

fn append_bare_url_autolinks(text: &str, runs: &mut Vec<InlineStyleRun>) {
    if !text.contains("http://") && !text.contains("https://") && !text.contains("www.") {
        return;
    }

    let excluded: Vec<Range<usize>> = runs
        .iter()
        .filter(|run| {
            matches!(
                run.ty,
                InlineSpanType::Code
                    | InlineSpanType::Math
                    | InlineSpanType::Link(_)
                    | InlineSpanType::FootnoteRef
            )
        })
        .map(|run| run.range.clone())
        .collect();

    let mut search_from = 0usize;

    while search_from < text.len() {
        let slice = &text[search_from..];

        let Some((rel_start, is_www)) = [
            slice.find("https://").map(|p| (p, false)),
            slice.find("http://").map(|p| (p, false)),
            slice.find("www.").map(|p| (p, true)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|&(p, _)| p) else {
            break;
        };

        let start = search_from + rel_start;
        let bad_prev = text[..start]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '/' | '.' | ':'));

        if bad_prev || excluded.iter().any(|r| start >= r.start && start < r.end) {
            search_from = start + 4;
            continue;
        }

        let mut end = start;

        for (rel, ch) in text[start..].char_indices() {
            let is_term = ch.is_whitespace()
                || is_cjk_closing_punct(ch)
                || matches!(
                    ch,
                    '<' | '>' | '"' | '\'' | '（' | '【' | '《' | '「' | '『'
                );

            let char_end = start + rel + ch.len_utf8();

            if is_term || excluded.iter().any(|r| start < r.end && char_end > r.start) {
                break;
            }

            end = char_end;
        }

        end = trim_autolink_trailing(text, start, end);
        let candidate = &text[start..end];

        if is_valid_autolink_candidate(candidate, is_www) {
            let href = if is_www {
                SharedString::from(format!("https://{candidate}"))
            } else {
                SharedString::from(candidate.to_string())
            };

            runs.push(InlineStyleRun {
                range: start..end,
                ty: InlineSpanType::Link(href),
            });
            search_from = end;
        } else {
            search_from = start + 4;
        }
    }
}

fn trim_autolink_trailing(text: &str, start: usize, mut end: usize) -> usize {
    let unbalanced = |bytes: &[u8], open: u8, close: u8| {
        bytes.iter().fold(0isize, |bal, &b| {
            bal + isize::from(b == open) - isize::from(b == close)
        }) < 0
    };

    while end > start {
        let candidate = &text[start..end];

        let Some(last) = candidate.chars().next_back() else {
            break;
        };

        let should_trim = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '*' | '~' | '_' => true,
            ')' => unbalanced(candidate.as_bytes(), b'(', b')'),
            ']' => unbalanced(candidate.as_bytes(), b'[', b']'),
            '}' => unbalanced(candidate.as_bytes(), b'{', b'}'),
            _ => false,
        };

        if !should_trim {
            break;
        }

        end -= last.len_utf8();
    }

    end
}

fn is_valid_autolink_candidate(candidate: &str, is_www: bool) -> bool {
    let after_scheme = if is_www {
        candidate
    } else if let Some(rest) = candidate
        .strip_prefix("https://")
        .or_else(|| candidate.strip_prefix("http://"))
    {
        rest
    } else {
        return false;
    };

    let host = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default();

    if host.is_empty() {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return !is_www;
    }

    let mut count = 0usize;

    for label in host.split('.') {
        if label.is_empty() {
            return false;
        }
        count += 1;
    }

    count >= 2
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
        alignments: Vec<TableAlignment>,
        headers: Vec<StyledSpans>,
        rows: Vec<Vec<StyledSpans>>,
        in_head: bool,
        current_row: Vec<StyledSpans>,
        current_cell: Option<InlineBuilder>,
    },
    Image {
        src: SharedString,
        alt: String,
        href: Option<SharedString>,
    },
    FootnoteDefinition {
        ordinal: usize,
        label: SharedString,
        blocks: Vec<MarkdownBlock>,
    },
}

fn resolve_footnote_ordinal(
    ordinals: &mut HashMap<String, usize>,
    next_ordinal: &mut usize,
    raw_label: &str,
) -> usize {
    if let Some(&existing) = ordinals.get(raw_label) {
        return existing;
    }

    let assigned = *next_ordinal;
    *next_ordinal += 1;
    ordinals.insert(raw_label.to_string(), assigned);

    assigned
}

/// Normalizes LaTeX `\(...\)` and `\[...\]` delimiters outside code blocks and inline code
/// spans into `$...$` / `$$...$$` so `pulldown-cmark`'s `ENABLE_MATH` handles all nesting uniformly.
fn normalize_latex_delimiters(source: &str) -> Cow<'_, str> {
    if !source.contains(r"\(") && !source.contains(r"\[") {
        return Cow::Borrowed(source);
    }

    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out: Option<String> = None;
    let mut copied_until = 0usize;
    let mut at_line_start = true;
    let mut fence = CodeFenceState::default();
    let mut scanner = MarkdownInlineScanner::new(bytes, 0);

    while scanner.idx < len {
        let idx = scanner.idx;

        if at_line_start && scanner.open_backticks.is_none() {
            let line_end = source[idx..].find('\n').map_or(len, |rel| idx + rel + 1);

            if !matches!(
                fence.step(source[idx..line_end].trim()),
                CodeFenceEvent::Outside
            ) {
                scanner.idx = line_end;
                at_line_start = true;
                continue;
            }
        }

        if bytes[idx] == b'\n' {
            scanner.idx += 1;
            at_line_start = true;
            continue;
        }

        at_line_start = false;

        if scanner.step_backtick() {
            continue;
        }

        if bytes[idx] == b'\\' && idx + 1 < len {
            let replacement = match bytes[idx + 1] {
                b'[' => find_closing_latex_delim(bytes, idx + 2, b']', true)
                    .map(|c| (c, "$$", &source[idx + 2..c]))
                    .filter(|(_, _, inner)| !inner.trim().is_empty()),
                b'(' => find_closing_latex_delim(bytes, idx + 2, b')', false)
                    .map(|c| (c, "$", source[idx + 2..c].trim()))
                    .filter(|(_, _, inner)| !inner.is_empty()),
                _ => None,
            };

            if let Some((close_idx, delim, inner)) = replacement {
                let buf = out.get_or_insert_with(|| String::with_capacity(len));
                buf.push_str(&source[copied_until..idx]);
                buf.push_str(delim);
                buf.push_str(inner);
                buf.push_str(delim);
                scanner.idx = close_idx + 2;
                copied_until = scanner.idx;

                continue;
            }

            scanner.idx += 2;

            continue;
        }

        scanner.idx += 1;
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&source[copied_until..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(source),
    }
}

fn find_closing_latex_delim(
    bytes: &[u8],
    mut idx: usize,
    close_char: u8,
    allow_blank_lines: bool,
) -> Option<usize> {
    while idx + 1 < bytes.len() {
        if !allow_blank_lines && bytes[idx] == b'\n' && bytes.get(idx + 1) == Some(&b'\n') {
            return None;
        }

        if bytes[idx] == b'\\' {
            if bytes[idx + 1] == close_char {
                return Some(idx);
            }
            idx += 2;
            continue;
        }

        idx += 1;
    }

    None
}

/// Guards against currency ranges (`$10-$20`, `$5 to $10`) and shell variables (`$HOME/$USER`,
/// `$PATH:$HOME`) that satisfy `$...$` delimiter rules without representing mathematical notation.
fn looks_like_currency_false_positive(raw: &str) -> bool {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return true;
    }
    if trimmed
        .bytes()
        .any(|b| matches!(b, b'\\' | b'^' | b'=' | b'<' | b'>' | b'+' | b'*'))
    {
        return false;
    }

    let last = trimmed.as_bytes()[trimmed.len() - 1];

    if matches!(last, b'/' | b':') {
        return true;
    }
    if !trimmed.as_bytes()[0].is_ascii_digit() || trimmed.contains('_') {
        return false;
    }
    if matches!(last, b'-' | b'~' | b',')
        || trimmed.ends_with('\u{2013}')
        || trimmed.ends_with('\u{2014}')
    {
        return true;
    }

    trimmed.contains(' ')
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b',' | b'-' | b'/'))
}

fn finalize_container_frame(
    frame: ContainerFrame,
    stack: &mut Vec<ContainerFrame>,
    footnotes: &mut Vec<(usize, FootnoteItem)>,
    closed_code: bool,
) {
    match frame {
        ContainerFrame::Heading { level, inline } => {
            let spans = inline.finish();
            if !spans.is_empty() {
                push_block(stack, MarkdownBlock::Heading { level, spans });
            }
        }
        ContainerFrame::Paragraph(inline) => {
            let spans = inline.finish();
            if !spans.is_empty() {
                push_block(stack, MarkdownBlock::Paragraph(spans));
            }
        }
        ContainerFrame::CodeBlock { language, mut code } => {
            if closed_code && code.ends_with('\n') {
                code.pop();
            }

            let block =
                if closed_code && is_math_language(language.as_ref()) && !code.trim().is_empty() {
                    make_math_block(&code, true)
                } else {
                    make_code_block(language, code, closed_code)
                };

            push_block(stack, block);
        }
        ContainerFrame::BlockQuote(children) if !children.is_empty() => {
            push_block(stack, MarkdownBlock::BlockQuote(children));
        }
        ContainerFrame::List {
            ordered_start,
            items,
        } if !items.is_empty() => {
            push_block(
                stack,
                MarkdownBlock::List {
                    ordered_start,
                    items,
                },
            );
        }
        ContainerFrame::ListItem {
            checked,
            inline,
            children,
        } => {
            if let Some(ContainerFrame::List { items, .. }) = stack.last_mut() {
                items.push(ListItemBlock {
                    checked,
                    spans: inline.finish(),
                    children,
                });
            }
        }
        ContainerFrame::Table {
            mut alignments,
            mut headers,
            mut rows,
            ..
        } if !headers.is_empty() || !rows.is_empty() => {
            let col_count = headers
                .len()
                .max(alignments.len())
                .max(rows.iter().map(Vec::len).max().unwrap_or(0));

            if col_count > 0 {
                alignments.resize(col_count, TableAlignment::Left);

                if !headers.is_empty() {
                    headers.resize_with(col_count, StyledSpans::default);
                }

                for row in &mut rows {
                    row.resize_with(col_count, StyledSpans::default);
                }
            }

            let col_min_widths_bits = compute_table_column_min_widths(col_count, &headers, &rows);

            push_block(
                stack,
                MarkdownBlock::Table {
                    alignments,
                    headers,
                    rows,
                    col_min_widths_bits,
                },
            );
        }
        ContainerFrame::Image { src, alt, href } => {
            emit_parsed_image(
                stack,
                ParsedImageSpec {
                    alt: SharedString::from(alt.trim().to_string()),
                    src,
                    dark_src: None,
                    light_src: None,
                    href,
                    authored_width_px: None,
                    authored_height_px: None,
                },
            );
        }
        ContainerFrame::FootnoteDefinition {
            ordinal,
            label,
            blocks,
        } if !blocks.is_empty() => {
            footnotes.push((ordinal, FootnoteItem { label, blocks }));
        }
        _ => {}
    }
}

fn parse_complete_gfm(source: &str) -> Vec<MarkdownBlock> {
    let normalized = normalize_latex_delimiters(source);

    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH;
    let parser = Parser::new_ext(&normalized, options);
    let mut stack: Vec<ContainerFrame> = vec![ContainerFrame::Root(Vec::new())];
    let mut footnote_ordinals: HashMap<String, usize> = HashMap::new();
    let mut next_footnote_ordinal = 1usize;
    let mut footnotes: Vec<(usize, FootnoteItem)> = Vec::new();
    let mut html_image_state = HtmlImageParserState::default();

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => stack.push(ContainerFrame::Heading {
                    level: heading_level_u8(level),
                    inline: InlineBuilder::default(),
                }),
                Tag::Paragraph => match stack.last_mut() {
                    Some(ContainerFrame::ListItem { inline, .. }) => {
                        if !inline.text.is_empty() {
                            inline.push_text("\n");
                        }
                    }
                    _ => stack.push(ContainerFrame::Paragraph(InlineBuilder::default())),
                },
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
                Tag::BlockQuote(_) => stack.push(ContainerFrame::BlockQuote(Vec::new())),
                Tag::List(ordered_start) => stack.push(ContainerFrame::List {
                    ordered_start,
                    items: Vec::new(),
                }),
                Tag::Item => stack.push(ContainerFrame::ListItem {
                    checked: None,
                    inline: InlineBuilder::default(),
                    children: Vec::new(),
                }),
                Tag::Table(aligns) => stack.push(ContainerFrame::Table {
                    alignments: aligns
                        .into_iter()
                        .map(|a| match a {
                            Alignment::Center => TableAlignment::Center,
                            Alignment::Right => TableAlignment::Right,
                            Alignment::Left | Alignment::None => TableAlignment::Left,
                        })
                        .collect(),
                    headers: Vec::new(),
                    rows: Vec::new(),
                    in_head: false,
                    current_row: Vec::new(),
                    current_cell: None,
                }),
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
                        *current_cell = Some(InlineBuilder::default());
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
                    let href = active_inline_mut(&mut stack)
                        .and_then(|inline| inline.link_stack.last().cloned());

                    stack.push(ContainerFrame::Image {
                        src: SharedString::from(dest_url.to_string()),
                        alt: String::new(),
                        href,
                    });
                }
                Tag::FootnoteDefinition(label) => {
                    let ordinal = resolve_footnote_ordinal(
                        &mut footnote_ordinals,
                        &mut next_footnote_ordinal,
                        label.as_ref(),
                    );

                    stack.push(ContainerFrame::FootnoteDefinition {
                        ordinal,
                        label: SharedString::from(ordinal.to_string()),
                        blocks: Vec::new(),
                    });
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_)
                | TagEnd::CodeBlock
                | TagEnd::BlockQuote(_)
                | TagEnd::List(_)
                | TagEnd::Item
                | TagEnd::Table
                | TagEnd::Image
                | TagEnd::FootnoteDefinition => {
                    if let Some(frame) = stack.pop() {
                        finalize_container_frame(frame, &mut stack, &mut footnotes, true);
                    }
                }
                TagEnd::Paragraph => {
                    if matches!(stack.last(), Some(ContainerFrame::Paragraph(_)))
                        && let Some(frame) = stack.pop()
                    {
                        finalize_container_frame(frame, &mut stack, &mut footnotes, true);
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
                _ => {}
            },
            Event::Text(text) => match stack.last_mut() {
                Some(ContainerFrame::CodeBlock { code, .. }) => code.push_str(&text),
                Some(ContainerFrame::Image { alt, .. }) => alt.push_str(&text),
                _ => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline.push_text(&text);
                    }
                }
            },
            Event::Code(code) => match stack.last_mut() {
                Some(ContainerFrame::Image { alt, .. }) => alt.push_str(&code),
                _ => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        inline.push_inline_code(&code);
                    }
                }
            },
            Event::InlineMath(math) => match stack.last_mut() {
                Some(ContainerFrame::Image { alt, .. }) => alt.push_str(&math),
                _ => {
                    if let Some(inline) = active_inline_mut(&mut stack) {
                        if looks_like_currency_false_positive(&math) {
                            inline.push_text("$");
                            inline.push_text(&math);
                            inline.push_text("$");
                        } else {
                            inline.push_inline_math(&math);
                        }
                    }
                }
            },
            Event::DisplayMath(math) => {
                let trimmed = math.trim();

                if trimmed.is_empty() {
                    continue;
                }
                if let Some(
                    ContainerFrame::Table {
                        current_cell: Some(inline),
                        ..
                    }
                    | ContainerFrame::Heading { inline, .. },
                ) = stack.last_mut()
                {
                    inline.push_inline_math(trimmed);
                    continue;
                }

                push_block_breaking_paragraph(&mut stack, make_math_block(trimmed, true));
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
            Event::Rule => push_block(&mut stack, MarkdownBlock::ThematicBreak),
            Event::TaskListMarker(is_checked) => {
                if let Some(ContainerFrame::ListItem { checked, .. }) = stack.last_mut() {
                    *checked = Some(is_checked);
                }
            }
            Event::FootnoteReference(label) => {
                let ordinal = resolve_footnote_ordinal(
                    &mut footnote_ordinals,
                    &mut next_footnote_ordinal,
                    label.as_ref(),
                );

                if let Some(inline) = active_inline_mut(&mut stack) {
                    inline.push_tagged(&format!("[{ordinal}]"), InlineSpanType::FootnoteRef);
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                process_html_image_chunk(&mut stack, &mut html_image_state, html.as_ref());
            }
        }
    }

    while stack.len() > 1 {
        if let Some(frame) = stack.pop()
            && !matches!(
                frame,
                ContainerFrame::ListItem { .. }
                    | ContainerFrame::Table { .. }
                    | ContainerFrame::Image { .. }
            )
        {
            finalize_container_frame(frame, &mut stack, &mut footnotes, false);
        }
    }

    let mut root_blocks = match stack.pop() {
        Some(ContainerFrame::Root(blocks)) => blocks,
        _ => Vec::new(),
    };

    if !footnotes.is_empty() {
        footnotes.sort_by_key(|(ordinal, _)| *ordinal);
        root_blocks.push(MarkdownBlock::Footnotes(
            footnotes.into_iter().map(|(_, item)| item).collect(),
        ));
    }

    root_blocks
}

fn push_block_breaking_paragraph(stack: &mut Vec<ContainerFrame>, block: MarkdownBlock) {
    if matches!(stack.last(), Some(ContainerFrame::Paragraph(_)))
        && let Some(ContainerFrame::Paragraph(mut inline)) = stack.pop()
    {
        if !inline.text.is_empty() {
            let preceding = inline.take_spans();
            if !preceding.is_empty() {
                push_block(stack, MarkdownBlock::Paragraph(preceding));
            }
        }

        push_block(stack, block);
        stack.push(ContainerFrame::Paragraph(inline));
    } else {
        push_block(stack, block);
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
        Some(ContainerFrame::Root(blocks))
        | Some(ContainerFrame::BlockQuote(blocks))
        | Some(ContainerFrame::FootnoteDefinition { blocks, .. }) => blocks.push(block),
        Some(ContainerFrame::ListItem { children, .. }) => children.push(block),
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

fn compute_table_column_min_widths(
    col_count: usize,
    headers: &[StyledSpans],
    rows: &[Vec<StyledSpans>],
) -> Vec<u32> {
    let units = |s: &str| -> f32 {
        s.chars()
            .map(|ch| if ch.is_ascii() { 1.0 } else { 1.8 })
            .sum()
    };

    (0..col_count)
        .map(|col_idx| {
            let mut max_u = headers.get(col_idx).map_or(0.0, |c| units(c.text.as_ref()));

            for row in rows {
                if let Some(cell) = row.get(col_idx) {
                    max_u = max_u.max(units(cell.text.as_ref()));
                }
            }

            (max_u.clamp(2.0, 25.0) * 7.8 + 20.0)
                .clamp(TABLE_COL_MIN_WIDTH, TABLE_COL_MAX_WIDTH)
                .to_bits()
        })
        .collect()
}

struct ParsedImageSpec {
    alt: SharedString,
    src: SharedString,
    dark_src: Option<SharedString>,
    light_src: Option<SharedString>,
    href: Option<SharedString>,
    authored_width_px: Option<u32>,
    authored_height_px: Option<u32>,
}

fn emit_parsed_image(stack: &mut Vec<ContainerFrame>, spec: ParsedImageSpec) {
    if spec.src.trim().is_empty() {
        return;
    }

    if let Some(
        ContainerFrame::Table {
            current_cell: Some(inline),
            ..
        }
        | ContainerFrame::Heading { inline, .. },
    ) = stack.last_mut()
    {
        let label = if spec.alt.trim().is_empty() {
            spec.src.as_ref()
        } else {
            spec.alt.trim()
        };

        let target = spec.href.unwrap_or_else(|| spec.src.clone());
        inline.push_tagged(label, InlineSpanType::Link(target));

        return;
    }

    push_block_breaking_paragraph(
        stack,
        MarkdownBlock::Image {
            src_digest: data_uri_digest_if_applicable(&spec.src),
            dark_src_digest: spec
                .dark_src
                .as_deref()
                .and_then(data_uri_digest_if_applicable),
            light_src_digest: spec
                .light_src
                .as_deref()
                .and_then(data_uri_digest_if_applicable),
            alt: spec.alt,
            src: spec.src,
            dark_src: spec.dark_src,
            light_src: spec.light_src,
            href: spec.href,
            authored_width_px: spec.authored_width_px,
            authored_height_px: spec.authored_height_px,
        },
    );
}

#[derive(Default)]
struct HtmlImageParserState {
    in_picture: bool,
    picture_dark_src: Option<SharedString>,
    picture_light_src: Option<SharedString>,
    html_link_stack: Vec<SharedString>,
}

fn process_html_image_chunk(
    stack: &mut Vec<ContainerFrame>,
    state: &mut HtmlImageParserState,
    html: &str,
) {
    let bytes = html.as_bytes();
    let mut cursor = 0usize;

    while let Some(rel_lt) = bytes[cursor..].iter().position(|&b| b == b'<') {
        let tag_start = cursor + rel_lt;

        if html[tag_start..].starts_with("<!--") {
            cursor = html[tag_start + 4..]
                .find("-->")
                .map_or(bytes.len(), |end| tag_start + 4 + end + 3);
            continue;
        }
        let Some(tag_end) = find_html_tag_end(bytes, tag_start) else {
            break;
        };

        handle_html_tag(stack, state, html[tag_start + 1..tag_end].trim());
        cursor = tag_end + 1;
    }
}

fn find_html_tag_end(bytes: &[u8], tag_start: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;

    for (idx, &b) in bytes.iter().enumerate().skip(tag_start + 1) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx),
            None => {}
        }
    }

    None
}

fn handle_html_tag(
    stack: &mut Vec<ContainerFrame>,
    state: &mut HtmlImageParserState,
    raw_inner: &str,
) {
    if raw_inner.is_empty() || raw_inner.starts_with(['!', '?']) {
        return;
    }

    let (is_closing, rest) = match raw_inner.strip_prefix('/') {
        Some(after) => (true, after.trim_start()),
        None => (false, raw_inner),
    };

    let name_end = rest
        .find(|ch: char| ch.is_ascii_whitespace() || ch == '/')
        .unwrap_or(rest.len());
    let tag_name = &rest[..name_end];
    let attrs = rest[name_end..].trim().trim_end_matches('/').trim();

    if tag_name.eq_ignore_ascii_case("picture") {
        state.in_picture = !is_closing;
        state.picture_dark_src = None;
        state.picture_light_src = None;
    } else if tag_name.eq_ignore_ascii_case("a") {
        if is_closing {
            state.html_link_stack.pop();
        } else if let Some(href) = parse_html_attr(attrs, "href")
            && !href.trim().is_empty()
        {
            state
                .html_link_stack
                .push(SharedString::from(href.trim().to_string()));
        }
    } else if !is_closing && tag_name.eq_ignore_ascii_case("source") && state.in_picture {
        let media = parse_html_attr(attrs, "media")
            .unwrap_or_default()
            .to_ascii_lowercase();

        if media.contains("prefers-color-scheme")
            && let Some(srcset) = parse_html_attr(attrs, "srcset")
            && let Some(url) = srcset
                .split(',')
                .next()
                .and_then(|s| s.split_whitespace().next())
                .filter(|s| !s.is_empty())
        {
            if media.contains("dark") {
                state.picture_dark_src = Some(SharedString::from(url.to_string()));
            } else if media.contains("light") {
                state.picture_light_src = Some(SharedString::from(url.to_string()));
            }
        }
    } else if !is_closing && tag_name.eq_ignore_ascii_case("img") {
        let dark_src = state
            .in_picture
            .then(|| state.picture_dark_src.clone())
            .flatten();
        let light_src = state
            .in_picture
            .then(|| state.picture_light_src.clone())
            .flatten();

        let Some(src) = parse_html_attr(attrs, "src")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(SharedString::from)
            .or_else(|| light_src.clone())
            .or_else(|| dark_src.clone())
        else {
            return;
        };

        let href = state.html_link_stack.last().cloned().or_else(|| {
            active_inline_mut(stack).and_then(|inline| inline.link_stack.last().cloned())
        });

        emit_parsed_image(
            stack,
            ParsedImageSpec {
                alt: parse_html_attr(attrs, "alt")
                    .map(|v| SharedString::from(v.trim().to_string()))
                    .unwrap_or_default(),
                src,
                dark_src,
                light_src,
                href,
                authored_width_px: parse_html_attr(attrs, "width")
                    .and_then(|v| parse_html_px_dimension(&v)),
                authored_height_px: parse_html_attr(attrs, "height")
                    .and_then(|v| parse_html_px_dimension(&v)),
            },
        );
    }
}

fn parse_html_attr(attrs: &str, target: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut idx = 0usize;

    let skip_ws = |i: &mut usize| {
        while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
    };

    while idx < bytes.len() {
        skip_ws(&mut idx);
        let name_start = idx;

        while idx < bytes.len()
            && !bytes[idx].is_ascii_whitespace()
            && !matches!(bytes[idx], b'=' | b'/')
        {
            idx += 1;
        }

        let name = &attrs[name_start..idx];

        if name.is_empty() {
            break;
        }

        skip_ws(&mut idx);

        let value = if bytes.get(idx) == Some(&b'=') {
            idx += 1;
            skip_ws(&mut idx);

            match bytes.get(idx).copied() {
                None => "",
                Some(q @ (b'"' | b'\'')) => {
                    idx += 1;
                    let start = idx;

                    while idx < bytes.len() && bytes[idx] != q {
                        idx += 1;
                    }

                    let slice = &attrs[start..idx];
                    idx += usize::from(idx < bytes.len());

                    slice
                }
                Some(_) => {
                    let start = idx;
                    while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
                        idx += 1;
                    }
                    &attrs[start..idx]
                }
            }
        } else {
            ""
        };

        if name.eq_ignore_ascii_case(target) {
            return Some(if value.contains('&') {
                value
                    .replace("&amp;", "&")
                    .replace("&quot;", "\"")
                    .replace("&#39;", "'")
                    .replace("&apos;", "'")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
            } else {
                value.to_string()
            });
        }
    }

    None
}

fn parse_html_px_dimension(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();

    if trimmed.is_empty() || trimmed.ends_with('%') {
        return None;
    }

    let numeric = trimmed
        .strip_suffix("px")
        .or_else(|| trimmed.strip_suffix("PX"))
        .unwrap_or(trimmed)
        .trim();
    let parsed: f32 = numeric.parse().ok()?;
    (parsed.is_finite() && parsed > 0.0).then(|| (parsed.round() as u32).clamp(1, 8192))
}
