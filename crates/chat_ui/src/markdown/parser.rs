//! Streaming-tolerant GFM Markdown parser, dangling-syntax closer, and autolinker.

use std::borrow::Cow;
use std::collections::HashMap;
use std::mem;
use std::ops::Range;

use gpui::SharedString;
use nmd_base::path::starts_with_ignore_ascii_case;
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::{
    FootnoteItem, INITIAL_VISIBLE_CODE_LINES, InlineMathSpan, InlineSpanKind, InlineStyleRun,
    ListItemBlock, MarkdownBlock, StyledSpans, TableAlignment,
};
use crate::cache_util::ContentDigest;

fn data_uri_digest_if_applicable(src: &str) -> Option<ContentDigest> {
    let trimmed = src.trim();

    starts_with_ignore_ascii_case(trimmed, "data:image/").then(|| ContentDigest::of_str(trimmed))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MathBlockKind {
    Dollar,
    Bracket,
}

fn is_math_language(language: Option<&SharedString>) -> bool {
    language.is_some_and(|lang| lang.trim().eq_ignore_ascii_case("math"))
}

fn detect_math_block_open(trimmed: &str) -> Option<MathBlockKind> {
    if let Some(rest) = trimmed.strip_prefix("$$") {
        // Single-line `$$...$$` closes on the same line and does not open a multi-line block.
        if !rest.contains("$$") {
            return Some(MathBlockKind::Dollar);
        }
    } else if let Some(rest) = trimmed.strip_prefix(r"\[")
        && !rest.contains(r"\]")
    {
        return Some(MathBlockKind::Bracket);
    }

    None
}

fn is_math_block_close(trimmed: &str, kind: MathBlockKind) -> bool {
    match kind {
        MathBlockKind::Dollar => trimmed == "$$" || trimmed.ends_with("$$"),
        MathBlockKind::Bracket => trimmed == r"\]" || trimmed.ends_with(r"\]"),
    }
}

/// Stable boundary byte offset outside fenced code blocks and multi-line math blocks where
/// preceding Markdown blocks are complete and can be cached across streaming appends.
pub fn find_stable_markdown_split(source: &str) -> usize {
    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut fence_len = 0usize;
    let mut in_math_block: Option<MathBlockKind> = None;
    let mut last_stable = 0usize;
    let mut offset = 0usize;
    let mut prev_blank = false;

    for raw_line in source.split_inclusive('\n') {
        let line_end = offset + raw_line.len();
        let trimmed = raw_line.trim();

        if in_math_block.is_none()
            && let Some((ch, count, rest)) = detect_fence_marker(trimmed)
        {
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

        if !in_fence {
            if let Some(kind) = in_math_block {
                if is_math_block_close(trimmed, kind) {
                    in_math_block = None;

                    if raw_line.ends_with('\n') {
                        last_stable = line_end;
                    }
                }

                prev_blank = false;
                offset = line_end;

                continue;
            }

            if let Some(kind) = detect_math_block_open(trimmed) {
                in_math_block = Some(kind);
                prev_blank = false;
                offset = line_end;

                continue;
            }

            if trimmed.is_empty() {
                if !prev_blank && raw_line.ends_with('\n') {
                    last_stable = line_end;
                }

                prev_blank = true;
            } else {
                prev_blank = false;
            }
        } else {
            prev_blank = false;
        }

        offset = line_end;
    }

    last_stable
}

/// Parses GFM Markdown into precomputed `MarkdownBlock` nodes.
/// When `streaming` is true, an unclosed trailing code fence or display math block is emitted
/// with `is_closed = false` and dangling inline markers on the active tail are closed so
/// rendering stays stable.
pub fn parse_markdown_blocks(source: &str, streaming: bool) -> Vec<MarkdownBlock> {
    if source.is_empty() {
        return Vec::new();
    }

    if streaming && let Some(split) = split_unclosed_trailing_block(source) {
        match split {
            UnclosedTrailingBlock::CodeFence {
                prefix,
                language,
                code,
            } => {
                let mut blocks = if prefix.trim().is_empty() {
                    Vec::new()
                } else {
                    parse_complete_gfm(prefix)
                };

                if is_math_language(language.as_ref()) {
                    let trimmed = code.trim();

                    blocks.push(MarkdownBlock::MathBlock {
                        latex: SharedString::from(trimmed.to_string()),
                        line_count: count_code_lines(trimmed),
                        is_closed: false,
                        content_digest: ContentDigest::ZERO,
                    });
                } else {
                    let line_count = count_code_lines(code);
                    let streaming_tail = build_streaming_code_tail_preview(code, line_count);

                    blocks.push(MarkdownBlock::CodeBlock {
                        language,
                        code: SharedString::from(code.to_string()),
                        collapsed_preview: streaming_tail,
                        line_count,
                        is_closed: false,
                        content_digest: ContentDigest::ZERO,
                        collapsed_digest: None,
                    });
                }

                return blocks;
            }
            UnclosedTrailingBlock::MathBlock { prefix, latex } => {
                let mut blocks = if prefix.trim().is_empty() {
                    Vec::new()
                } else {
                    parse_complete_gfm(prefix)
                };

                let trimmed = latex.trim();

                blocks.push(MarkdownBlock::MathBlock {
                    latex: SharedString::from(trimmed.to_string()),
                    line_count: count_code_lines(trimmed),
                    is_closed: false,
                    content_digest: ContentDigest::ZERO,
                });

                return blocks;
            }
        }
    }

    let prepared = if streaming {
        close_dangling_inline_syntax(source)
    } else {
        Cow::Borrowed(source)
    };

    parse_complete_gfm(&prepared)
}

enum UnclosedTrailingBlock<'a> {
    CodeFence {
        prefix: &'a str,
        language: Option<SharedString>,
        code: &'a str,
    },
    MathBlock {
        prefix: &'a str,
        latex: &'a str,
    },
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

fn split_unclosed_trailing_block(source: &str) -> Option<UnclosedTrailingBlock<'_>> {
    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut fence_len = 0usize;
    let mut in_math_block: Option<MathBlockKind> = None;
    let mut block_start = 0usize;
    let mut body_start = 0usize;
    let mut fence_lang: Option<SharedString> = None;
    let mut offset = 0usize;

    for raw_line in source.split_inclusive('\n') {
        let line_end = offset + raw_line.len();
        let trimmed = raw_line.trim();

        if in_math_block.is_none()
            && let Some((ch, count, rest)) = detect_fence_marker(trimmed)
        {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = count;
                block_start = offset;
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
        } else if !in_fence {
            if let Some(kind) = in_math_block {
                if is_math_block_close(trimmed, kind) {
                    in_math_block = None;
                }
            } else if let Some(kind) = detect_math_block_open(trimmed) {
                in_math_block = Some(kind);
                block_start = offset;

                let leading_ws = raw_line.len() - raw_line.trim_start().len();
                let after_open = offset + leading_ws + 2;

                body_start = if raw_line[leading_ws + 2..].trim().is_empty() {
                    line_end
                } else {
                    after_open
                };
            }
        }

        offset = line_end;
    }

    if in_fence {
        let code = source.get(body_start..).unwrap_or("");

        return Some(UnclosedTrailingBlock::CodeFence {
            prefix: &source[..block_start],
            language: fence_lang,
            code,
        });
    }

    if in_math_block.is_some() {
        let latex = source.get(body_start..).unwrap_or("");

        return Some(UnclosedTrailingBlock::MathBlock {
            prefix: &source[..block_start],
            latex,
        });
    }

    None
}

fn close_dangling_inline_syntax(source: &str) -> Cow<'_, str> {
    let tail_start = find_active_inline_tail_start(source);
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

fn find_active_inline_tail_start(source: &str) -> usize {
    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut fence_len = 0usize;
    let mut in_math_block: Option<MathBlockKind> = None;
    let mut tail_start = 0usize;
    let mut offset = 0usize;

    for raw_line in source.split_inclusive('\n') {
        let line_end = offset + raw_line.len();
        let trimmed = raw_line.trim();

        if in_math_block.is_none()
            && let Some((ch, count, rest)) = detect_fence_marker(trimmed)
        {
            if !in_fence {
                in_fence = true;
                fence_char = ch;
                fence_len = count;
            } else if ch == fence_char && count >= fence_len && rest.trim().is_empty() {
                in_fence = false;
                fence_char = '\0';
                fence_len = 0;
                tail_start = line_end;
            }
        } else if !in_fence {
            if let Some(kind) = in_math_block {
                if is_math_block_close(trimmed, kind) {
                    in_math_block = None;
                    tail_start = line_end;
                }
            } else if let Some(kind) = detect_math_block_open(trimmed) {
                in_math_block = Some(kind);
            } else if trimmed.is_empty() {
                tail_start = line_end;
            }
        }

        offset = line_end;
    }

    tail_start
}

fn rewrite_dangling_link_or_image(tail: &str) -> Cow<'_, str> {
    let bytes = tail.as_bytes();
    let len = bytes.len();

    let mut idx = 0usize;
    let mut open_backticks: Option<usize> = None;

    while idx < len {
        if let Some(expected) = open_backticks {
            if bytes[idx] == b'`' {
                let run = count_byte_run(bytes, idx, b'`');

                if run == expected {
                    open_backticks = None;
                }

                idx += run;
            } else {
                idx += 1;
            }

            continue;
        }

        if bytes[idx] == b'\\' && idx + 1 < len {
            idx += 2;

            continue;
        }

        if bytes[idx] == b'`' {
            let run = count_byte_run(bytes, idx, b'`');

            open_backticks = Some(run);
            idx += run;

            continue;
        }

        if bytes[idx] == b'$' {
            let run = count_byte_run(bytes, idx, b'$');

            if run <= 2
                && let Some(close_end) = find_closing_dollar_math(bytes, idx + run, run)
            {
                idx = close_end;

                continue;
            }

            idx += run;

            continue;
        }

        let is_image = bytes[idx] == b'!' && idx + 1 < len && bytes[idx + 1] == b'[';
        let is_link = bytes[idx] == b'[';

        if !is_image && !is_link {
            idx += 1;

            continue;
        }

        let bracket_open = if is_image { idx + 1 } else { idx };

        let Some(bracket_close) = find_matching_bracket(bytes, bracket_open) else {
            idx = bracket_open + 1;

            continue;
        };

        if bracket_close + 1 >= len || bytes[bracket_close + 1] != b'(' {
            idx = bracket_open + 1;

            continue;
        }

        match scan_link_destination_end(bytes, bracket_close + 1) {
            LinkDestScan::Closed(close_paren) => {
                idx = close_paren + 1;
            }
            LinkDestScan::UnclosedAtEof => {
                let mut out = String::with_capacity(tail.len());

                out.push_str(&tail[..idx]);

                if !is_image {
                    out.push_str(&tail[bracket_open + 1..bracket_close]);
                }

                return Cow::Owned(out);
            }
            LinkDestScan::BrokenAtNewline => {
                idx = bracket_close + 2;
            }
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
    let mut idx = open_idx + 1;
    let mut depth = 1usize;
    let mut open_backticks: Option<usize> = None;

    while idx < bytes.len() {
        if let Some(expected) = open_backticks {
            if bytes[idx] == b'`' {
                let run = count_byte_run(bytes, idx, b'`');

                if run == expected {
                    open_backticks = None;
                }

                idx += run;
            } else {
                idx += 1;
            }

            continue;
        }

        if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
            idx += 2;

            continue;
        }

        if bytes[idx] == b'`' {
            let run = count_byte_run(bytes, idx, b'`');

            open_backticks = Some(run);
            idx += run;

            continue;
        }

        if bytes[idx] == b'$' {
            let run = count_byte_run(bytes, idx, b'$');

            if run <= 2
                && let Some(close_end) = find_closing_dollar_math(bytes, idx + run, run)
            {
                idx = close_end;

                continue;
            }

            idx += run;

            continue;
        }

        match bytes[idx] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;

                if depth == 0 {
                    return Some(idx);
                }
            }
            b'\n' => return None,
            _ => {}
        }

        idx += 1;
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

    let mut open_backticks: Option<usize> = None;
    let mut open_delims: Vec<&'static str> = Vec::new();
    let mut idx = 0usize;
    let mut line_start = 0usize;

    while idx < len {
        if idx == line_start && open_backticks.is_none() {
            let line_end = tail[line_start..]
                .find('\n')
                .map_or(len, |rel| line_start + rel);

            if is_star_thematic_break(&tail[line_start..line_end]) {
                idx = (line_end + 1).min(len);
                line_start = idx;

                continue;
            }
        }

        if bytes[idx] == b'\n' {
            idx += 1;
            line_start = idx;

            continue;
        }

        if let Some(expected) = open_backticks {
            if bytes[idx] == b'`' {
                let run = count_byte_run(bytes, idx, b'`');

                if run == expected {
                    open_backticks = None;
                }

                idx += run;
            } else {
                idx += 1;
            }

            continue;
        }

        if bytes[idx] == b'\\' && idx + 1 < len {
            idx += 2;

            continue;
        }

        if bytes[idx] == b'`' {
            let run = count_byte_run(bytes, idx, b'`');

            open_backticks = Some(run);
            idx += run;

            continue;
        }

        if bytes[idx] == b'$' {
            let run = count_byte_run(bytes, idx, b'$');

            if run <= 2
                && let Some(close_end) = find_closing_dollar_math(bytes, idx + run, run)
            {
                idx = close_end;

                continue;
            }

            idx += run;

            continue;
        }

        if bytes[idx..].starts_with(b"**") {
            let next_byte = bytes.get(idx + 2).copied();
            let prev_byte = idx.checked_sub(1).and_then(|p| bytes.get(p).copied());

            toggle_dangling_delim(&mut open_delims, "**", prev_byte, next_byte);

            idx += 2;

            continue;
        }

        if bytes[idx] == b'*' {
            let is_bullet = bytes[line_start..idx]
                .iter()
                .all(|&b| b == b' ' || b == b'\t')
                && bytes.get(idx + 1).is_some_and(|&b| b == b' ' || b == b'\t');

            if !is_bullet {
                let next_byte = bytes.get(idx + 1).copied();
                let prev_byte = idx.checked_sub(1).and_then(|p| bytes.get(p).copied());

                toggle_dangling_delim(&mut open_delims, "*", prev_byte, next_byte);
            }

            idx += 1;

            continue;
        }

        if bytes[idx..].starts_with(b"~~") {
            let next_byte = bytes.get(idx + 2).copied();
            let prev_byte = idx.checked_sub(1).and_then(|p| bytes.get(p).copied());

            toggle_dangling_delim(&mut open_delims, "~~", prev_byte, next_byte);

            idx += 2;

            continue;
        }

        idx += 1;
    }

    let mut suffix = String::new();

    if let Some(run) = open_backticks {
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

fn count_byte_run(bytes: &[u8], start: usize, target: u8) -> usize {
    let mut end = start;

    while end < bytes.len() && bytes[end] == target {
        end += 1;
    }

    end - start
}

fn find_closing_dollar_math(bytes: &[u8], start: usize, delim_len: usize) -> Option<usize> {
    let mut idx = start;

    while idx < bytes.len() {
        if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
            idx += 2;

            continue;
        }

        if delim_len == 1 && bytes[idx] == b'\n' {
            return None;
        }

        if bytes[idx] == b'$' {
            let run = count_byte_run(bytes, idx, b'$');

            if run == delim_len {
                return Some(idx + run);
            }

            idx += run;

            continue;
        }

        idx += 1;
    }

    None
}

fn is_star_thematic_break(line: &str) -> bool {
    let trimmed = line.trim();

    let mut star_count = 0usize;

    for ch in trimmed.chars() {
        if ch == '*' {
            star_count += 1;
        } else if !ch.is_whitespace() {
            return false;
        }
    }

    star_count >= 3
}

fn count_code_lines(code: &str) -> usize {
    if code.is_empty() {
        0
    } else {
        code.lines().count().max(1)
    }
}

pub(super) fn build_collapsed_code_preview(code: &str, line_count: usize) -> Option<SharedString> {
    if line_count <= INITIAL_VISIBLE_CODE_LINES {
        return None;
    }

    if !code.contains('\r') {
        let mut lines_seen = 0usize;

        for (idx, byte) in code.bytes().enumerate() {
            if byte == b'\n' {
                lines_seen += 1;

                if lines_seen == INITIAL_VISIBLE_CODE_LINES {
                    return Some(SharedString::from(code[..idx].to_string()));
                }
            }
        }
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

    let mut newlines_seen = 0usize;
    let mut start_idx = 0usize;

    for (idx, &byte) in trimmed.as_bytes().iter().enumerate().rev() {
        if byte == b'\n' {
            newlines_seen += 1;

            if newlines_seen == INITIAL_VISIBLE_CODE_LINES {
                start_idx = idx + 1;

                break;
            }
        }
    }

    if start_idx == 0 {
        return None;
    }

    Some(SharedString::from(code[start_idx..].to_string()))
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

        if let Some(url) = self.link_stack.last() {
            self.runs.push(InlineStyleRun {
                range: start..end,
                kind: InlineSpanKind::Link(url.clone()),
            });
        }
    }

    fn push_inline_math(&mut self, latex: &str) {
        let trimmed = latex.trim();

        if trimmed.is_empty() {
            return;
        }

        let start = self.text.len();

        self.text.push_str(trimmed);

        let end = self.text.len();

        self.runs.push(InlineStyleRun {
            range: start..end,
            kind: InlineSpanKind::Math,
        });

        if let Some(url) = self.link_stack.last() {
            self.runs.push(InlineStyleRun {
                range: start..end,
                kind: InlineSpanKind::Link(url.clone()),
            });
        }

        self.inline_maths.push(InlineMathSpan {
            range: start..end,
            latex: SharedString::from(trimmed.to_string()),
            content_digest: ContentDigest::of_str(trimmed),
        });
    }

    fn push_footnote_ref(&mut self, marker: &str) {
        if marker.is_empty() {
            return;
        }

        let start = self.text.len();

        self.text.push_str(marker);

        let end = self.text.len();

        self.runs.push(InlineStyleRun {
            range: start..end,
            kind: InlineSpanKind::FootnoteRef,
        });
    }

    fn push_linked_label(&mut self, label: &str, href: SharedString) {
        if label.is_empty() {
            return;
        }

        let start = self.text.len();

        self.text.push_str(label);

        let end = self.text.len();

        self.runs.push(InlineStyleRun {
            range: start..end,
            kind: InlineSpanKind::Link(href),
        });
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
                run.kind,
                InlineSpanKind::Code
                    | InlineSpanKind::Math
                    | InlineSpanKind::Link(_)
                    | InlineSpanKind::FootnoteRef
            )
        })
        .map(|run| run.range.clone())
        .collect();

    let mut search_from = 0usize;

    while search_from < text.len() {
        let Some((rel_start, is_www)) = find_next_autolink_prefix(&text[search_from..]) else {
            break;
        };

        let start = search_from + rel_start;

        if excluded
            .iter()
            .any(|range| start >= range.start && start < range.end)
        {
            search_from = start + 4;

            continue;
        }

        if let Some(prev_char) = text[..start].chars().next_back()
            && !is_valid_autolink_boundary(prev_char)
        {
            search_from = start + 4;

            continue;
        }

        let mut end = start;

        for (rel, ch) in text[start..].char_indices() {
            if is_autolink_terminator(ch) {
                break;
            }

            let char_end = start + rel + ch.len_utf8();

            if excluded
                .iter()
                .any(|range| start < range.end && char_end > range.start)
            {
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
                kind: InlineSpanKind::Link(href),
            });

            search_from = end;
        } else {
            search_from = start + 4;
        }
    }
}

fn find_next_autolink_prefix(slice: &str) -> Option<(usize, bool)> {
    let https = slice.find("https://").map(|pos| (pos, false));
    let http = slice.find("http://").map(|pos| (pos, false));
    let www = slice.find("www.").map(|pos| (pos, true));

    [https, http, www]
        .into_iter()
        .flatten()
        .min_by_key(|&(pos, _)| pos)
}

fn is_valid_autolink_boundary(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '/' | '.' | ':'))
}

fn is_autolink_terminator(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '<' | '>'
                | '"'
                | '\''
                | '，'
                | '。'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '「'
                | '」'
                | '『'
                | '』'
        )
}

fn trim_autolink_trailing(text: &str, start: usize, mut end: usize) -> usize {
    while end > start {
        let candidate = &text[start..end];

        let Some(last) = candidate.chars().next_back() else {
            break;
        };

        let should_trim = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '*' | '~' | '_' => true,
            ')' => has_unmatched_closing(candidate.as_bytes(), b'(', b')'),
            ']' => has_unmatched_closing(candidate.as_bytes(), b'[', b']'),
            '}' => has_unmatched_closing(candidate.as_bytes(), b'{', b'}'),
            _ => false,
        };

        if !should_trim {
            break;
        }

        end -= last.len_utf8();
    }

    end
}

fn has_unmatched_closing(bytes: &[u8], open: u8, close: u8) -> bool {
    let mut balance = 0isize;

    for &b in bytes {
        if b == open {
            balance += 1;
        } else if b == close {
            balance -= 1;
        }
    }

    balance < 0
}

fn is_valid_autolink_candidate(candidate: &str, is_www: bool) -> bool {
    let after_scheme = if is_www {
        candidate
    } else if let Some(rest) = candidate.strip_prefix("https://") {
        rest
    } else if let Some(rest) = candidate.strip_prefix("http://") {
        rest
    } else {
        return false;
    };

    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();

    let host = authority.split(':').next().unwrap_or_default();

    if host.is_empty() {
        return false;
    }

    if host.eq_ignore_ascii_case("localhost") {
        return !is_www;
    }

    let mut labels = host.split('.');

    let first = labels.next().unwrap_or_default();

    let mut count = 1usize;

    if first.is_empty() {
        return false;
    }

    for label in labels {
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
    let mut idx = 0usize;
    let mut at_line_start = true;
    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut fence_len = 0usize;
    let mut open_backticks: Option<usize> = None;

    while idx < len {
        if at_line_start && open_backticks.is_none() {
            let line_end = source[idx..].find('\n').map_or(len, |rel| idx + rel + 1);
            let trimmed = source[idx..line_end].trim();

            if let Some((ch, count, rest)) = detect_fence_marker(trimmed) {
                if !in_fence {
                    in_fence = true;
                    fence_char = ch;
                    fence_len = count;
                } else if ch == fence_char && count >= fence_len && rest.trim().is_empty() {
                    in_fence = false;
                    fence_char = '\0';
                    fence_len = 0;
                }

                idx = line_end;
                at_line_start = true;

                continue;
            }

            if in_fence {
                idx = line_end;
                at_line_start = true;

                continue;
            }
        }

        if bytes[idx] == b'\n' {
            idx += 1;
            at_line_start = true;

            continue;
        }

        at_line_start = false;

        if let Some(expected) = open_backticks {
            if bytes[idx] == b'`' {
                let run = count_byte_run(bytes, idx, b'`');

                if run == expected {
                    open_backticks = None;
                }

                idx += run;
            } else {
                idx += 1;
            }

            continue;
        }

        if bytes[idx] == b'`' {
            let run = count_byte_run(bytes, idx, b'`');

            open_backticks = Some(run);
            idx += run;

            continue;
        }

        if bytes[idx] == b'\\' && idx + 1 < len {
            match bytes[idx + 1] {
                b'\\' => {
                    idx += 2;

                    continue;
                }
                b'[' => {
                    if let Some(close_idx) = find_closing_latex_delim(bytes, idx + 2, b']', true) {
                        let inner = &source[idx + 2..close_idx];

                        if !inner.trim().is_empty() {
                            let buf = out.get_or_insert_with(|| String::with_capacity(len));

                            buf.push_str(&source[copied_until..idx]);
                            buf.push_str("$$");
                            buf.push_str(inner);
                            buf.push_str("$$");

                            idx = close_idx + 2;
                            copied_until = idx;

                            continue;
                        }
                    }
                }
                b'(' => {
                    if let Some(close_idx) = find_closing_latex_delim(bytes, idx + 2, b')', false) {
                        let inner = source[idx + 2..close_idx].trim();

                        if !inner.is_empty() {
                            let buf = out.get_or_insert_with(|| String::with_capacity(len));

                            buf.push_str(&source[copied_until..idx]);
                            buf.push('$');
                            buf.push_str(inner);
                            buf.push('$');

                            idx = close_idx + 2;
                            copied_until = idx;

                            continue;
                        }
                    }
                }
                _ => {}
            }

            idx += 2;

            continue;
        }

        idx += 1;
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
    start: usize,
    close_char: u8,
    allow_blank_lines: bool,
) -> Option<usize> {
    let mut idx = start;

    let len = bytes.len();

    while idx + 1 < len {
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

    // Contains explicit LaTeX or mathematical operators (`\`, `^`, `=`, `<`, `>`, `+`, `*`).
    if trimmed
        .bytes()
        .any(|b| matches!(b, b'\\' | b'^' | b'=' | b'<' | b'>' | b'+' | b'*'))
    {
        return false;
    }

    let last = trimmed.as_bytes()[trimmed.len() - 1];

    // Trailing path/list separator (e.g. `$HOME/$USER`, `$PATH:$HOME`) is never standalone math.
    if matches!(last, b'/' | b':') {
        return true;
    }

    let first = trimmed.as_bytes()[0];

    if !first.is_ascii_digit() {
        return false;
    }

    if trimmed.contains('_') {
        return false;
    }

    // Trailing range punctuation like `10-` in `$10-$20`.
    if matches!(last, b'-' | b'~' | b',') || trimmed.ends_with('–') || trimmed.ends_with('—') {
        return true;
    }

    // Pure prose between two prices, e.g. `10 and ` / `50 per month vs `.
    trimmed.contains(' ')
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b',' | b'-' | b'/'))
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
                Tag::Heading { level, .. } => {
                    stack.push(ContainerFrame::Heading {
                        level: heading_level_u8(level),
                        inline: InlineBuilder::default(),
                    });
                }
                Tag::Paragraph => {
                    if !matches!(stack.last(), Some(ContainerFrame::ListItem { .. })) {
                        stack.push(ContainerFrame::Paragraph(InlineBuilder::default()));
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
                        inline: InlineBuilder::default(),
                        children: Vec::new(),
                    });
                }
                Tag::Table(aligns) => {
                    let alignments = aligns
                        .into_iter()
                        .map(|align| match align {
                            Alignment::Center => TableAlignment::Center,
                            Alignment::Right => TableAlignment::Right,
                            Alignment::Left | Alignment::None => TableAlignment::Left,
                        })
                        .collect();

                    stack.push(ContainerFrame::Table {
                        alignments,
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

                        if is_math_language(language.as_ref()) && !code.trim().is_empty() {
                            let trimmed = code.trim();
                            let content_digest = ContentDigest::of_str(trimmed);

                            push_block(
                                &mut stack,
                                MarkdownBlock::MathBlock {
                                    latex: SharedString::from(trimmed.to_string()),
                                    line_count: count_code_lines(trimmed),
                                    is_closed: true,
                                    content_digest,
                                },
                            );

                            continue;
                        }

                        let line_count = count_code_lines(&code);
                        let collapsed_preview = build_collapsed_code_preview(&code, line_count);
                        let content_digest = ContentDigest::of_str(&code);

                        let collapsed_digest =
                            collapsed_preview.as_deref().map(ContentDigest::of_str);

                        push_block(
                            &mut stack,
                            MarkdownBlock::CodeBlock {
                                language,
                                code: SharedString::from(code),
                                collapsed_preview,
                                line_count,
                                is_closed: true,
                                content_digest,
                                collapsed_digest,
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
                    if let Some(ContainerFrame::Table {
                        mut alignments,
                        mut headers,
                        mut rows,
                        ..
                    }) = stack.pop()
                        && (!headers.is_empty() || !rows.is_empty())
                    {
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

                        let col_min_widths_bits =
                            compute_table_column_min_widths(col_count, &headers, &rows);

                        push_block(
                            &mut stack,
                            MarkdownBlock::Table {
                                alignments,
                                headers,
                                rows,
                                col_min_widths_bits,
                            },
                        );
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
                    if let Some(ContainerFrame::Image { src, alt, href }) = stack.pop() {
                        emit_parsed_image(
                            &mut stack,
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
                }
                TagEnd::FootnoteDefinition => {
                    if let Some(ContainerFrame::FootnoteDefinition {
                        ordinal,
                        label,
                        blocks,
                    }) = stack.pop()
                        && !blocks.is_empty()
                    {
                        footnotes.push((ordinal, FootnoteItem { label, blocks }));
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
            Event::InlineMath(math) => {
                if let Some(ContainerFrame::Image { alt, .. }) = stack.last_mut() {
                    alt.push_str(&math);
                } else if let Some(inline) = active_inline_mut(&mut stack) {
                    if looks_like_currency_false_positive(&math) {
                        inline.push_text("$");
                        inline.push_text(&math);
                        inline.push_text("$");
                    } else {
                        inline.push_inline_math(&math);
                    }
                }
            }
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

                if let Some(ContainerFrame::Paragraph(inline)) = stack.last_mut()
                    && !inline.text.is_empty()
                {
                    let preceding = inline.take_spans();

                    if !preceding.is_empty() {
                        let paragraph = stack.pop();

                        push_block(&mut stack, MarkdownBlock::Paragraph(preceding));

                        if let Some(frame) = paragraph {
                            stack.push(frame);
                        }
                    }
                }

                let block = MarkdownBlock::MathBlock {
                    latex: SharedString::from(trimmed.to_string()),
                    line_count: count_code_lines(trimmed),
                    is_closed: true,
                    content_digest: ContentDigest::of_str(trimmed),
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
            Event::FootnoteReference(label) => {
                let ordinal = resolve_footnote_ordinal(
                    &mut footnote_ordinals,
                    &mut next_footnote_ordinal,
                    label.as_ref(),
                );

                if let Some(inline) = active_inline_mut(&mut stack) {
                    inline.push_footnote_ref(&format!("[{ordinal}]"));
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                process_html_image_chunk(&mut stack, &mut html_image_state, html.as_ref());
            }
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
                let streaming_tail = build_streaming_code_tail_preview(&code, line_count);

                push_block(
                    &mut stack,
                    MarkdownBlock::CodeBlock {
                        language,
                        code: SharedString::from(code),
                        collapsed_preview: streaming_tail,
                        line_count,
                        is_closed: false,
                        content_digest: ContentDigest::ZERO,
                        collapsed_digest: None,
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
        | Some(ContainerFrame::FootnoteDefinition { blocks, .. }) => {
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

pub(super) const TABLE_COL_MIN_WIDTH: f32 = 44.0;
const TABLE_COL_MAX_WIDTH: f32 = 220.0;

fn estimate_cell_display_units(text: &str) -> f32 {
    text.chars()
        .map(|ch| if ch.is_ascii() { 1.0 } else { 1.8 })
        .sum()
}

fn compute_table_column_min_widths(
    col_count: usize,
    headers: &[StyledSpans],
    rows: &[Vec<StyledSpans>],
) -> Vec<u32> {
    let mut widths = vec![TABLE_COL_MIN_WIDTH.to_bits(); col_count];

    for (col_idx, slot) in widths.iter_mut().enumerate() {
        let mut max_units = headers
            .get(col_idx)
            .map_or(0.0, |cell| estimate_cell_display_units(cell.text.as_ref()));

        for row in rows {
            if let Some(cell) = row.get(col_idx) {
                max_units = max_units.max(estimate_cell_display_units(cell.text.as_ref()));
            }
        }

        let width = (max_units.clamp(2.0, 25.0) * 7.8 + 20.0)
            .clamp(TABLE_COL_MIN_WIDTH, TABLE_COL_MAX_WIDTH);

        *slot = width.to_bits();
    }

    widths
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
        let trimmed_alt = spec.alt.trim();

        let label = if trimmed_alt.is_empty() {
            spec.src.as_ref()
        } else {
            trimmed_alt
        };

        let target = spec.href.unwrap_or_else(|| spec.src.clone());

        inline.push_linked_label(label, target);

        return;
    }

    if let Some(ContainerFrame::Paragraph(inline)) = stack.last_mut()
        && !inline.text.is_empty()
    {
        let preceding = inline.take_spans();

        if !preceding.is_empty() {
            let paragraph = stack.pop();

            push_block(stack, MarkdownBlock::Paragraph(preceding));

            if let Some(frame) = paragraph {
                stack.push(frame);
            }
        }
    }

    let src_digest = data_uri_digest_if_applicable(&spec.src);

    let dark_src_digest = spec
        .dark_src
        .as_deref()
        .and_then(data_uri_digest_if_applicable);

    let light_src_digest = spec
        .light_src
        .as_deref()
        .and_then(data_uri_digest_if_applicable);

    let block = MarkdownBlock::Image {
        alt: spec.alt,
        src: spec.src,
        src_digest,
        dark_src: spec.dark_src,
        dark_src_digest,
        light_src: spec.light_src,
        light_src_digest,
        href: spec.href,
        authored_width_px: spec.authored_width_px,
        authored_height_px: spec.authored_height_px,
    };

    if matches!(stack.last(), Some(ContainerFrame::Paragraph(_))) {
        let para = stack.pop();

        push_block(stack, block);

        if let Some(frame) = para {
            stack.push(frame);
        }
    } else {
        push_block(stack, block);
    }
}

#[derive(Default)]
struct HtmlImageParserState {
    in_picture: bool,
    picture_dark_src: Option<SharedString>,
    picture_light_src: Option<SharedString>,
    html_link_stack: Vec<SharedString>,
}

impl HtmlImageParserState {
    fn reset_picture(&mut self) {
        self.in_picture = false;
        self.picture_dark_src = None;
        self.picture_light_src = None;
    }
}

fn process_html_image_chunk(
    stack: &mut Vec<ContainerFrame>,
    state: &mut HtmlImageParserState,
    html: &str,
) {
    let bytes = html.as_bytes();

    let mut cursor = 0usize;

    while cursor < bytes.len() {
        let Some(rel_lt) = bytes[cursor..].iter().position(|&b| b == b'<') else {
            break;
        };

        let tag_start = cursor + rel_lt;

        if html[tag_start..].starts_with("<!--") {
            cursor = html[tag_start + 4..]
                .find("-->")
                .map_or(bytes.len(), |end| tag_start + 4 + end + 3);

            continue;
        }

        let Some(tag_end) = find_html_tag_end(html, tag_start) else {
            break;
        };

        let inner = html[tag_start + 1..tag_end].trim();

        handle_html_tag(stack, state, inner);

        cursor = tag_end + 1;
    }
}

fn find_html_tag_end(html: &str, tag_start: usize) -> Option<usize> {
    let bytes = html.as_bytes();

    let mut idx = tag_start + 1;
    let mut quote: Option<u8> = None;

    while idx < bytes.len() {
        let b = bytes[idx];

        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx),
            None => {}
        }

        idx += 1;
    }

    None
}

fn handle_html_tag(
    stack: &mut Vec<ContainerFrame>,
    state: &mut HtmlImageParserState,
    raw_inner: &str,
) {
    if raw_inner.is_empty() || raw_inner.starts_with('!') || raw_inner.starts_with('?') {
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
    let attrs_str = rest[name_end..].trim().trim_end_matches('/').trim();

    if tag_name.eq_ignore_ascii_case("picture") {
        if is_closing {
            state.reset_picture();
        } else {
            state.reset_picture();

            state.in_picture = true;
        }

        return;
    }

    if tag_name.eq_ignore_ascii_case("a") {
        if is_closing {
            state.html_link_stack.pop();
        } else if let Some(href) = parse_html_attr(attrs_str, "href")
            && !href.trim().is_empty()
        {
            state
                .html_link_stack
                .push(SharedString::from(href.trim().to_string()));
        }

        return;
    }

    if is_closing {
        return;
    }

    if tag_name.eq_ignore_ascii_case("source") && state.in_picture {
        let media = parse_html_attr(attrs_str, "media").unwrap_or_default();
        let srcset = parse_html_attr(attrs_str, "srcset").unwrap_or_default();

        if let Some(url) = extract_first_srcset_url(&srcset) {
            let media_lower = media.to_ascii_lowercase();

            if media_lower.contains("prefers-color-scheme") {
                if media_lower.contains("dark") {
                    state.picture_dark_src = Some(SharedString::from(url));
                } else if media_lower.contains("light") {
                    state.picture_light_src = Some(SharedString::from(url));
                }
            }
        }

        return;
    }

    if tag_name.eq_ignore_ascii_case("img") {
        let raw_src = parse_html_attr(attrs_str, "src")
            .map(|val| val.trim().to_string())
            .filter(|val| !val.is_empty());

        let dark_src = if state.in_picture {
            state.picture_dark_src.clone()
        } else {
            None
        };

        let light_src = if state.in_picture {
            state.picture_light_src.clone()
        } else {
            None
        };

        let Some(src) = raw_src
            .map(SharedString::from)
            .or_else(|| light_src.clone())
            .or_else(|| dark_src.clone())
        else {
            return;
        };

        let alt = parse_html_attr(attrs_str, "alt")
            .map(|val| SharedString::from(val.trim().to_string()))
            .unwrap_or_default();

        let authored_width_px =
            parse_html_attr(attrs_str, "width").and_then(|val| parse_html_px_dimension(&val));

        let authored_height_px =
            parse_html_attr(attrs_str, "height").and_then(|val| parse_html_px_dimension(&val));

        let href = state.html_link_stack.last().cloned().or_else(|| {
            active_inline_mut(stack).and_then(|inline| inline.link_stack.last().cloned())
        });

        emit_parsed_image(
            stack,
            ParsedImageSpec {
                alt,
                src,
                dark_src,
                light_src,
                href,
                authored_width_px,
                authored_height_px,
            },
        );
    }
}

fn parse_html_attr(attrs: &str, target: &str) -> Option<String> {
    let bytes = attrs.as_bytes();

    let mut idx = 0usize;

    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }

        if idx >= bytes.len() {
            break;
        }

        let name_start = idx;

        while idx < bytes.len()
            && !bytes[idx].is_ascii_whitespace()
            && bytes[idx] != b'='
            && bytes[idx] != b'/'
        {
            idx += 1;
        }

        let name = &attrs[name_start..idx];

        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }

        let value = if idx < bytes.len() && bytes[idx] == b'=' {
            idx += 1;

            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }

            if idx >= bytes.len() {
                ""
            } else if bytes[idx] == b'"' || bytes[idx] == b'\'' {
                let quote = bytes[idx];

                idx += 1;

                let val_start = idx;

                while idx < bytes.len() && bytes[idx] != quote {
                    idx += 1;
                }

                let slice = &attrs[val_start..idx];

                if idx < bytes.len() && bytes[idx] == quote {
                    idx += 1;
                }

                slice
            } else {
                let val_start = idx;

                while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
                    idx += 1;
                }

                &attrs[val_start..idx]
            }
        } else {
            ""
        };

        if name.eq_ignore_ascii_case(target) {
            return Some(decode_basic_html_entities(value));
        }
    }

    None
}

fn decode_basic_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }

    input
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn extract_first_srcset_url(srcset: &str) -> Option<String> {
    let first_candidate = srcset.split(',').next()?.trim();

    if first_candidate.is_empty() {
        return None;
    }

    let url = first_candidate
        .split_whitespace()
        .next()
        .map(str::trim)
        .filter(|val| !val.is_empty())?;

    Some(url.to_string())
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

    if !parsed.is_finite() || parsed <= 0.0 {
        return None;
    }

    Some((parsed.round() as u32).clamp(1, 8192))
}
