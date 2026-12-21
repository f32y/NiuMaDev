use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use nmd_base::path::{normalize_local_path, starts_with_ignore_ascii_case};
use nmd_platform::path::to_native_path_buf;

use crate::ghostty::HyperlinkSpan;

const URL_SCHEMES: [&str; 4] = ["https://", "http://", "file://", "mailto:"];
const JOIN_CAP: i64 = 8;

/// Resolved interactive link target under the pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    Url(String),
    WorkspaceFile {
        path: PathBuf,
        line: Option<u32>,
        column: Option<u32>,
    },
}

/// Highlight span relative to the hovered row (`delta == 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowSegment {
    pub delta: i64,
    pub col: usize,
    pub cols: usize,
}

/// Resolved link target plus its row-relative highlight segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLink {
    pub target: LinkTarget,
    pub segments: Vec<RowSegment>,
}

/// Pure text-extracted link candidate before any filesystem existence check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkCandidate {
    /// Fully resolved OSC 8 or RFC 3986 URL requiring no filesystem probe.
    Url(ResolvedLink),
    /// Candidate local or workspace-relative file path token requiring off-thread validation.
    FilePath {
        raw_path: String,
        line: Option<u32>,
        column: Option<u32>,
        segments: Vec<RowSegment>,
    },
}

/// Minimal per-row data needed by `resolve_link`.
#[derive(Clone, Debug)]
pub struct RowLinkInput {
    pub text: String,
    pub wrapped: bool,
    pub hyperlinks: Vec<HyperlinkSpan>,
}

fn open_allowed(url: &str) -> bool {
    URL_SCHEMES
        .iter()
        .any(|scheme| url.len() > scheme.len() && starts_with_ignore_ascii_case(url, scheme))
}

fn is_url_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(ch)
}

fn is_path_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '/' | '\\' | '.' | '_' | '-' | ':' | '(' | ')' | ',')
}

/// Parses an OSC 8 hyperlink, a soft-wrap-aware RFC 3986 URL, or a candidate workspace file
/// token `path[:line[:col]]` at column `col` on row `delta = 0` WITHOUT performing any
/// filesystem syscalls (`stat`/`is_file`).
pub fn parse_link_candidate(
    col: usize,
    row_at: impl Fn(i64) -> Option<RowLinkInput>,
) -> Option<LinkCandidate> {
    parse_link_candidate_inner(col, &row_at)
}

/// Resolves an OSC 8 hyperlink, a soft-wrap-aware RFC 3986 URL, or an existing
/// workspace file `path[:line[:col]]` at column `col` on row `delta = 0`.
pub fn resolve_link(
    col: usize,
    workspace_root: Option<&Path>,
    row_at: impl Fn(i64) -> Option<RowLinkInput>,
) -> Option<ResolvedLink> {
    match parse_link_candidate_inner(col, &row_at)? {
        LinkCandidate::Url(resolved) => Some(resolved),
        LinkCandidate::FilePath {
            raw_path,
            line,
            column,
            segments,
        } => {
            let path = resolve_existing_file(&raw_path, workspace_root)?;

            Some(ResolvedLink {
                target: LinkTarget::WorkspaceFile { path, line, column },
                segments,
            })
        }
    }
}

#[inline(never)]
fn parse_link_candidate_inner(
    col: usize,
    row_at: &dyn Fn(i64) -> Option<RowLinkInput>,
) -> Option<LinkCandidate> {
    let pointed = row_at(0)?;

    // 1. Explicit OSC 8 hyperlink on the hovered cell takes precedence.
    if let Some(span) = pointed
        .hyperlinks
        .iter()
        .find(|span| (span.start_col as usize..=span.end_col as usize).contains(&col))
    {
        if !open_allowed(&span.uri) {
            return None;
        }

        return Some(LinkCandidate::Url(ResolvedLink {
            target: LinkTarget::Url(span.uri.clone()),
            segments: vec![RowSegment {
                delta: 0,
                col: span.start_col as usize,
                cols: (span.end_col - span.start_col) as usize + 1,
            }],
        }));
    }

    // 2. Join soft-wrapped neighbors up to +/- 8 rows around the hovered row.
    let width = pointed.text.chars().count();

    if width == 0 {
        return None;
    }

    let mut joined = pointed.text;
    let mut joined_col = col;
    let mut wrapped_down = pointed.wrapped;

    for delta in 1..=JOIN_CAP {
        if !wrapped_down {
            break;
        }

        let Some(next) = row_at(delta) else { break };

        joined.push_str(&next.text);

        wrapped_down = next.wrapped;
    }

    let mut back = 0i64;

    for delta in 1..=JOIN_CAP {
        let Some(prev) = row_at(-delta).filter(|row| row.wrapped) else {
            break;
        };

        back = delta;
        joined_col += prev.text.chars().count();

        joined.insert_str(0, &prev.text);
    }

    if let Some((url, range)) = url_at_col(&joined, joined_col) {
        return Some(LinkCandidate::Url(ResolvedLink {
            target: LinkTarget::Url(url),
            segments: range_to_segments(range, width, back),
        }));
    }

    if let Some(candidate) = file_path_candidate_at_col(&joined, joined_col) {
        return Some(LinkCandidate::FilePath {
            raw_path: candidate.raw_path,
            line: candidate.line,
            column: candidate.column,
            segments: range_to_segments(candidate.range, width, back),
        });
    }

    None
}

fn range_to_segments(range: Range<usize>, width: usize, back: i64) -> Vec<RowSegment> {
    let mut segments = Vec::new();

    if let (Some(first_seg), Some(last_seg)) = (
        range.start.checked_div(width),
        range.end.saturating_sub(1).checked_div(width),
    ) {
        for seg in first_seg..=last_seg {
            let start = range.start.max(seg * width);
            let end = range.end.min((seg + 1) * width);

            if end > start {
                segments.push(RowSegment {
                    delta: seg as i64 - back,
                    col: start - seg * width,
                    cols: end - start,
                });
            }
        }
    }

    segments
}

fn url_at_col(text: &str, col: usize) -> Option<(String, Range<usize>)> {
    let chars: Vec<char> = text.chars().collect();

    if !chars.get(col).copied().is_some_and(is_url_char) {
        return None;
    }

    let start = (0..col)
        .rev()
        .take_while(|&i| is_url_char(chars[i]))
        .last()
        .unwrap_or(col);

    let end = (col..chars.len())
        .take_while(|&i| is_url_char(chars[i]))
        .last()
        .map_or(col, |i| i + 1);

    let token: String = chars[start..end].iter().collect();
    let lower = token.to_ascii_lowercase();

    let scheme_at = URL_SCHEMES
        .iter()
        .filter_map(|scheme| lower.find(scheme))
        .min()?;

    let mut url = token[scheme_at..].trim_end_matches(['.', ',', ';', ':', '!', '?', '\'']);

    for (open, close) in [('(', ')'), ('[', ']')] {
        while url.ends_with(close) && url.matches(open).count() < url.matches(close).count() {
            url = &url[..url.len() - 1];
        }
    }

    let url_range = start + scheme_at..start + scheme_at + url.len();

    (url_range.contains(&col) && open_allowed(url)).then(|| (url.to_string(), url_range))
}

struct FilePathCandidate {
    raw_path: String,
    line: Option<u32>,
    column: Option<u32>,
    range: Range<usize>,
}

fn file_path_candidate_at_col(text: &str, col: usize) -> Option<FilePathCandidate> {
    let chars: Vec<char> = text.chars().collect();

    if !chars.get(col).copied().is_some_and(is_path_token_char) {
        return None;
    }

    let start = (0..col)
        .rev()
        .take_while(|&i| is_path_token_char(chars[i]))
        .last()
        .unwrap_or(col);

    let end = (col..chars.len())
        .take_while(|&i| is_path_token_char(chars[i]))
        .last()
        .map_or(col, |i| i + 1);

    let raw_token: String = chars[start..end].iter().collect();
    let trimmed_left = raw_token.trim_start_matches(['(', '[', '\'', '"']);
    let left_trim = raw_token.len() - trimmed_left.len();
    let trimmed = trimmed_left.trim_end_matches(['.', ',', ';', ':', ')', ']', '\'', '"']);

    // Keep balanced `(line,col)` suffix when present on compiler errors.
    let token = if raw_token[left_trim..].ends_with(')') && raw_token[left_trim..].contains('(') {
        &raw_token[left_trim..]
    } else {
        trimmed
    };

    if token.is_empty() || (!token.contains('/') && !token.contains('\\') && !token.contains('.')) {
        return None;
    }

    let token_start = start + left_trim;
    let token_end = token_start + token.chars().count();

    if !(token_start..token_end).contains(&col) {
        return None;
    }

    let (raw_path, line, column) = split_path_location(token);

    Some(FilePathCandidate {
        raw_path: raw_path.to_string(),
        line,
        column,
        range: token_start..token_end,
    })
}

fn split_path_location(token: &str) -> (&str, Option<u32>, Option<u32>) {
    // Handle `path(line,col)` or `path(line)`.
    if let Some(open) = token.rfind('(')
        && let Some(inner) = token[open + 1..].strip_suffix(')')
    {
        let mut parts = inner.split(',');

        if let Some(line) = parts.next().and_then(|s| s.parse::<u32>().ok()) {
            let column = parts.next().and_then(|s| s.parse::<u32>().ok());

            if parts.next().is_none() {
                return (&token[..open], Some(line), column);
            }
        }
    }

    // Handle `path:line:col` or `path:line`, preserving Windows drive prefixes like `C:\`.
    let mut path_part = token;
    let mut nums = Vec::new();

    while nums.len() < 2 {
        let Some((prefix, suffix)) = path_part.rsplit_once(':') else {
            break;
        };

        // Do not split Windows drive letter (`C:`).
        if prefix.len() <= 1 {
            break;
        }

        if let Ok(value) = suffix.parse::<u32>() {
            nums.push(value);

            path_part = prefix;
        } else {
            break;
        }
    }

    match nums.as_slice() {
        [col_num, line_num] => (path_part, Some(*line_num), Some(*col_num)),
        [line_num] => (path_part, Some(*line_num), None),
        _ => (token, None, None),
    }
}

/// Resolves a candidate absolute or workspace-relative file path to an existing regular file.
///
/// Performs filesystem `is_file()` checks and should therefore only be called off the UI thread.
pub fn resolve_existing_file(raw_path: &str, workspace_root: Option<&Path>) -> Option<PathBuf> {
    let direct = to_native_path_buf(&normalize_local_path(raw_path));

    if direct.is_absolute() {
        return direct.is_file().then_some(direct);
    }

    let root = workspace_root?;

    // Try exact relative path, then strip git diff `a/` or `b/` prefixes.
    let candidates = [
        raw_path,
        raw_path.strip_prefix("./").unwrap_or(raw_path),
        raw_path.strip_prefix("a/").unwrap_or(raw_path),
        raw_path.strip_prefix("b/").unwrap_or(raw_path),
    ];

    for rel in candidates {
        let rel_path = Path::new(rel);

        if rel_path
            .components()
            .any(|comp| matches!(comp, Component::ParentDir))
        {
            continue;
        }

        let candidate = root.join(rel_path);

        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn resolves_osc8_wrapped_url_and_workspace_file_locations() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");

        fs::create_dir_all(&src_dir).unwrap();

        let file_path = src_dir.join("main.rs");

        fs::write(&file_path, "fn main() {}\n").unwrap();

        // Wrapped URL across two 20-char rows.
        let rows = [
            RowLinkInput {
                text: "see https://example.".to_string(),
                wrapped: true,
                hyperlinks: Vec::new(),
            },
            RowLinkInput {
                text: "com/a_(b)/c.        ".to_string(),
                wrapped: false,
                hyperlinks: Vec::new(),
            },
        ];

        let resolved = resolve_link(6, None, |delta| match delta {
            0 => Some(rows[0].clone()),
            1 => Some(rows[1].clone()),
            _ => None,
        })
        .expect("wrapped URL should resolve");

        assert_eq!(
            resolved.target,
            LinkTarget::Url("https://example.com/a_(b)/c".to_string())
        );
        assert_eq!(resolved.segments.len(), 2);

        // Workspace file path with :line:col.
        let file_row = RowLinkInput {
            text: "error at src/main.rs:12:5 here".to_string(),
            wrapped: false,
            hyperlinks: Vec::new(),
        };

        let resolved_file = resolve_link(12, Some(dir.path()), |delta| {
            (delta == 0).then(|| file_row.clone())
        })
        .expect("workspace file should resolve");

        assert_eq!(
            resolved_file.target,
            LinkTarget::WorkspaceFile {
                path: file_path,
                line: Some(12),
                column: Some(5),
            }
        );

        // OSC 8 disallows unsafe schemes.
        let unsafe_osc = RowLinkInput {
            text: "click here".to_string(),
            wrapped: false,
            hyperlinks: vec![HyperlinkSpan {
                start_col: 0,
                end_col: 9,
                uri: "javascript:alert(1)".to_string(),
            }],
        };

        assert!(resolve_link(2, None, |delta| (delta == 0).then(|| unsafe_osc.clone())).is_none());
    }

    #[test]
    fn parse_link_candidate_classifies_url_and_file_without_filesystem_io() {
        let url_row = RowLinkInput {
            text: "open https://example.com/docs now".to_string(),
            wrapped: false,
            hyperlinks: Vec::new(),
        };

        let url_cand = parse_link_candidate(10, |delta| (delta == 0).then(|| url_row.clone()))
            .expect("HTTP URL should parse without I/O");

        assert!(matches!(
            url_cand,
            LinkCandidate::Url(ref link)
                if link.target == LinkTarget::Url("https://example.com/docs".to_string())
        ));

        // Even a non-existent file path yields FilePath candidate cleanly without hitting the disk.
        let path_row = RowLinkInput {
            text: "panic at nonexistent/foo/bar.rs:42:9!".to_string(),
            wrapped: false,
            hyperlinks: Vec::new(),
        };

        let path_cand = parse_link_candidate(15, |delta| (delta == 0).then(|| path_row.clone()))
            .expect("path token should parse as FilePath candidate");

        assert!(matches!(
            path_cand,
            LinkCandidate::FilePath {
                ref raw_path,
                line: Some(42),
                column: Some(9),
                ..
            } if raw_path == "nonexistent/foo/bar.rs"
        ));
    }
}
