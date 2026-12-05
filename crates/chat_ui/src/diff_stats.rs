//! Lightweight line-diff statistics, file type badges, and bounded inline diff previews.

use std::path::Path;
use std::sync::Arc;

use gpui::{Hsla, SharedString};
use nmt_protocol::chat::{ToolDiff, ToolDiffChangeKind};
use nmt_ui::{Theme, hex_hsla};

pub const INITIAL_VISIBLE_DIFF_LINES: usize = 160;
const MAX_STORED_DIFF_LINES: usize = 480;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileBadgeTone {
    Rust,
    TypeScript,
    JavaScript,
    Markup,
    Data,
    Shell,
    Neutral,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileExtBadge {
    pub label: &'static str,
    pub tone: FileBadgeTone,
}

impl FileExtBadge {
    pub fn from_path(path: &str) -> Self {
        let ext = Path::new(path)
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase);

        match ext.as_deref() {
            Some("rs") => Self {
                label: "RS",
                tone: FileBadgeTone::Rust,
            },
            Some("ts") => Self {
                label: "TS",
                tone: FileBadgeTone::TypeScript,
            },
            Some("tsx") => Self {
                label: "TSX",
                tone: FileBadgeTone::TypeScript,
            },
            Some("js" | "mjs" | "cjs") => Self {
                label: "JS",
                tone: FileBadgeTone::JavaScript,
            },
            Some("jsx") => Self {
                label: "JSX",
                tone: FileBadgeTone::JavaScript,
            },
            Some("json") => Self {
                label: "JSON",
                tone: FileBadgeTone::Data,
            },
            Some("toml") => Self {
                label: "TOML",
                tone: FileBadgeTone::Data,
            },
            Some("yaml" | "yml") => Self {
                label: "YAML",
                tone: FileBadgeTone::Data,
            },
            Some("md" | "markdown") => Self {
                label: "MD",
                tone: FileBadgeTone::Neutral,
            },
            Some("html" | "htm") => Self {
                label: "HTML",
                tone: FileBadgeTone::Markup,
            },
            Some("css" | "scss") => Self {
                label: "CSS",
                tone: FileBadgeTone::TypeScript,
            },
            Some("sh" | "bash" | "zsh") => Self {
                label: "SH",
                tone: FileBadgeTone::Shell,
            },
            Some("py") => Self {
                label: "PY",
                tone: FileBadgeTone::TypeScript,
            },
            Some("go") => Self {
                label: "GO",
                tone: FileBadgeTone::TypeScript,
            },
            Some("sql") => Self {
                label: "SQL",
                tone: FileBadgeTone::Data,
            },
            Some("swift") => Self {
                label: "SWF",
                tone: FileBadgeTone::Rust,
            },
            _ => Self {
                label: "FILE",
                tone: FileBadgeTone::Neutral,
            },
        }
    }

    pub fn color(self, theme: &Theme) -> Hsla {
        let dark = theme.is_dark();

        match self.tone {
            FileBadgeTone::Rust => {
                if dark {
                    hex_hsla(0xf59e0b)
                } else {
                    hex_hsla(0xb45309)
                }
            }
            FileBadgeTone::TypeScript => {
                if dark {
                    hex_hsla(0x60a5fa)
                } else {
                    hex_hsla(0x2563eb)
                }
            }
            FileBadgeTone::JavaScript => {
                if dark {
                    hex_hsla(0xfacc15)
                } else {
                    hex_hsla(0xa16207)
                }
            }
            FileBadgeTone::Markup => {
                if dark {
                    hex_hsla(0xf97316)
                } else {
                    hex_hsla(0xc2410c)
                }
            }
            FileBadgeTone::Data => {
                if dark {
                    hex_hsla(0x34d399)
                } else {
                    hex_hsla(0x047857)
                }
            }
            FileBadgeTone::Shell => {
                if dark {
                    hex_hsla(0x4ade80)
                } else {
                    hex_hsla(0x15803d)
                }
            }
            FileBadgeTone::Neutral => theme.fg_muted,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffPreviewLine {
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub kind: DiffLineKind,
    pub text: SharedString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiffSummary {
    pub path: SharedString,
    pub display_name: SharedString,
    pub badge: FileExtBadge,
    pub change_kind: ToolDiffChangeKind,
    pub added: usize,
    pub deleted: usize,
    pub truncated: bool,
    pub lines: Arc<Vec<DiffPreviewLine>>,
}

pub fn short_display_path(raw: &str) -> SharedString {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return SharedString::from("file");
    }

    let path = Path::new(trimmed);

    if let Some(file_name) = path.file_name().and_then(|value| value.to_str()) {
        if let Some(parent) = path
            .parent()
            .and_then(|dir| dir.file_name())
            .and_then(|value| value.to_str())
            && !parent.is_empty()
            && parent != "."
            && parent != "/"
        {
            return SharedString::from(format!("{parent}/{file_name}"));
        }

        return SharedString::from(file_name.to_string());
    }

    SharedString::from(trimmed.to_string())
}

pub fn compute_tool_diff_summary(diff: &ToolDiff) -> FileDiffSummary {
    let old_lines: Vec<&str> = diff
        .old_text
        .as_deref()
        .map(split_lines)
        .unwrap_or_default();

    let new_lines: Vec<&str> = split_lines(&diff.new_text);

    let change_kind = diff.change_kind.unwrap_or_else(|| {
        if diff.old_text.as_deref().is_none_or(str::is_empty) && !new_lines.is_empty() {
            ToolDiffChangeKind::Added
        } else if !old_lines.is_empty() && new_lines.is_empty() {
            ToolDiffChangeKind::Deleted
        } else {
            ToolDiffChangeKind::Edited
        }
    });

    let (added, deleted, preview_lines, lines_truncated) =
        compute_trimmed_diff(&old_lines, &new_lines);

    FileDiffSummary {
        path: SharedString::from(diff.path.clone()),
        display_name: short_display_path(&diff.path),
        badge: FileExtBadge::from_path(&diff.path),
        change_kind,
        added,
        deleted,
        truncated: diff.truncated.unwrap_or(false) || lines_truncated,
        lines: Arc::new(preview_lines),
    }
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }

    text.lines().collect()
}

fn compute_trimmed_diff(
    old_lines: &[&str],
    new_lines: &[&str],
) -> (usize, usize, Vec<DiffPreviewLine>, bool) {
    let mut prefix = 0usize;

    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut suffix = 0usize;

    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];

    let mut preview = Vec::new();
    let mut truncated = false;

    let mut push_line = |line: DiffPreviewLine| {
        if preview.len() < MAX_STORED_DIFF_LINES {
            preview.push(line);
        } else {
            truncated = true;
        }
    };

    let ctx_before_start = prefix.saturating_sub(2);

    for (idx, text) in old_lines
        .iter()
        .enumerate()
        .take(prefix)
        .skip(ctx_before_start)
    {
        push_line(DiffPreviewLine {
            old_line: Some(idx + 1),
            new_line: Some(idx + 1),
            kind: DiffLineKind::Context,
            text: SharedString::from((*text).to_string()),
        });
    }

    // Use exact LCS for moderate hunks and fall back to bounded removed/added blocks for large ones.
    let (added, deleted) = if old_mid.len().saturating_mul(new_mid.len()) <= 64_000 {
        emit_lcs_hunk(old_mid, new_mid, prefix, &mut push_line)
    } else {
        for (offset, text) in old_mid.iter().enumerate() {
            push_line(DiffPreviewLine {
                old_line: Some(prefix + offset + 1),
                new_line: None,
                kind: DiffLineKind::Removed,
                text: SharedString::from((*text).to_string()),
            });
        }

        for (offset, text) in new_mid.iter().enumerate() {
            push_line(DiffPreviewLine {
                old_line: None,
                new_line: Some(prefix + offset + 1),
                kind: DiffLineKind::Added,
                text: SharedString::from((*text).to_string()),
            });
        }

        (new_mid.len(), old_mid.len())
    };

    let old_suffix_start = old_lines.len() - suffix;
    let new_suffix_start = new_lines.len() - suffix;
    let ctx_after = suffix.min(2);

    for offset in 0..ctx_after {
        push_line(DiffPreviewLine {
            old_line: Some(old_suffix_start + offset + 1),
            new_line: Some(new_suffix_start + offset + 1),
            kind: DiffLineKind::Context,
            text: SharedString::from(old_lines[old_suffix_start + offset].to_string()),
        });
    }

    (added, deleted, preview, truncated)
}

fn emit_lcs_hunk(
    old_mid: &[&str],
    new_mid: &[&str],
    line_offset: usize,
    push_line: &mut impl FnMut(DiffPreviewLine),
) -> (usize, usize) {
    let rows = old_mid.len();
    let cols = new_mid.len();
    let stride = cols + 1;

    let mut table = vec![0u32; (rows + 1) * stride];

    for i in (0..rows).rev() {
        for j in (0..cols).rev() {
            let cell = if old_mid[i] == new_mid[j] {
                table[(i + 1) * stride + (j + 1)] + 1
            } else {
                table[(i + 1) * stride + j].max(table[i * stride + (j + 1)])
            };

            table[i * stride + j] = cell;
        }
    }

    let mut i = 0usize;
    let mut j = 0usize;
    let mut added = 0usize;
    let mut deleted = 0usize;

    while i < rows && j < cols {
        if old_mid[i] == new_mid[j] {
            push_line(DiffPreviewLine {
                old_line: Some(line_offset + i + 1),
                new_line: Some(line_offset + j + 1),
                kind: DiffLineKind::Context,
                text: SharedString::from(old_mid[i].to_string()),
            });

            i += 1;
            j += 1;
        } else if table[(i + 1) * stride + j] >= table[i * stride + (j + 1)] {
            deleted += 1;

            push_line(DiffPreviewLine {
                old_line: Some(line_offset + i + 1),
                new_line: None,
                kind: DiffLineKind::Removed,
                text: SharedString::from(old_mid[i].to_string()),
            });

            i += 1;
        } else {
            added += 1;

            push_line(DiffPreviewLine {
                old_line: None,
                new_line: Some(line_offset + j + 1),
                kind: DiffLineKind::Added,
                text: SharedString::from(new_mid[j].to_string()),
            });

            j += 1;
        }
    }

    while i < rows {
        deleted += 1;

        push_line(DiffPreviewLine {
            old_line: Some(line_offset + i + 1),
            new_line: None,
            kind: DiffLineKind::Removed,
            text: SharedString::from(old_mid[i].to_string()),
        });

        i += 1;
    }

    while j < cols {
        added += 1;

        push_line(DiffPreviewLine {
            old_line: None,
            new_line: Some(line_offset + j + 1),
            kind: DiffLineKind::Added,
            text: SharedString::from(new_mid[j].to_string()),
        });

        j += 1;
    }

    (added, deleted)
}
